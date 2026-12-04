//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"io"
	"log/slog"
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
		for _, statement := range []string{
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
		if len(versions) < 2 || versions[0] != "Site <&>/first-secret" || versions[len(versions)-1] != "Renamed/second-secret" {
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
