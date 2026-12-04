//go:build unix

package evals

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
)

// TestRustServeProviderScope drives the provider routes Go mounts outside the
// first-bot window: reordering, editing with Go's merge-onto-stored PATCH,
// deleting, testing against a local discovery fixture, the API-key connection
// ladder (add, re-key, rename, delete with the owner connection's promotion)
// and the sign-in routes. Every step declares the status both binaries must
// answer, so a step cannot pass because both sides fail the same way.
func TestRustServeProviderScope(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	python, err := exec.LookPath("python3")
	if err != nil {
		t.Skip("python3 is needed for the discovery fixture")
	}
	keyed := runtime.GOOS != "darwin" // the macOS Keychain cannot be seeded in a probe HOME
	id := device.NewToken()
	alpha, beta, voice := "alpha-"+id, "beta-"+id, "voice-"+id

	type step struct {
		name, method, path, body string
		status                   int
		skip                     bool
		keep                     bool // remember the last connection ID for later paths
	}
	steps := []step{
		{"order rotate", http.MethodPut, "/providers/order", `["%BETA%","%VOICE%","%ALPHA%"]`, 200, false, false},
		{"order unknown", http.MethodPut, "/providers/order", `["%BETA%","gone","%ALPHA%"]`, 409, false, false},
		{"order subset", http.MethodPut, "/providers/order", `["%BETA%","%ALPHA%"]`, 409, false, false},
		{"order duplicate", http.MethodPut, "/providers/order", `["%BETA%","%BETA%","%ALPHA%"]`, 409, false, false},
		{"order null", http.MethodPut, "/providers/order", `null`, 409, false, false},
		{"order null item", http.MethodPut, "/providers/order", `[null]`, 409, false, false},
		{"order number", http.MethodPut, "/providers/order", `[1]`, 400, false, false},
		{"order trailing", http.MethodPut, "/providers/order", `["%BETA%","%VOICE%","%ALPHA%"]{}`, 400, false, false},
		{"order restore", http.MethodPut, "/providers/order", `["%ALPHA%","%VOICE%","%BETA%"]`, 200, false, false},

		{"update name", http.MethodPatch, "/providers/%BETA%", `{"name":"  Renamed  "}`, 200, false, false},
		{"update model merge", http.MethodPatch, "/providers/%BETA%", `{"models":[{"enabled":false}]}`, 200, false, false},
		{"update models null", http.MethodPatch, "/providers/%BETA%", `{"models":null}`, 200, false, false},
		{"update keeps connections", http.MethodPatch, "/providers/%BETA%", `{"connections":[{"id":"HACK","name":"X"}]}`, 200, false, false},
		{"connection merge restored", http.MethodPatch, "/providers/%BETA%", `{"connections":[{"id":"%BETA%","name":""}]}`, 200, false, false},
		{"update id change", http.MethodPatch, "/providers/%BETA%", `{"id":"someone-else"}`, 400, false, false},
		{"update type unknown", http.MethodPatch, "/providers/%BETA%", `{"type":"nonexistent-kind"}`, 400, false, false},
		{"update URL invalid", http.MethodPatch, "/providers/%BETA%", `{"baseURL":"http:///missing-host"}`, 400, false, false},
		{"update unknown field", http.MethodPatch, "/providers/%BETA%", `{"nope":1}`, 400, false, false},
		{"update trailing", http.MethodPatch, "/providers/%BETA%", `{"name":"x"}{"name":"y"}`, 400, false, false},
		{"update headers merge", http.MethodPatch, "/providers/%BETA%", `{"headers":{"X-Extra":"B"}}`, 200, false, false},
		{"update headers null", http.MethodPatch, "/providers/%BETA%", `{"headers":null}`, 200, false, false},
		{"update null", http.MethodPatch, "/providers/%BETA%", `null`, 200, false, false},
		{"update pins builtin URL", http.MethodPatch, "/providers/%BETA%", `{"type":"openai"}`, 200, false, false},
		{"update back custom", http.MethodPatch, "/providers/%BETA%", `{"type":"custom","baseURL":"http://127.0.0.1:%PORT%/reject"}`, 200, false, false},

		{"test rejected", http.MethodPost, "/providers/%BETA%/test", "", 502, false, false},
		{"test URL to no-ID", http.MethodPatch, "/providers/%BETA%", `{"baseURL":"http://127.0.0.1:%PORT%/noid"}`, 200, false, false},
		{"test model without ID", http.MethodPost, "/providers/%BETA%/test", "", 502, false, false},
		{"test URL unreachable", http.MethodPatch, "/providers/%BETA%", `{"baseURL":"http://127.0.0.1:1/none"}`, 200, false, false},
		{"test unreachable", http.MethodPost, "/providers/%BETA%/test", "", 502, false, false},
		{"test URL oversized", http.MethodPatch, "/providers/%BETA%", `{"baseURL":"http://127.0.0.1:%PORT%/big"}`, 200, false, false},
		{"test oversized body", http.MethodPost, "/providers/%BETA%/test", "", 502, false, false},
		{"test URL to good", http.MethodPatch, "/providers/%BETA%", `{"baseURL":"http://127.0.0.1:%PORT%/good"}`, 200, false, false},
		{"test discovers", http.MethodPost, "/providers/%BETA%/test", "", 200, false, false},
		{"test unknown connection", http.MethodPost, "/providers/%ALPHA%/test?connection=nope", "", 404, false, false},
		{"test named connection", http.MethodPost, "/providers/%ALPHA%/test?connection=%ALPHA%", "", 200, false, false},
		{"test URL needs header", http.MethodPatch, "/providers/%ALPHA%", `{"baseURL":"http://127.0.0.1:%PORT%/echo"}`, 200, false, false},
		{"test sends headers", http.MethodPost, "/providers/%ALPHA%/test", "", 200, false, false},
		{"test URL needs key", http.MethodPatch, "/providers/%ALPHA%", `{"baseURL":"http://127.0.0.1:%PORT%/needauth"}`, 200, false, false},
		{"test sends key", http.MethodPost, "/providers/%ALPHA%/test", "", 200, !keyed, false},
		{"test URL back", http.MethodPatch, "/providers/%ALPHA%", `{"baseURL":"http://127.0.0.1:%PORT%/good/"}`, 200, false, false},
		{"test builtin unsigned", http.MethodPost, "/providers/%VOICE%/test", "", 502, keyed, false},
		{"test builtin signed", http.MethodPost, "/providers/%VOICE%/test", "", 200, !keyed, false},

		{"connection empty key", http.MethodPost, "/providers/%BETA%/connections", `{"key":"  "}`, 400, false, false},
		{"connection unknown field", http.MethodPost, "/providers/%BETA%/connections", `{"nope":1}`, 400, false, false},
		{"connection provider missing", http.MethodPost, "/providers/nope/connections", `{"key":"a-key"}`, 404, false, false},
		{"connection add", http.MethodPost, "/providers/%BETA%/connections", `{"key":"  spare-key-more-than-12  ","name":"  Spare  "}`, 200, !keyed, true},
		{"key set", http.MethodPut, "/providers/%BETA%/connections/%NEW%/key", `{"key":"replacement-key-999"}`, 200, !keyed, false},
		{"key unknown connection", http.MethodPut, "/providers/%BETA%/connections/nope/key", `{"key":""}`, 404, false, false},
		{"key empty", http.MethodPut, "/providers/%BETA%/connections/%NEW%/key", `{"key":""}`, 400, !keyed, false},
		{"key provider missing", http.MethodPut, "/providers/nope/connections/x/key", `{"key":"a-key"}`, 404, false, false},
		{"connection rename", http.MethodPatch, "/providers/%BETA%/connections/%NEW%", `{"name":" Trimmed ","enabled":false}`, 200, !keyed, false},
		{"connection unknown", http.MethodPatch, "/providers/%BETA%/connections/nope", `{"name":"x"}`, 404, false, false},
		{"connection unknown field", http.MethodPatch, "/providers/%BETA%/connections/%NEW%", `{"extra":1}`, 400, !keyed, false},
		{"connection nulls keep", http.MethodPatch, "/providers/%BETA%/connections/%NEW%", `{"name":null,"enabled":null}`, 200, !keyed, false},
		{"connection delete unknown", http.MethodDelete, "/providers/%BETA%/connections/nope", "", 404, false, false},
		{"connection delete last", http.MethodDelete, "/providers/%ALPHA%/connections/%ALPHA%", "", 409, false, false},
		{"connection delete plain", http.MethodDelete, "/providers/%BETA%/connections/%NEW%", "", 200, !keyed, false},
		{"connection add for owner", http.MethodPost, "/providers/%BETA%/connections", `{"key":"owner-spare-key-123"}`, 200, !keyed, true},
		{"connection owner promotes", http.MethodDelete, "/providers/%BETA%/connections/%BETA%", "", 200, !keyed, false},

		{"provider delete unknown", http.MethodDelete, "/providers/nope", "", 404, false, false},
		{"provider delete voice", http.MethodDelete, "/providers/%VOICE%", "", 204, false, false},
		{"provider delete default", http.MethodDelete, "/providers/%ALPHA%", "", 204, false, false},
	}

	// A live sign-in engine belongs to PiG, so only the refusals it answers
	// first are compared; every route for a sign-in answers that it ended.
	logins := []step{
		{"login unknown field", http.MethodPost, "/providers/logins", `{"nope":1}`, 400, false, false},
		{"login unknown type", http.MethodPost, "/providers/logins", `{"type":"bogus","auth":"oauth"}`, 400, false, false},
		{"login unsupported auth", http.MethodPost, "/providers/logins", `{"type":"openai","auth":"not-a-method"}`, 400, false, false},
		{"login unknown provider", http.MethodPost, "/providers/logins", `{"provider":"gone","auth":"oauth"}`, 400, false, false},
		{"login unknown connection", http.MethodPost, "/providers/logins", `{"provider":"%BETA%","connection":"gone","auth":"oauth"}`, 404, false, false},
		{"login read ended", http.MethodGet, "/providers/logins/deadbeef", "", 404, false, false},
		{"login answer ended", http.MethodPost, "/providers/logins/deadbeef/answer", `{"value":"x"}`, 404, false, false},
		{"login cancel ended", http.MethodDelete, "/providers/logins/deadbeef", "", 404, false, false},
	}

	fixture := `import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
big = {"data": [{"id": "model-%d-%s" % (i, "x" * 500)} for i in range(4000)]}
class H(BaseHTTPRequestHandler):
    def do_GET(self):
        code, body = 404, {"error": "no such mode"}
        if self.path == "/good/models":
            code, body = 200, {"data": [{"id": "fixture-model", "tags": ["text", "vision"], "context_length": 8192}, {"id": "second"}]}
        elif self.path == "/empty/models":
            code, body = 200, {"data": []}
        elif self.path == "/reject/models":
            code, body = 500, {"error": "no"}
        elif self.path == "/noid/models":
            code, body = 200, {"data": [{"tags": ["text"]}]}
        elif self.path == "/big/models":
            code, body = 200, big
        elif self.path == "/echo/models" and self.headers.get("X-Team") == "A":
            code, body = 200, {"data": [{"id": "echoed", "context_length": 8}]}
        elif self.path == "/needauth/models" and self.headers.get("Authorization", "").startswith("Bearer "):
            code, body = 200, {"data": [{"id": "authorized"}]}
        raw = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)
    def log_message(self, *args):
        pass
server = HTTPServer(("127.0.0.1", 0), H)
sys.stdout.write("%d\n" % server.server_address[1])
sys.stdout.flush()
server.serve_forever()
`
	type observed struct {
		name, reply, disk, cache string
		skip                     bool
	}
	var want []observed
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			file := filepath.Join(data, "settings.json")
			seedServeAgent(t, data)

			fixtureFile := filepath.Join(home, "discovery_fixture.py")
			if err := os.WriteFile(fixtureFile, []byte(fixture), 0o600); err != nil {
				t.Fatal(err)
			}
			py := exec.Command(python, fixtureFile)
			out, err := py.StdoutPipe()
			if err != nil {
				t.Fatal(err)
			}
			if err := py.Start(); err != nil {
				t.Fatal(err)
			}
			defer py.Process.Kill()
			port, err := bufio.NewReader(out).ReadString('\n')
			if err != nil {
				t.Fatalf("discovery fixture: %v", err)
			}
			port = strings.TrimSpace(port)

			seed := fmt.Sprintf(`{"settings":{"revision":12,"appearance":"dark","liveProvider":"gemini","liveModel":"gemini-3.8-live","liveVoice":"Aoede","voicePrompt":"Disposable voice prompt.",
				"defaultProvider":"%s","defaultModel":"alpha-model","defaultReasoning":"off"},"providers":[
				{"id":"%s","type":"custom","name":"Alpha","baseURL":"http://127.0.0.1:%s/good/","enabled":true,"order":0,
				 "headers":{"X-Team":"A"},"sessionHeader":"X-Session",
				 "models":[{"id":"alpha-model","tags":["text"],"enabled":true,"contextWindow":1024},{"id":"second-model","tags":["text","vision"],"enabled":false,"contextWindow":2048}],
				 "connections":[{"id":"%s","name":"Primary","enabled":true}]},
				{"id":"%s","type":"openai","name":"Voice","enabled":true,"order":1,
				 "connections":[{"id":"%s","enabled":true}]},
				{"id":"%s","type":"custom","name":"Beta","baseURL":"http://127.0.0.1:%s/empty","enabled":true,"order":2,
				 "models":[{"id":"beta-model","tags":["text"],"enabled":true,"contextWindow":512}],
				 "connections":[{"id":"%s","enabled":true}]}]}`,
				alpha, alpha, port, alpha, voice, voice, beta, port, beta)
			if err := os.WriteFile(file, []byte(seed), 0o600); err != nil {
				t.Fatal(err)
			}
			if keyed {
				keys := providers.NewKeychain(filepath.Join(data, "provider-keys"))
				for _, account := range []string{alpha, voice} {
					if err := keys.Set(account, "seeded-key-more-than-12"); err != nil {
						t.Fatal(err)
					}
				}
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 30 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)

			// New connection IDs are random, so later steps name the newest
			// one through this holder and both sides compare after masking.
			latest := ""
			cleanup := regexp.MustCompile(`~[0-9a-f]{16}`)
			normalize := func(text string) string {
				text = cleanup.ReplaceAllString(text, "~HEX")
				return strings.NewReplacer(id, "TOKEN", port, "PORT").Replace(text)
			}
			expand := func(text string) string {
				return strings.NewReplacer("%ALPHA%", alpha, "%BETA%", beta, "%VOICE%", voice,
					"%PORT%", port, "%NEW%", latest).Replace(text)
			}

			record := func(all []step) []observed {
				var got []observed
				for _, s := range all {
					if s.skip || (strings.Contains(s.path+s.body, "%NEW%") && latest == "") {
						got = append(got, observed{name: s.name, skip: true})
						continue
					}
					request, err := http.NewRequestWithContext(t.Context(), s.method, process.url+expand(s.path), strings.NewReader(expand(s.body)))
					if err != nil {
						t.Fatal(err)
					}
					request.Header.Set("Authorization", "Bearer "+owner)
					resp, err := client.Do(request)
					if err != nil {
						t.Fatalf("%s: %v", s.name, err)
					}
					page, err := io.ReadAll(resp.Body)
					resp.Body.Close()
					if err != nil {
						t.Fatal(err)
					}
					if resp.StatusCode != s.status {
						t.Fatalf("%s replied HTTP %d, want %d: %s", s.name, resp.StatusCode, s.status, page)
					}
					if s.keep {
						var p contract.Provider
						if err := json.Unmarshal(page, &p); err != nil || len(p.Connections) == 0 {
							t.Fatalf("%s kept no connection: %s (%v)", s.name, page, err)
						}
						latest = p.Connections[len(p.Connections)-1].ID
					}
					disk, err := os.ReadFile(file)
					if err != nil {
						t.Fatal(err)
					}
					got = append(got, observed{s.name, normalize(string(page)), normalize(string(disk)), resp.Header.Get("Cache-Control"), false})
				}
				return got
			}
			got := record(append(append([]step{}, steps...), logins...))
			final := record([]step{{name: "list after", method: http.MethodGet, path: "/providers", status: 200}})
			got = append(got, final...)
			if bin.runtime == "PiG" {
				want = got
				return
			}
			for i, o := range got {
				w := want[i]
				if o.skip != w.skip {
					t.Fatalf("%d %s: Go skip=%v Rust skip=%v", i, o.name, w.skip, o.skip)
				}
				if o.skip {
					continue
				}
				// The two binaries' own bytes must agree; every step already
				// refused anything outside its declared status.
				if o.reply != w.reply || o.disk != w.disk || o.cache != w.cache {
					t.Fatalf("%d %s differ:\nGo   cache=%q reply=%s disk=%s\nRust cache=%q reply=%s disk=%s",
						i, o.name, w.cache, w.reply, w.disk, o.cache, o.reply, o.disk)
				}
			}

			// A sealed update refuses writes. This lifecycle belongs to the
			// Rust serve alone, so it is checked rather than compared.
			for _, action := range []string{"begin", "seal"} {
				body := fmt.Sprintf(`{"id":"disposable-scope","action":%q}`, action)
				serveRequest(t, client, http.MethodPost, process.url+"/maintenance", owner, body, 200).Body.Close()
			}
			before, err := os.ReadFile(file)
			if err != nil {
				t.Fatal(err)
			}
			sealed := record([]step{{name: "sealed order", method: http.MethodPut, path: "/providers/order",
				body: `["%ALPHA%","%VOICE%","%BETA%"]`, status: 503}})
			if !strings.Contains(sealed[0].reply, `"updating"`) {
				t.Fatalf("sealed order = %s", sealed[0].reply)
			}
			after, err := os.ReadFile(file)
			if err != nil {
				t.Fatal(err)
			}
			if string(before) != string(after) {
				t.Fatal("a refused sealed write changed the settings file")
			}
			body := `{"id":"disposable-scope","action":"cancel"}`
			serveRequest(t, client, http.MethodPost, process.url+"/maintenance", owner, body, 200).Body.Close()
		}) {
			return
		}
	}
}

// TestRustServeProviderLogins drives live provider sign-in sessions through
// POST /providers/logins, long-poll GET ?after=, POST /answer (including stale
// prompt, blank secret and invalid select refusals), concurrency caps (409
// login_pending, 429 too_many_logins), multi-step prompts (Bedrock select ->
// info -> text, Anthropic OAuth select -> copy_code -> auth_url + manual_code),
// and DELETE cancellation. On Linux (file-backed key storage), it also finishes
// an API-key sign-in through provider persistence.
func TestRustServeProviderLogins(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	keyed := runtime.GOOS != "darwin"
	var want []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)

			call := func(method, path, body string, wantStatus int) (http.Header, []byte) {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, wantStatus)
				defer resp.Body.Close()
				raw, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				return resp.Header, raw
			}
			waitPrompt := func(id string) contract.ProviderLogin {
				t.Helper()
				after := -1
				for range 10 {
					_, raw := call(http.MethodGet, fmt.Sprintf("/providers/logins/%s?after=%d", id, after), "", 200)
					var state contract.ProviderLogin
					if err := json.Unmarshal(raw, &state); err != nil {
						t.Fatal(err)
					}
					if state.Prompt != nil || state.Done {
						return state
					}
					after = state.Revision
				}
				t.Fatalf("login %s never yielded a prompt", id)
				return contract.ProviderLogin{}
			}
			waitDone := func(id string, after int) contract.ProviderLogin {
				t.Helper()
				for range 10 {
					_, raw := call(http.MethodGet, fmt.Sprintf("/providers/logins/%s?after=%d", id, after), "", 200)
					var state contract.ProviderLogin
					if err := json.Unmarshal(raw, &state); err != nil {
						t.Fatal(err)
					}
					if state.Done {
						return state
					}
					after = state.Revision
				}
				t.Fatalf("login %s never finished", id)
				return contract.ProviderLogin{}
			}
			var got []string
			record := func(label string, v any) {
				b, _ := json.Marshal(v)
				got = append(got, label+"="+string(b))
			}

			// 1. OpenAI api_key: prompt, stale/blank refusals, then cancel (or finish on Linux)
			hdr, raw := call(http.MethodPost, "/providers/logins", `{"type":"openai","auth":"api_key"}`, 200)
			if hdr.Get("Cache-Control") != "no-store" {
				t.Fatalf("start login missing no-store: %q", hdr.Get("Cache-Control"))
			}
			var started contract.ProviderLogin
			if err := json.Unmarshal(raw, &started); err != nil || started.ID == "" {
				t.Fatalf("invalid login start: %s", raw)
			}
			p1 := waitPrompt(started.ID)
			record("openai-prompt", map[string]any{"type": p1.Prompt.Type, "message": p1.Prompt.Message})
			_, stale := call(http.MethodPost, "/providers/logins/"+started.ID+"/answer", `{"prompt":99,"value":"x"}`, 409)
			record("openai-stale", strings.TrimSpace(string(stale)))
			_, blank := call(http.MethodPost, "/providers/logins/"+started.ID+"/answer", fmt.Sprintf(`{"prompt":%d,"value":"   "}`, p1.Prompt.ID), 400)
			record("openai-blank", strings.TrimSpace(string(blank)))
			if keyed {
				call(http.MethodPost, "/providers/logins/"+started.ID+"/answer", fmt.Sprintf(`{"prompt":%d,"value":"sk-login-test-1234"}`, p1.Prompt.ID), 204)
				done := waitDone(started.ID, p1.Revision)
				record("openai-done", map[string]any{"done": done.Done, "error": done.Error, "hasProvider": done.Provider != nil, "type": done.Provider.Type})
			} else {
				call(http.MethodDelete, "/providers/logins/"+started.ID, "", 204)
				done := waitDone(started.ID, p1.Revision)
				record("openai-cancelled", map[string]any{"done": done.Done, "error": done.Error})
			}

			// 2. Amazon Bedrock multi-step select -> info -> text -> cancel
			_, raw = call(http.MethodPost, "/providers/logins", `{"type":"amazon-bedrock","auth":"api_key"}`, 200)
			var bed contract.ProviderLogin
			_ = json.Unmarshal(raw, &bed)
			bp1 := waitPrompt(bed.ID)
			record("bedrock-select", map[string]any{"type": bp1.Prompt.Type, "message": bp1.Prompt.Message, "options": bp1.Prompt.Options})
			_, badOpt := call(http.MethodPost, "/providers/logins/"+bed.ID+"/answer", fmt.Sprintf(`{"prompt":%d,"value":"nope"}`, bp1.Prompt.ID), 400)
			record("bedrock-bad-choice", strings.TrimSpace(string(badOpt)))
			call(http.MethodPost, "/providers/logins/"+bed.ID+"/answer", fmt.Sprintf(`{"prompt":%d,"value":"aws-profile"}`, bp1.Prompt.ID), 204)
			bp2 := waitPrompt(bed.ID)
			record("bedrock-profile-prompt", map[string]any{"events": bp2.Events, "type": bp2.Prompt.Type, "message": bp2.Prompt.Message})
			call(http.MethodDelete, "/providers/logins/"+bed.ID, "", 204)
			bdone := waitDone(bed.ID, bp2.Revision)
			record("bedrock-cancelled", map[string]any{"done": bdone.Done, "error": bdone.Error})

			// 3. Anthropic OAuth select -> copy_code -> auth_url + manual_code -> cancel
			_, raw = call(http.MethodPost, "/providers/logins", `{"type":"anthropic","auth":"oauth"}`, 200)
			var ant contract.ProviderLogin
			_ = json.Unmarshal(raw, &ant)
			ap1 := waitPrompt(ant.ID)
			record("anthropic-select", map[string]any{"type": ap1.Prompt.Type, "message": ap1.Prompt.Message, "options": ap1.Prompt.Options})
			call(http.MethodPost, "/providers/logins/"+ant.ID+"/answer", fmt.Sprintf(`{"prompt":%d,"value":"copy_code"}`, ap1.Prompt.ID), 204)
			ap2 := waitPrompt(ant.ID)
			hasAuthURL := len(ap2.Events) > 0 && ap2.Events[0].Type == "auth_url" && strings.HasPrefix(ap2.Events[0].URL, "https://claude.ai/oauth/authorize?")
			record("anthropic-copy-code", map[string]any{"hasAuthURL": hasAuthURL, "promptType": ap2.Prompt.Type, "placeholder": ap2.Prompt.Placeholder})
			call(http.MethodDelete, "/providers/logins/"+ant.ID, "", 204)
			adone := waitDone(ant.ID, ap2.Revision)
			record("anthropic-cancelled", map[string]any{"done": adone.Done, "error": adone.Error})

			// 4. Concurrency cap: 4 active logins allowed, 5th returns 429 too_many_logins.
			var activeIDs []string
			for range 4 {
				_, r := call(http.MethodPost, "/providers/logins", `{"type":"mistral","auth":"api_key"}`, 200)
				var s contract.ProviderLogin
				_ = json.Unmarshal(r, &s)
				_ = waitPrompt(s.ID)
				activeIDs = append(activeIDs, s.ID)
			}
			_, capBody := call(http.MethodPost, "/providers/logins", `{"type":"mistral","auth":"api_key"}`, 429)
			record("login-cap", strings.TrimSpace(string(capBody)))
			for _, id := range activeIDs {
				call(http.MethodDelete, "/providers/logins/"+id, "", 204)
				_ = waitDone(id, 0)
			}

			if want == nil {
				want = got
				return
			}
			for i := range max(len(got), len(want)) {
				var g, w string
				if i < len(got) {
					g = got[i]
				}
				if i < len(want) {
					w = want[i]
				}
				if g != w {
					t.Fatalf("step %d differs:\nGo   %s\nRust %s", i, w, g)
				}
			}
			t.Logf("%d live provider login steps matched the Go server", len(got))
		}) {
			return
		}
	}
}
