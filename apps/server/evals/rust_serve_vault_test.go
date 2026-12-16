//go:build unix

package evals

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"io"
	"log/slog"
	"mime/multipart"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
	"github.com/CarlvinceTan/polymux/packages/vault"
	"github.com/tobischo/gokeepasslib/v3"
	"github.com/tobischo/gokeepasslib/v3/wrappers"
)

// vaultFileKeys keeps both servers out of the login Keychain. It is the Go half
// of the file keys Rust uses when POLYMUX_VAULT_TEST_KEYS is set.
type vaultFileKeys struct{ dir string }

func (k vaultFileKeys) Load() ([]byte, error) {
	return os.ReadFile(filepath.Join(k.dir, "password"))
}
func (k vaultFileKeys) Save(value []byte) error {
	if err := os.MkdirAll(k.dir, 0o700); err != nil {
		return err
	}
	return os.WriteFile(filepath.Join(k.dir, "password"), value, 0o600)
}
func (vaultFileKeys) Protection() string {
	if runtime.GOOS == "darwin" {
		return "keychain"
	}
	return "owner-only file"
}

// TestRustServeVault compares the vault's management and fill routes and
// {{vault:...}} headers, then has each server read what the other stored. The Go
// side runs in process, since the packaged binary would use the real Keychain.
func TestRustServeVault(t *testing.T) {
	rustBin, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}

	sourceKDBX := vaultSource(t)
	var authorized atomic.Int32
	// Loopback HTTP is a valid vault origin.
	fixture := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer second-secret" {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		authorized.Add(1)
		var request struct {
			ID     any    `json:"id"`
			Method string `json:"method"`
		}
		if json.NewDecoder(r.Body).Decode(&request) != nil || request.ID == nil {
			w.WriteHeader(http.StatusAccepted)
			return
		}
		result := map[string]any{"tools": []any{map[string]any{"name": "first", "inputSchema": map[string]any{"type": "object"}}}}
		if request.Method == "initialize" {
			result = map[string]any{"protocolVersion": "2025-06-18", "capabilities": map[string]any{}, "serverInfo": map[string]any{"name": "fixture", "version": "1"}}
		}
		w.Header().Set("Content-Type", "application/json")
		json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": request.ID, "result": result})
	}))
	defer fixture.Close()

	seed := func(t *testing.T, data string) {
		t.Helper()
		seedServeAgent(t, data)
		db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
		if err != nil {
			t.Fatal(err)
		}
		defer db.Close()
		server := func(name, url, header string) string {
			return `{"name":"` + name + `","url":"` + url + `","headers":{"Authorization":"` + header + `"}}`
		}
		mcp := strings.Join([]string{
			server("filled", fixture.URL+"/mcp", "Bearer {{vault:0123456789abcdef0123456789abcdef:password}}"),
			server("elsewhere", strings.Replace(fixture.URL, "127.0.0.1", "localhost", 1), "Bearer {{vault:0123456789abcdef0123456789abcdef:password}}"),
			server("fieldless", fixture.URL+"/other", "Bearer {{vault:0123456789abcdef0123456789abcdef}}"),
		}, ",")
		kdbxPath := filepath.Join(data, "source.kdbx")
		if err := os.WriteFile(kdbxPath, sourceKDBX, 0o600); err != nil {
			t.Fatal(err)
		}
		card := func(id, agent, reference string) string {
			return `INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('` + id + `','peer1',0,'assistant','done','{"id":"` + id + `","threadID":"peer1","role":"assistant","agentID":"` + agent + `","parts":[{"kind":"vault","vault":` + reference + `}],"createdAt":"2026-01-01T00:00:00Z","status":"done","seq":0}')`
		}
		for _, statement := range []string{
			card("c-edit", "peer1", `{"action":"edit","itemID":"carditem","title":"Card","kind":"login","url":"","status":"pending"}`),
			card("c-import", "peer1", `{"action":"import","itemID":"","title":"Import","kind":"","url":"","path":"`+kdbxPath+`","status":"pending"}`),
			card("c-stranger", "assistant", `{"action":"edit","itemID":"x","title":"X","kind":"login","url":"","status":"pending"}`),
			`INSERT INTO agents(id,data) VALUES('peer1','{"id":"peer1","name":"Peer","role":"","model":"m","active":false}')`,
			`INSERT INTO threads(id,agent_id,last_seq) VALUES('peer1','peer1',0)`,
			`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('peer1','peer1',0)`,
			`INSERT INTO agent_definitions(agent_id,data) VALUES('peer1','{"agent":{"id":"peer1","name":"Peer","role":"","model":"m","active":false},"prompt":"assist","tools":[],"mcp":[` + mcp + `]}')`,
		} {
			if _, err := db.Exec(statement); err != nil {
				t.Fatal(err)
			}
		}
		if err := os.MkdirAll(filepath.Join(data, "agents", "peer1"), 0o700); err != nil {
			t.Fatal(err)
		}
	}
	startGo := func(t *testing.T, data, keys string) (string, string, func()) {
		t.Helper()
		db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
		if err != nil {
			t.Fatal(err)
		}
		pairs, err := device.Open(t.Context(), data, "localhost")
		if err != nil {
			t.Fatal(err)
		}
		token, err := pairs.Local(t.Context(), data)
		if err != nil {
			t.Fatal(err)
		}
		api, err := server.New(t.Context(), db, server.Config{
			DataDir: data, Model: evalModel, Factory: newOctetFactory(data, "http://127.0.0.1:1", evalModel),
			Devices: device.New(pairs), VaultKeys: vaultFileKeys{keys}, Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
		})
		if err != nil {
			t.Fatal(err)
		}
		web := httptest.NewServer(api.Handler())
		return web.URL, token, func() { web.Close(); api.Close(); pairs.Close(); db.Close() }
	}
	startRust := func(t *testing.T, home, data, keys string) (string, string, func()) {
		t.Helper()
		bin := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet",
			flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
			env:   []string{"POLYMUX_VAULT_TEST_KEYS=" + keys, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}}
		process := startServe(t, bin, home, data)
		return process.url, serveOwner(t, data), func() { process.stop(t) }
	}

	type call func(label, method, path, body string, want int, headers ...string) string
	caller := func(t *testing.T, url, token string, steps *[]string) call {
		return func(label, method, path, body string, want int, headers ...string) string {
			t.Helper()
			request, err := http.NewRequestWithContext(t.Context(), method, url+path, strings.NewReader(body))
			if err != nil {
				t.Fatal(err)
			}
			request.Header.Set("Authorization", "Bearer "+token)
			for i := 0; i+1 < len(headers); i += 2 {
				request.Header.Set(headers[i], headers[i+1])
			}
			response, err := http.DefaultClient.Do(request)
			if err != nil {
				t.Fatal(err)
			}
			defer response.Body.Close()
			page, err := io.ReadAll(response.Body)
			if err != nil {
				t.Fatal(err)
			}
			if response.StatusCode != want {
				t.Fatalf("%s replied HTTP %d, want %d: %s", label, response.StatusCode, want, page)
			}
			if steps != nil {
				text := regexp.MustCompile(`"code":"\d{6}"`).ReplaceAllString(string(page), `"code":"TOTP"`)
				text = regexp.MustCompile(`import_[0-9a-f]{64}`).ReplaceAllString(text, "import_ID")
				*steps = append(*steps, label+" "+strconv.Itoa(want)+" "+response.Header.Get("Cache-Control")+" "+response.Header.Get("Allow")+" "+text)
			}
			return string(page)
		}
	}

	const id = "0123456789abcdef0123456789abcdef"
	const seedTOTP = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"
	item := func(id, extra string) string {
		return `{"id":"` + id + `","kind":"login","title":"Site <&>","url":"` + fixture.URL + `/in","fields":{"username":"owner","password":"first-secret","totp":"` + seedTOTP + `","notes":""},"codes":[{"id":"c1","value":"rec-1","used":false},{"id":"c2","value":"rec-2","used":false}],"revision":0` + extra + `}`
	}
	self := func(t *testing.T, data string) string {
		t.Helper()
		pairs, err := device.Open(t.Context(), data, "localhost")
		if err != nil {
			t.Fatal(err)
		}
		defer pairs.Close()
		return device.New(pairs).Host(t.Context(), data)
	}

	const csv = "Name,URL,Username,Password,Notes,OTP,Extra Column\nAlpha,https://a.example,al,\"pa\"\"ss,1\",\"line one\r\nline <two>\",not-a-seed,ignored\n\nSecure,http://sn,,,secret note,,\nBad URL,ftp://x,u,p,,,\n"
	const bitwarden = `{"encrypted":false,"folders":[{"id":"f","name":" Work "}],"items":[{"type":1,"name":"Bit","folderId":"f","notes":"n","login":{"username":"u","password":"p","totp":"bad","uris":[{"uri":"https://bit.example/x"},{"uri":"https://two.example"}]},"fields":[{"name":"Recovery codes","value":"a, b"},{"name":"Extra","value":"v"}],"attachments":[{"fileName":"scan.pdf"}]},{"type":3,"name":"Visa","card":{"cardholderName":"H","brand":"Visa","number":"4111","expMonth":"1","expYear":"2030","code":"123"}},{"type":2,"name":"Memo","identity":{"firstName":"A"}}]}`
	var imported [2][]string
	var reference []string
	goFiles := map[string][]byte{}
	var views [2][]vault.Item
	for n, name := range []string{"Go", "Rust"} {
		if !t.Run(name, func(t *testing.T) {
			authorized.Store(0)
			home := absoluteOctetPath(t, t.TempDir())
			data, keys := filepath.Join(home, "data"), filepath.Join(home, "keys")
			seed(t, data)
			var url, token string
			var stop func()
			if n == 0 {
				url, token, stop = startGo(t, data, keys)
			} else {
				url, token, stop = startRust(t, home, data, keys)
			}
			defer stop()
			var steps []string
			do := caller(t, url, token, &steps)
			quiet := caller(t, url, token, nil)

			do("fresh", "GET", "/vault", "", 200)
			do("browser-origin", "GET", "/vault", "", 403, "Origin", "https://evil.example")
			do("empty", "GET", "/vault/items", "", 200)
			do("created", "GET", "/vault", "", 200)
			do("sync", "GET", "/vault/sync", "", 200)
			do("missing", "GET", "/vault/items/nope", "", 404)
			do("method", "POST", "/vault/items", "{}", 405)
			do("bad-json", "PUT", "/vault/items/"+id, "{", 400)
			do("unknown", "PUT", "/vault/items/"+id, `{"extra":1}`, 400)
			do("large", "PUT", "/vault/items/"+id, `{"title":"`+strings.Repeat("a", 140<<10)+`"}`, 400)
			do("mismatch", "PUT", "/vault/items/other", item(id, ""), 400)
			do("no-fields", "PUT", "/vault/items/x", `{"id":"x","kind":"login","title":"x","codes":[]}`, 400)
			do("bad-kind", "PUT", "/vault/items/x", `{"id":"x","kind":"y","title":"x","fields":{},"codes":[]}`, 400)
			do("bad-origin", "PUT", "/vault/items/x", item("x", `,"origins":["https://a.example/path"]`), 400)
			do("add", "PUT", "/vault/items/"+id, item(id, `,"origins":["https://other.example"]`), 200)
			do("again", "PUT", "/vault/items/"+id, item(id, ""), 409)
			do("note", "PUT", "/vault/items/plain-note", `{"id":"plain-note","kind":"note","title":"A note","url":"","fields":{"notes":"hello"},"codes":[],"revision":0}`, 200)
			do("list", "GET", "/vault/items", "", 200)
			do("get", "GET", "/vault/items/"+id, "", 200)
			do("edit", "PUT", "/vault/items/"+id, `{"id":"`+id+`","kind":"login","title":"Renamed","url":"`+fixture.URL+`/in","fields":{"password":"second-secret"},"revision":1,"removed":["notes"]}`, 200)
			do("stale", "PUT", "/vault/items/"+id, `{"id":"`+id+`","kind":"login","title":"Stale","fields":{},"revision":1}`, 409)
			do("browser", "GET", "/vault/browser", "", 200)
			do("browser-bad", "PUT", "/vault/browser", `{"endpoint":"http://example.com:9222"}`, 400)
			do("browser-portless", "PUT", "/vault/browser", `{"endpoint":"http://127.0.0.1"}`, 400)
			do("browser-set", "PUT", "/vault/browser", `{"endpoint":"http://127.0.0.1:9222"}`, 200)
			do("browser-read", "GET", "/vault/browser", "", 200)

			fill := "/vault/items/" + id + "/fill"
			all := `{"origin":"` + fixture.URL + `","fields":["username","password","code"]}`
			do("fill-invalid", "POST", fill, `{"origin":"https://a.example/x","fields":["password"]}`, 400)
			do("fill-repeat", "POST", fill, `{"origin":"https://a.example","fields":["password","password"]}`, 400)
			do("fill-ungranted", "POST", fill, all, 403)
			do("grant", "PUT", "/network/devices/"+self(t, data)+"/vault-fill", `{"enabled":true}`, 204)
			do("fill", "POST", fill, all, 200)
			do("fill-extra", "POST", fill, `{"origin":"https://other.example","fields":["username"]}`, 200)
			do("fill-origin", "POST", fill, `{"origin":"https://wrong.example","fields":["username"]}`, 403)
			do("fill-unbound", "POST", "/vault/items/plain-note/fill", all, 403)
			do("fill-missing", "POST", "/vault/items/nope/fill", all, 404)
			for range 5 {
				quiet("fill-again", "POST", fill, all, 200)
			}
			do("fill-limit", "POST", fill, all, 429)
			do("fill-locked", "POST", fill, all, 403)

			// A saved connection fills {{vault:...}} only for the entry's own origin.
			do("mcp", "GET", "/agents/peer1/mcp/status", "", 200)
			if authorized.Load() == 0 {
				t.Error("the vault value never reached its origin")
			}

			do("delete-bad", "DELETE", "/vault/items/plain-note?revision=0", "", 400)
			do("delete-stale", "DELETE", "/vault/items/plain-note?revision=9", "", 409)
			do("delete", "DELETE", "/vault/items/plain-note?revision=1", "", 204)
			do("deleted", "GET", "/vault/items/plain-note", "", 404)

			// Imports: counts, refusals and the entries they produce.
			upload := func(label, body string, want int) { do(label, "POST", "/vault/import", body, want) }
			upload("csv", csv, 200)
			upload("csv-again", csv, 200)
			upload("empty-import", " ", 400)
			upload("csv-no-title", "url,password\nhttps://a.example,p\n", 400)
			upload("csv-duplicate", "name,Name\na,b\n", 400)
			upload("csv-quote", "name,password\na,b\"c\n", 400)
			upload("csv-short", "name,password\na\n", 400)
			upload("csv-header-only", "name,password\n", 400)
			upload("json", `[{"title":"From JSON","kind":"api","fields":{"token":"t"}},{"title":"Defaults"}]`, 200)
			upload("json-unknown", `[{"title":"x","nope":1}]`, 400)
			upload("json-invalid-row", `[{"title":"x","kind":"zzz"}]`, 400)
			upload("json-trailing", `[] []`, 400)
			upload("object", `{"a":1}`, 400)
			upload("encrypted", `{"encrypted":true,"items":[]}`, 400)
			upload("1pux", "PK\x03\x04rest", 400)
			upload("raw-kdbx", string(sourceKDBX), 400)
			upload("bitwarden", bitwarden, 200)
			form := func(label, path, password string, file []byte, want int, extra ...string) {
				var body bytes.Buffer
				writer := multipart.NewWriter(&body)
				if file != nil {
					part, _ := writer.CreateFormFile("file", "source.kdbx")
					part.Write(file)
				}
				writer.WriteField("password", password)
				for _, name := range extra {
					writer.WriteField(name, "x")
				}
				writer.Close()
				do(label, "POST", path, body.String(), want, "Content-Type", writer.FormDataContentType())
			}
			form("kdbx-wrong", "/vault/import", "nope", sourceKDBX, 400)
			form("kdbx-extra", "/vault/import", "source-pass", sourceKDBX, 400, "other")
			form("kdbx-twice", "/vault/import", "source-pass", sourceKDBX, 400, "password")
			form("kdbx-nofile", "/vault/import", "source-pass", nil, 400)
			form("kdbx-junk", "/vault/import", "source-pass", []byte("junk"), 400)
			form("kdbx", "/vault/import", "source-pass", sourceKDBX, 200)

			save := func(label, id, body string, want int) { do(label, "POST", "/vault/cards/"+id+"/save", body, want) }
			entry := `{"id":"carditem","kind":"login","title":"From card","url":"","fields":{"password":"card-secret"},"codes":[],"revision":0}`
			save("card-missing", "ghost", entry, 409)
			save("card-stranger", "c-stranger", entry, 409)
			save("card-wrong-action", "c-import", entry, 409)
			save("card-wrong-item", "c-edit", strings.Replace(entry, "carditem", "other", 1), 400)
			save("card-bad-json", "c-edit", "{", 400)
			save("card-save", "c-edit", entry, 200)
			save("card-replay", "c-edit", entry, 200)
			do("card-import-wrong", "POST", "/vault/cards/c-edit/import", "a", 409)
			form("card-import", "/vault/cards/c-import/import", "source-pass", nil, 200)
			form("card-import-done", "/vault/cards/c-import/import", "source-pass", nil, 200)

			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			rows, err := db.Query(`SELECT id, coalesce(json_extract(data,'$.parts[0].vault.status'), json_extract(data,'$.parts[0].text')) FROM messages WHERE id LIKE 'c-%' OR id LIKE 'vault-answer:%' ORDER BY id`)
			if err != nil {
				t.Fatal(err)
			}
			for rows.Next() {
				var message, value string
				if err := rows.Scan(&message, &value); err != nil {
					t.Fatal(err)
				}
				steps = append(steps, "message "+message+" "+value)
			}
			rows.Close()
			var jobs int
			if err := db.QueryRow(`SELECT count(*) FROM jobs WHERE id LIKE 'vault-answer:%'`).Scan(&jobs); err != nil || jobs != 2 {
				t.Fatalf("queued answers: %d %v", jobs, err)
			}

			// The Go package reads the values each server stored.
			opened, err := vault.Open(t.Context(), filepath.Join(data, "vault"), vaultFileKeys{keys})
			if err != nil {
				t.Fatal(err)
			}
			defer opened.Close()
			saved, err := opened.Get(t.Context(), id)
			if err != nil {
				t.Fatal(err)
			}
			slices.Sort(saved.Origins)
			list, err := opened.List(t.Context())
			if err != nil {
				t.Fatal(err)
			}
			for _, summary := range list {
				full, err := opened.Get(t.Context(), summary.ID)
				if err != nil {
					t.Fatal(err)
				}
				if strings.HasPrefix(full.ID, "import_") {
					full.ID = "import"
					text, _ := json.Marshal(full)
					imported[n] = append(imported[n], string(text))
				}
			}
			slices.Sort(imported[n])
			views[n] = []vault.Item{saved}
			if n == 0 {
				reference = steps
				// Keep the Go-written vault for the handover below.
				for _, file := range []string{"vault/vault.kdbx", "keys/password"} {
					source := filepath.Join(data, file)
					if strings.HasPrefix(file, "keys/") {
						source = filepath.Join(keys, "password")
					}
					content, err := os.ReadFile(source)
					if err != nil {
						t.Fatal(err)
					}
					goFiles[file] = content
				}
				return
			}
			if !slices.Equal(steps, reference) {
				for i := range min(len(steps), len(reference)) {
					if steps[i] != reference[i] {
						t.Errorf("differs:\nGo   %s\nRust %s", reference[i], steps[i])
					}
				}
				t.Fatalf("%d Go steps, %d Rust steps", len(reference), len(steps))
			}
		}) {
			return
		}
	}
	if !reflect.DeepEqual(views[0], views[1]) {
		t.Fatalf("stored entries differ:\nGo   %+v\nRust %+v", views[0], views[1])
	}

	if len(imported[0]) < 8 || !slices.Equal(imported[0], imported[1]) {
		t.Fatalf("imported entries differ:\nGo\n%s\nRust\n%s", strings.Join(imported[0], "\n"), strings.Join(imported[1], "\n"))
	}

	t.Run("handover", func(t *testing.T) {
		home := absoluteOctetPath(t, t.TempDir())
		data, keys := filepath.Join(home, "data"), filepath.Join(home, "keys")
		seed(t, data)
		for file, content := range goFiles {
			target := filepath.Join(data, file)
			if strings.HasPrefix(file, "keys/") {
				target = filepath.Join(keys, "password")
			}
			if err := os.MkdirAll(filepath.Dir(target), 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(target, content, 0o600); err != nil {
				t.Fatal(err)
			}
		}
		url, token, stop := startRust(t, home, data, keys)
		do := caller(t, url, token, nil)
		page := do("go-written", "GET", "/vault/items/"+id, "", 200)
		if !strings.Contains(page, `"title":"Renamed"`) || !strings.Contains(page, `"revision":2`) {
			t.Fatalf("Rust read %s", page)
		}
		// Rust recognises what Go imported.
		if again := do("reimport", "POST", "/vault/import", csv, 200); !strings.Contains(again, `"added":0,"skipped":3`) {
			t.Fatalf("Rust reimport of Go entries: %s", again)
		}
		do("rust-edit", "PUT", "/vault/items/"+id, `{"id":"`+id+`","kind":"login","title":"Handed over","url":"https://a.example","fields":{},"revision":2}`, 200)
		do("rust-add", "PUT", "/vault/items/gone", `{"id":"gone","kind":"note","title":"Gone","url":"","fields":{},"codes":[],"revision":0}`, 200)
		do("rust-delete", "DELETE", "/vault/items/gone?revision=1", "", 204)
		stop()
		// History and the deletion record survive for the Go merge and other apps.
		password, err := (vaultFileKeys{keys}).Load()
		if err != nil {
			t.Fatal(err)
		}
		file, err := os.Open(filepath.Join(data, "vault", "vault.kdbx"))
		if err != nil {
			t.Fatal(err)
		}
		defer file.Close()
		raw := gokeepasslib.NewDatabase()
		raw.Credentials = gokeepasslib.NewPasswordCredentials(string(password))
		if err := gokeepasslib.NewDecoder(file).Decode(raw); err != nil {
			t.Fatal(err)
		}
		if err := raw.UnlockProtectedEntries(); err != nil {
			t.Fatal(err)
		}
		var versions []string
		for _, entry := range raw.Content.Root.Groups[0].Entries {
			for _, history := range entry.Histories {
				for _, old := range history.Entries {
					versions = append(versions, old.GetTitle()+"/"+old.GetPassword())
				}
			}
		}
		if !slices.Contains(versions, "Site <&>/first-secret") || !slices.Contains(versions, "Renamed/second-secret") ||
			slices.Index(versions, "Site <&>/first-secret") > slices.Index(versions, "Renamed/second-secret") {
			t.Fatalf("history after a Rust edit: %q", versions)
		}
		deleted := raw.Content.Root.DeletedObjects
		if len(deleted) != 2 || deleted[0].DeletionTime == nil || deleted[1].DeletionTime == nil {
			t.Fatalf("deletion records: %d", len(deleted))
		}
		opened, err := vault.Open(t.Context(), filepath.Join(data, "vault"), vaultFileKeys{keys})
		if err != nil {
			t.Fatal(err)
		}
		defer opened.Close()
		saved, err := opened.Get(t.Context(), id)
		if err != nil {
			t.Fatal(err)
		}
		if saved.Title != "Handed over" || saved.Revision != 3 || saved.Fields["password"] != "second-secret" || saved.Fields["totp"] != seedTOTP || len(saved.Codes) != 2 {
			t.Fatalf("Go read %q revision %d with %d codes", saved.Title, saved.Revision, len(saved.Codes))
		}
	})
}

// vaultSource is a KeePass file another app could have written.
func vaultSource(t *testing.T) []byte {
	t.Helper()
	db := gokeepasslib.NewDatabase(gokeepasslib.WithDatabaseKDBXVersion4())
	db.Credentials = gokeepasslib.NewPasswordCredentials("source-pass")
	value := func(key, content string, protected bool) gokeepasslib.ValueData {
		return gokeepasslib.ValueData{Key: key, Value: gokeepasslib.V{Content: content, Protected: wrappers.NewBoolWrapper(protected)}}
	}
	entry := func(tags string, values ...gokeepasslib.ValueData) gokeepasslib.Entry {
		made := gokeepasslib.NewEntry()
		made.Tags, made.Values = tags, values
		return made
	}
	child := gokeepasslib.NewGroup()
	child.Name = "Banking"
	child.Entries = []gokeepasslib.Entry{
		entry("b;a", value("Title", "Kdbx login", false), value("UserName", "me", false), value("Password", "p&<w", true),
			value("URL", "https://bank.example", false), value("Zeta", "last first", false), value("Alpha", "then this", true), value("Notes", "kept", false)),
		entry("", value("Title", "Kdbx card", false), value("Card Number", "4000", true), value("CVV", "999", true), value("Name on Card", "N", false)),
		entry("", value("Title", "Kdbx wifi", false), value("SSID", "home", false), value("Password", "wifi", true)),
		entry("", value("Title", "Kdbx key", false), value("API Key", "k", true)),
		entry("", value("Password", "untitled", true), value("Recovery Codes", "x;y", false)),
		entry("", value("Title", "Kdbx broken passkey", false), value("KPEX_PASSKEY_RELYING_PARTY", "example.com", false)),
	}
	root := gokeepasslib.NewGroup()
	root.Name = "Source"
	root.Groups = []gokeepasslib.Group{child}
	db.Content.Root.Groups = []gokeepasslib.Group{root}
	if err := db.LockProtectedEntries(); err != nil {
		t.Fatal(err)
	}
	var out bytes.Buffer
	if err := gokeepasslib.NewEncoder(&out).Encode(db); err != nil {
		t.Fatal(err)
	}
	return out.Bytes()
}
