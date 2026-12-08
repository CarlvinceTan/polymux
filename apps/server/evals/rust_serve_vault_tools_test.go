//go:build unix

package evals

import (
	"bytes"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"database/sql"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

// vaultToolEnv is what one server's run of the vault tools can point at.
type vaultToolEnv struct {
	home, folder, fixture, browser string
	items                          map[string]string
}

type vaultToolCall struct {
	id, name string
	args     func(env *vaultToolEnv) map[string]any
	// after reports what the call left behind (a file, requests the fixture saw).
	after func(env *vaultToolEnv) string
}

func fixedArgs(args map[string]any) func(*vaultToolEnv) map[string]any {
	return func(*vaultToolEnv) map[string]any { return args }
}

// vaultFixture records the HTTP requests a vault_request makes, replying by path.
type vaultFixture struct {
	mu       sync.Mutex
	requests []string
	server   *httptest.Server
}

func newVaultFixture() *vaultFixture {
	f := &vaultFixture{}
	f.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		headers := []string{}
		for _, name := range []string{"Authorization", "Content-Type", "X-Key"} {
			if value := r.Header.Get(name); value != "" {
				headers = append(headers, name+"="+value)
			}
		}
		f.mu.Lock()
		f.requests = append(f.requests, fmt.Sprintf("%s %s %s %q", r.Method, r.URL.RequestURI(), strings.Join(headers, ";"), body))
		f.mu.Unlock()
		switch r.URL.Path {
		case "/redirect":
			http.Redirect(w, r, "/ok", http.StatusFound)
		case "/fail":
			w.WriteHeader(http.StatusInternalServerError)
			_, _ = w.Write([]byte("secret-body"))
		case "/missing":
			w.WriteHeader(http.StatusNotFound)
		default:
			w.Header().Set("Set-Cookie", "session=secret")
			_, _ = w.Write([]byte("secret-body"))
		}
	}))
	return f
}

func (f *vaultFixture) drain() string {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := strings.Join(f.requests, "\n")
	f.requests = nil
	return out
}

// vaultCDP is a Chromium debugging endpoint that records each method and its parameters.
type vaultCDP struct {
	mu      sync.Mutex
	records []string
	server  *httptest.Server
	origin  string
	polls   int
}

func newVaultCDP(origin string, targets int) *vaultCDP {
	c := &vaultCDP{origin: origin}
	upgrader := websocket.Upgrader{}
	mux := http.NewServeMux()
	mux.HandleFunc("/json/list", func(w http.ResponseWriter, r *http.Request) {
		list := []map[string]any{{"id": "other", "type": "page", "url": "https://elsewhere.example/", "webSocketDebuggerUrl": "ws://" + r.Host + "/devtools/page/other"}}
		for n := range targets {
			list = append(list, map[string]any{"id": fmt.Sprintf("page%d", n), "type": "page", "url": c.origin + "/login", "webSocketDebuggerUrl": "ws://" + r.Host + fmt.Sprintf("/devtools/page/page%d", n)})
		}
		list = append(list, map[string]any{"id": "worker", "type": "service_worker", "url": c.origin + "/sw.js", "webSocketDebuggerUrl": "ws://" + r.Host + "/devtools/page/worker"})
		_ = json.NewEncoder(w).Encode(list)
	})
	mux.HandleFunc("/devtools/page/", func(w http.ResponseWriter, r *http.Request) {
		socket, err := upgrader.Upgrade(w, r, nil)
		if err != nil {
			return
		}
		defer socket.Close()
		c.record("connect " + strings.TrimPrefix(r.URL.Path, "/devtools/page/"))
		for {
			var message struct {
				ID     int             `json:"id"`
				Method string          `json:"method"`
				Params json.RawMessage `json:"params"`
			}
			if socket.ReadJSON(&message) != nil {
				return
			}
			var params any
			_ = json.Unmarshal(message.Params, &params)
			canonical, _ := json.Marshal(params)
			c.record(message.Method + " " + string(canonical))
			result := map[string]any{}
			switch message.Method {
			case "Page.getFrameTree":
				result = map[string]any{"frameTree": map[string]any{"frame": map[string]any{"id": "frame-1"}}}
			case "Page.createIsolatedWorld":
				result = map[string]any{"executionContextId": 7}
			case "Runtime.evaluate":
				result = map[string]any{"result": map[string]any{"objectId": "document-1"}}
			case "Runtime.callFunctionOn":
				var call struct {
					Arguments []struct {
						Value json.RawMessage `json:"value"`
					} `json:"arguments"`
				}
				_ = json.Unmarshal(message.Params, &call)
				var bindings []any
				if len(call.Arguments) == 2 {
					_ = json.Unmarshal(call.Arguments[1].Value, &bindings)
				}
				result = map[string]any{"result": map[string]any{"value": len(bindings)}}
			case "WebAuthn.addVirtualAuthenticator":
				result = map[string]any{"authenticatorId": "auth-1"}
			case "WebAuthn.getCredentials":
				c.mu.Lock()
				c.polls++
				polls := c.polls
				c.mu.Unlock()
				count := 0
				if polls > 1 {
					count = 5
				}
				result = map[string]any{"credentials": []map[string]any{{"credentialId": "AQID", "signCount": count}}}
			}
			_ = socket.WriteJSON(map[string]any{"id": message.ID, "result": result})
		}
	})
	c.server = httptest.NewServer(mux)
	return c
}

func (c *vaultCDP) record(line string) {
	c.mu.Lock()
	c.records = append(c.records, line)
	c.mu.Unlock()
}

// settled waits for the passkey ceremony to finish and clean up.
func (c *vaultCDP) settled() {
	for range 100 {
		c.mu.Lock()
		done := slices.ContainsFunc(c.records, func(line string) bool { return strings.HasPrefix(line, "WebAuthn.removeVirtualAuthenticator") })
		c.mu.Unlock()
		if done {
			return
		}
		time.Sleep(100 * time.Millisecond)
	}
}

func (c *vaultCDP) drain() string {
	c.mu.Lock()
	defer c.mu.Unlock()
	out := strings.Join(c.records, "\n")
	c.records, c.polls = nil, 0
	return out
}

func vaultPasskeyPEM(t *testing.T) string {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	der, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		t.Fatal(err)
	}
	return string(pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: der}))
}

// TestRustServeVaultTools has Go and Rust run the same scripted vault_* calls and compares
// what the model is told, the files written, the requests a destination receives, and what a
// Chromium endpoint is asked.
func TestRustServeVaultTools(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	passkeyPEM := vaultPasskeyPEM(t)
	file := func(env *vaultToolEnv, name string) string {
		data, err := os.ReadFile(filepath.Join(env.home, "out", name))
		if err != nil {
			return name + ": " + strings.ReplaceAll(err.Error(), env.home, "HOME")
		}
		info, _ := os.Stat(filepath.Join(env.home, "out", name))
		return fmt.Sprintf("%s: %q mode %v", name, data, info.Mode().Perm())
	}
	out := func(name string) string { return "@home/out/" + name }
	const (
		login   = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
		other   = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
		passkey = "cccccccccccccccccccccccccccccccc"
		missing = "dddddddddddddddddddddddddddddddd"
	)
	var cdp *vaultCDP
	var fixture *vaultFixture
	requests := func(*vaultToolEnv) string { return fixture.drain() }
	calls := []vaultToolCall{
		{id: "search", name: "tool_search", args: fixedArgs(map[string]any{"query": "vault"})},
		{id: "search-again", name: "tool_search", args: fixedArgs(map[string]any{"query": "passkey chromium authenticator"})},
		{id: "search-secret", name: "tool_search", args: fixedArgs(map[string]any{"query": "delete saved named API credential", "limit": 1})},
		{id: "search-key", name: "tool_search", args: fixedArgs(map[string]any{"query": "PGPASSFILE netrc", "limit": 1})},
		{id: "search-none", name: "tool_search", args: fixedArgs(map[string]any{"query": "zzzz qqqq"})},
		{id: "search-empty", name: "tool_search", args: fixedArgs(map[string]any{"query": "  "})},
		{id: "search-limit", name: "tool_search", args: fixedArgs(map[string]any{"query": "agent", "limit": 1.5})},
		{id: "list", name: "vault_list", args: fixedArgs(map[string]any{})},
		{id: "list-args", name: "vault_list", args: fixedArgs(map[string]any{"extra": 1})},
		{id: "write-password", name: "vault_write", args: fixedArgs(map[string]any{"id": login, "field": "password", "path": out("pw.txt")}), after: func(e *vaultToolEnv) string { return file(e, "pw.txt") }},
		{id: "write-notes", name: "vault_write", args: fixedArgs(map[string]any{"id": login, "field": "notes", "path": out("notes.txt")}), after: func(e *vaultToolEnv) string { return file(e, "notes.txt") }},
		{id: "write-overwrite", name: "vault_write", args: fixedArgs(map[string]any{"id": login, "field": "username", "path": out("pw.txt")}), after: func(e *vaultToolEnv) string { return file(e, "pw.txt") }},
		{id: "write-relative", name: "vault_write", args: fixedArgs(map[string]any{"id": login, "field": "password", "path": "pw.txt"})},
		{id: "write-field", name: "vault_write", args: fixedArgs(map[string]any{"id": login, "field": "nope", "path": out("nope.txt")}), after: func(e *vaultToolEnv) string { return file(e, "nope.txt") }},
		{id: "write-item", name: "vault_write", args: fixedArgs(map[string]any{"id": missing, "field": "password", "path": out("gone.txt")}), after: func(e *vaultToolEnv) string { return file(e, "gone.txt") }},
		{id: "write-dir", name: "vault_write", args: fixedArgs(map[string]any{"id": login, "field": "password", "path": out("no/such/dir/file.txt")})},
		{id: "write-recovery", name: "vault_write", args: fixedArgs(map[string]any{"id": login, "field": "recovery", "path": out("code.txt")}), after: func(e *vaultToolEnv) string { return file(e, "code.txt") }},
		{id: "write-recovery-two", name: "vault_write", args: fixedArgs(map[string]any{"id": login, "field": "recovery", "path": out("code2.txt")}), after: func(e *vaultToolEnv) string { return file(e, "code2.txt") }},
		{id: "write-recovery-none", name: "vault_write", args: fixedArgs(map[string]any{"id": login, "field": "recovery", "path": out("code3.txt")}), after: func(e *vaultToolEnv) string { return file(e, "code3.txt") }},
		{id: "write-missing-arg", name: "vault_write", args: fixedArgs(map[string]any{"id": login})},
		{id: "list-after", name: "vault_list", args: fixedArgs(map[string]any{})},
		{id: "request-basic", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": e.fixture + "/ok", "method": "GET", "auth": "basic"}
		}, after: requests},
		{id: "request-post", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": e.fixture + "/ok?x=1", "method": "POST", "fields": map[string]any{"pass": "password", "user": "username"}, "values": map[string]any{"note": "hello"}}
		}, after: requests},
		{id: "request-form", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": e.fixture + "/ok", "method": "PUT", "form": true, "fields": map[string]any{"pass": "password"}, "values": map[string]any{"a": "b c"}}
		}, after: requests},
		{id: "request-totp", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": e.fixture + "/ok", "method": "PATCH", "fields": map[string]any{"code": "totp"}}
		}, after: func(*vaultToolEnv) string {
			return regexp.MustCompile(`[0-9]{6}`).ReplaceAllString(fixture.drain(), "CODE")
		}},
		{id: "request-redirect", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": e.fixture + "/redirect", "method": "GET"}
		}, after: requests},
		{id: "request-fail", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": e.fixture + "/fail", "method": "DELETE"}
		}, after: requests},
		{id: "request-404", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": e.fixture + "/missing", "method": "HEAD"}
		}, after: requests},
		{id: "request-origin", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": "https://example.com/ok", "method": "GET"}
		}, after: requests},
		{id: "request-method", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": e.fixture + "/ok", "method": "TRACE"}
		}, after: requests},
		{id: "request-recovery", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": other, "url": e.fixture + "/ok", "method": "POST", "fields": map[string]any{"code": "recovery"}}
		}, after: requests},
		{id: "request-template", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": e.fixture + "/ok", "method": "POST", "values": map[string]any{"k": "{{vault:" + login + ":password}}"}}
		}, after: requests},
		{id: "request-field", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": login, "url": e.fixture + "/ok", "method": "POST", "fields": map[string]any{"x": "nope"}}
		}, after: requests},
		{id: "request-item", name: "vault_request", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"id": missing, "url": e.fixture + "/ok", "method": "GET"}
		}, after: requests},
		{id: "manage-add", name: "vault_manage", args: fixedArgs(map[string]any{"operation": "add", "title": "New one", "kind": "login", "url": "https://new.example.com"})},
		{id: "manage-add-bad", name: "vault_manage", args: fixedArgs(map[string]any{"operation": "add", "title": "New two", "kind": "nonsense"})},
		{id: "manage-edit", name: "vault_manage", args: fixedArgs(map[string]any{"operation": "edit", "id": login})},
		{id: "manage-edit-missing", name: "vault_manage", args: fixedArgs(map[string]any{"operation": "edit", "id": missing})},
		{id: "manage-delete", name: "vault_manage", args: fixedArgs(map[string]any{"operation": "delete", "id": other, "revision": 99})},
		{id: "manage-delete-bare", name: "vault_manage", args: fixedArgs(map[string]any{"operation": "delete", "id": other})},
		{id: "manage-browser-bad", name: "vault_manage", args: fixedArgs(map[string]any{"operation": "browser", "endpoint": "https://example.com"})},
		{id: "manage-unknown", name: "vault_manage", args: fixedArgs(map[string]any{"operation": "explode"})},
		{id: "fill-unset", name: "vault_fill", args: fixedArgs(map[string]any{"id": login})},
		{id: "passkey-unset", name: "vault_passkey", args: fixedArgs(map[string]any{"id": passkey})},
		{id: "passkey-poll-unknown", name: "vault_passkey", args: fixedArgs(map[string]any{"operation": "0123456789abcdef0123456789abcdef"})},
		{id: "browser-set", name: "vault_manage", args: func(e *vaultToolEnv) map[string]any {
			return map[string]any{"operation": "browser", "endpoint": e.browser}
		}},
		{id: "fill-default", name: "vault_fill", args: fixedArgs(map[string]any{"id": login}), after: func(*vaultToolEnv) string { return cdp.drain() }},
		{id: "fill-bindings", name: "vault_fill", args: fixedArgs(map[string]any{"id": login, "bindings": []map[string]any{{"field": "password", "selector": "#pw"}, {"field": "notes", "selector": "textarea"}}}), after: func(*vaultToolEnv) string { return cdp.drain() }},
		{id: "fill-totp", name: "vault_fill", args: fixedArgs(map[string]any{"id": login, "bindings": []map[string]any{{"field": "totp", "selector": "#otp"}}}), after: func(*vaultToolEnv) string {
			return regexp.MustCompile(`"value":"[0-9]{6}"`).ReplaceAllString(cdp.drain(), `"value":"CODE"`)
		}},
		{id: "fill-selector", name: "vault_fill", args: fixedArgs(map[string]any{"id": login, "bindings": []map[string]any{{"field": "password", "selector": ""}}})},
		{id: "fill-many", name: "vault_fill", args: fixedArgs(map[string]any{"id": login, "bindings": make([]map[string]any, 17)})},
		{id: "fill-nowebsite", name: "vault_fill", args: fixedArgs(map[string]any{"id": passkey, "target": "page0"}), after: func(*vaultToolEnv) string { return cdp.drain() }},
		{id: "fill-target", name: "vault_fill", args: fixedArgs(map[string]any{"id": login, "target": "page0"}), after: func(*vaultToolEnv) string { return cdp.drain() }},
		{id: "fill-target-none", name: "vault_fill", args: fixedArgs(map[string]any{"id": login, "target": "page9"}), after: func(*vaultToolEnv) string { return cdp.drain() }},
		{id: "fill-item", name: "vault_fill", args: fixedArgs(map[string]any{"id": missing})},
		{id: "passkey-start", name: "vault_passkey", args: fixedArgs(map[string]any{"id": passkey}), after: func(*vaultToolEnv) string { return cdp.drain() }},
		{id: "passkey-again", name: "vault_passkey", args: fixedArgs(map[string]any{"id": passkey, "target": "page0"})},
		{id: "passkey-not-passkey", name: "vault_passkey", args: fixedArgs(map[string]any{"id": login})},
		{id: "reveal", name: "vault_reveal", args: fixedArgs(map[string]any{"id": login, "field": "password"})},
		{id: "import-missing", name: "vault_import", args: fixedArgs(map[string]any{"path": "nope.csv"})},
		{id: "import-csv", name: "vault_import", args: fixedArgs(map[string]any{"path": "import.csv"})},
		{id: "import-again", name: "vault_import", args: fixedArgs(map[string]any{"path": "import.csv"})},
		{id: "import-columns", name: "vault_import", args: fixedArgs(map[string]any{"path": "odd.csv", "columns": map[string]any{"title": "Site", "password": "Secret", "username": "Who"}})},
		{id: "import-json", name: "vault_import", args: fixedArgs(map[string]any{"path": "import.json"})},
		{id: "import-dir", name: "vault_import", args: fixedArgs(map[string]any{"path": "."})},
		{id: "import-keypath", name: "vault_import", args: fixedArgs(map[string]any{"path": "import.csv", "keyPath": "key.bin"})},
		{id: "import-junk", name: "vault_import", args: fixedArgs(map[string]any{"path": "junk.bin"})},
		{id: "list-end", name: "vault_list", args: fixedArgs(map[string]any{})},
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			fixture = newVaultFixture()
			defer fixture.server.Close()
			env := &vaultToolEnv{items: map[string]string{}}
			env.home = absoluteOctetPath(t, t.TempDir())
			env.fixture = fixture.server.URL
			cdp = newVaultCDP(strings.Replace(fixture.server.URL, "127.0.0.1", "localhost", 1), 1)
			defer cdp.server.Close()
			env.browser = cdp.server.URL
			var seen []string
			var declared string
			record := func(call vaultToolCall, req *ChatRequest) {
				seen = append(seen, call.id+": "+vaultToolText(toolTranscript(req, call.id)))
				if call.after != nil {
					seen = append(seen, call.id+" after: "+call.after(env))
				}
			}
			steps := []Step{Fixed(func(req *ChatRequest) error { return nil }, TextReply("Orchard here."))}
			for i, call := range calls {
				prev := i - 1
				steps = append(steps, Fixed(func(req *ChatRequest) error {
					if prev >= 0 {
						record(calls[prev], req)
					}
					if prev == 0 {
						names := map[string]bool{}
						for _, name := range declaredTools(t, req) {
							if strings.HasPrefix(name, "vault_") {
								names[name] = true
							}
						}
						// Go loads the tools in search order and Rust declares them up front, so only the set is compared.
						loaded := filter(declaredTools(t, req), names)
						slices.Sort(loaded)
						declared = strings.Join(loaded, ",")
						seen = append(seen, "schemas: "+fileSchemaJSON(t, req, names))
					}
					return nil
				}, ToolReply(call.id, call.name, withHome(t, call.args(env), env.home))))
			}
			steps = append(steps, Fixed(func(req *ChatRequest) error {
				record(calls[len(calls)-1], req)
				return nil
			}, TextReply("Tools done.")))
			// A later turn starts with the deferred tools unloaded again.
			steps = append(steps,
				Fixed(func(*ChatRequest) error { return nil }, ToolReply("again", "tool_search", map[string]any{"query": "passkey authenticator virtual presence", "limit": 3})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, "again: "+vaultToolText(toolTranscript(req, "again")))
					return nil
				}, TextReply("Searched again.")))
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			data := filepath.Join(env.home, "data")
			bin.env = append(bin.env, "POLYMUX_VAULT_TEST_KEYS="+filepath.Join(env.home, "vaultkeys"))
			process := startServe(t, bin, env.home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			call := func(label, method, path, body string, want int) []byte {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, want)
				defer resp.Body.Close()
				var page bytes.Buffer
				_, _ = page.ReadFrom(resp.Body)
				return page.Bytes()
			}
			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			env.folder = filepath.Join(data, "agents", bot.ID)
			for _, dir := range []string{env.folder, filepath.Join(env.home, "out")} {
				if err := os.MkdirAll(dir, 0o700); err != nil {
					t.Fatal(err)
				}
			}
			for name, content := range map[string]string{
				"import.csv":  "name,url,username,password,notes\nFirst,https://one.example.com,ann,pw-one,note one\nSecond,https://two.example.com,bob,pw-two,\n",
				"odd.csv":     "Site,Who,Secret\nOdd,cat,pw-odd\n",
				"import.json": `[{"id":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","kind":"login","title":"From JSON","url":"https://json.example.com","fields":{"password":"pw-json"},"codes":[],"revision":0}]`,
				"junk.bin":    "\x00\x01\x02 not a vault",
				"key.bin":     "key",
			} {
				if err := os.WriteFile(filepath.Join(env.folder, name), []byte(content), 0o600); err != nil {
					t.Fatal(err)
				}
			}
			put := func(id, body string) { call("item "+id, "PUT", "/vault/items/"+id, body, 200) }
			put(login, `{"id":"`+login+`","kind":"login","title":"Main login","url":"`+env.fixture+`","fields":{"username":"owner","password":"s3cret-pass","totp":"JBSWY3DPEHPK3PXP","notes":"remember me"},"codes":[{"id":"one","value":"rec-one"},{"id":"two","value":"rec-two"}],"revision":0}`)
			put(other, `{"id":"`+other+`","kind":"login","title":"Other login","url":"https://other.example.com","fields":{"username":"someone","password":"other-pass"},"codes":[{"id":"x","value":"only-code"}],"revision":0}`)
			put(passkey, mustJSON(t, map[string]any{"id": passkey, "kind": "passkey", "title": "Key", "url": "http://localhost:" + strings.Split(fixture.server.URL, ":")[2],
				"fields": map[string]any{"rpID": "localhost", "credentialID": "AQID", "userHandle": "BAUG", "privateKey": passkeyPEM, "username": "ann", "signCount": "2"}, "codes": []any{}, "revision": 0}))
			call("files", "POST", "/threads/"+bot.ID+"/messages", `{"id":"files","text":"Use the vault."}`, 202)
			awaitServeTurn(t, db, "files", "completed", "done")
			call("again", "POST", "/threads/"+bot.ID+"/messages", `{"id":"again","text":"Search once more."}`, 202)
			awaitServeTurn(t, db, "again", "completed", "done")
			seen = append(seen, "declared: "+declared)
			cdp.settled()
			seen = append(seen, "final cdp: "+cdp.drain())
			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			volatile := regexp.MustCompile(`vault:[0-9a-f-]+:[0-9a-f]+|[0-9a-f]{32}`)
			compared := make([]string, len(seen))
			for i, line := range seen {
				line = regexp.MustCompile(`"message_id":"vault:[^"]*"`).ReplaceAllString(line, `"message_id":"MSG"`)
				line = strings.NewReplacer(env.home, "HOME", bot.ID, "AGENT", "/private", "", fixture.server.URL, "FIXTURE", cdp.server.URL, "CDP", strings.TrimPrefix(fixture.server.URL, "http://127.0.0.1:"), "PORT", strings.TrimPrefix(cdp.server.URL, "http://127.0.0.1:"), "CDPPORT").Replace(line)
				compared[i] = volatile.ReplaceAllStringFunc(line, func(match string) string {
					for _, known := range []string{login, other, passkey, missing} {
						if match == known {
							return match
						}
					}
					return "ID"
				})
			}
			if reference == nil {
				reference = compared
				if dump := os.Getenv("POLYMUX_DUMP_VAULT_TOOLS"); dump != "" {
					_ = os.WriteFile(dump, []byte(strings.Join(compared, "\n---\n")), 0o600)
				}
			} else if !reflect.DeepEqual(compared, reference) {
				for i := range min(len(compared), len(reference)) {
					if compared[i] != reference[i] {
						t.Errorf("%s differs\nRust: %s\nGo:   %s", strings.SplitN(reference[i], ":", 2)[0], compared[i], reference[i])
					}
				}
				t.Fatalf("recorded %d vs %d", len(compared), len(reference))
			}
		}) {
			return
		}
	}
}

var validationFailed = regexp.MustCompile(`(?s)^tool: <harness>\n\[error\] Validation failed for tool.*|^tool: tool call was not executed because its arguments do not satisfy the advertised schema.*`)

// vaultToolText hides what the two runtimes word differently: the harness block
// around a failed call, and the report of arguments that fail the schema.
func vaultToolText(text string) string {
	if validationFailed.MatchString(text) {
		return "tool: arguments refused by the schema"
	}
	text = strings.TrimSuffix(strings.Replace(text, "<harness>\n[error] ", "", 1), "\n</harness>")
	return text
}

// withHome turns @home in a call's arguments into this run's home folder.
func withHome(t *testing.T, args map[string]any, home string) map[string]any {
	t.Helper()
	data, err := json.Marshal(args)
	if err != nil {
		t.Fatal(err)
	}
	var out map[string]any
	if err := json.Unmarshal([]byte(strings.ReplaceAll(string(data), "@home", home)), &out); err != nil {
		t.Fatal(err)
	}
	return out
}

func mustJSON(t *testing.T, value any) string {
	t.Helper()
	data, err := json.Marshal(value)
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}
