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
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
)

// TestRustServeProviderDeviceLogin drives the device-code sign-ins through a
// loopback OAuth device server: Kimi Code's whole flow (a device code, one
// `authorization_pending`, one `slow_down`, then the token and the stored
// credential), a cancelled sign-in, radius's sign-in (which PiG cannot start),
// and the method prompt OpenAI Codex presents first. Only Kimi Code's endpoints
// can move to the fixture: PiG hardcodes the other providers' hosts, so pointing
// them at a loopback would make both binaries reach the real service.
func TestRustServeProviderDeviceLogin(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	python, err := exec.LookPath("python3")
	if err != nil {
		t.Skip("python3 is needed for the device-code fixture")
	}
	var want []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			device := deviceFixture(t, home, python)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey,
				"KIMI_CODE_OAUTH_HOST="+device)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 40 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)

			call := func(method, path, body string, wantStatus int) []byte {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, wantStatus)
				defer resp.Body.Close()
				raw, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				return raw
			}
			start := func(body string) contract.ProviderLogin {
				t.Helper()
				var login contract.ProviderLogin
				if err := json.Unmarshal(call(http.MethodPost, "/providers/logins", body, 200), &login); err != nil || login.ID == "" {
					t.Fatalf("invalid login start: %v", err)
				}
				return login
			}
			// watch long-polls a login until ready reports what it waits for.
			watch := func(id string, ready func(contract.ProviderLogin) bool) contract.ProviderLogin {
				t.Helper()
				after := -1
				for range 20 {
					var state contract.ProviderLogin
					raw := call(http.MethodGet, fmt.Sprintf("/providers/logins/%s?after=%d", id, after), "", 200)
					if err := json.Unmarshal(raw, &state); err != nil {
						t.Fatal(err)
					}
					if ready(state) {
						return state
					}
					after = state.Revision
				}
				t.Fatalf("login %s never reached the expected state", id)
				return contract.ProviderLogin{}
			}
			// fixtureLog is what the loopback device server received, for a failure
			// that leaves no other trace.
			fixtureLog := func() []map[string]string {
				t.Helper()
				response, err := client.Get(device + "/log")
				if err != nil {
					t.Fatal(err)
				}
				defer response.Body.Close()
				var seen []map[string]string
				if err := json.NewDecoder(response.Body).Decode(&seen); err != nil {
					t.Fatal(err)
				}
				return seen
			}

			var got []string
			record := func(label string, v any) {
				b, _ := json.Marshal(v)
				got = append(got, label+"="+string(b))
			}
			done := func(state contract.ProviderLogin) bool { return state.Done }

			// 1. Kimi Code: device code, pending, slow_down, token, stored credential.
			login := start(`{"type":"kimi-coding","auth":"oauth"}`)
			issued := watch(login.ID, func(state contract.ProviderLogin) bool {
				return state.Done || len(state.Events) > 0
			})
			if len(issued.Events) == 0 {
				t.Fatalf("the Kimi Code sign-in yielded no device code: %+v, requests %v", issued, fixtureLog())
			}
			record("kimi-events", map[string]any{"events": issued.Events, "done": issued.Done, "error": issued.Error})
			finished := watch(login.ID, done)
			record("kimi-done", map[string]any{"done": finished.Done, "error": finished.Error})
			if finished.Provider != nil {
				record("kimi-provider", map[string]any{
					"type": finished.Provider.Type, "name": finished.Provider.Name,
					"baseURL": finished.Provider.BaseURL, "connections": len(finished.Provider.Connections),
				})
			}

			// 2. A cancelled device flow ends the sign-in.
			cancelled := start(`{"type":"kimi-coding","auth":"oauth"}`)
			watch(cancelled.ID, func(state contract.ProviderLogin) bool {
				return state.Done || len(state.Events) > 0
			})
			call(http.MethodDelete, "/providers/logins/"+cancelled.ID, "", 204)
			ended := watch(cancelled.ID, done)
			record("kimi-cancelled", map[string]any{"done": ended.Done, "error": ended.Error})

			// 3. Radius advertises OAuth but PiG's provider carries no login, so its
			// sign-in ends at once; OpenAI Codex asks for its method first.
			signin := start(`{"type":"radius","auth":"oauth"}`)
			refused := watch(signin.ID, done)
			record("radius-refused", map[string]any{"done": refused.Done, "error": refused.Error, "prompt": refused.Prompt})
			method := start(`{"type":"openai-codex","auth":"oauth"}`)
			prompted := watch(method.ID, func(state contract.ProviderLogin) bool {
				return state.Done || state.Prompt != nil
			})
			if prompted.Prompt == nil {
				t.Fatalf("the OpenAI Codex sign-in yielded no prompt: %+v", prompted)
			}
			record("codex-prompt", prompted.Prompt)
			call(http.MethodDelete, "/providers/logins/"+method.ID, "", 204)
			watch(method.ID, done)

			// 4. The requests the fixture received, in order.
			record("requests", fixtureLog())

			// 5. The stored credential, without its expiry.
			if finished.Provider != nil && len(finished.Provider.Connections) == 1 {
				record("kimi-credential", storedCredential(t, filepath.Join(data, "provider-keys"), finished.Provider.Connections[0].ID))
			}

			normalize := func(text string) string {
				text = regexp.MustCompile(`"expires":-?[0-9.eE+]+`).ReplaceAllString(text, `"expires":TIMESTAMP`)
				text = regexp.MustCompile(`[0-9a-f]{32}`).ReplaceAllString(text, "HEX")
				return text
			}
			for i := range got {
				got[i] = normalize(got[i])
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
			t.Logf("%d device-login steps matched the Go server", len(got))
		}) {
			return
		}
	}
}

// deviceFixture starts the loopback OAuth device server and reports its URL. It
// issues one device code whose first poll is pending, whose second slows down
// and whose third returns a token, and every later code stays pending so a
// cancelled sign-in has something to wait on.
func deviceFixture(t *testing.T, home, python string) string {
	t.Helper()
	const script = `import json, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs

lock = threading.Lock()
log = []
issued = 0
polls = {}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def reply(self, code, body):
        raw = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        if self.path == "/log":
            with lock:
                entries = list(log)
            self.reply(200, entries)
            return
        self.reply(404, {"error": "not_found"})

    def do_POST(self):
        global issued
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
        with lock:
            log.append({"path": self.path, "body": body, "type": self.headers.get("Content-Type") or "", "accept": self.headers.get("Accept") or ""})
        if self.path == "/api/oauth/device_authorization":
            with lock:
                issued += 1
                n = issued
            self.reply(200, {"device_code": "dev-%d" % n, "user_code": "KIMI-%d" % n,
                             "verification_uri": "https://kimi.example/device",
                             "verification_uri_complete": "https://kimi.example/device?code=KIMI-%d" % n,
                             "interval": 0.1, "expires_in": 600})
            return
        if self.path == "/api/oauth/token":
            code = (parse_qs(body).get("device_code") or [""])[0]
            with lock:
                polls[code] = polls.get(code, 0) + 1
                count = polls[code]
            if code == "dev-1" and count == 1:
                self.reply(400, {"error": "authorization_pending"})
            elif code == "dev-1" and count == 2:
                self.reply(400, {"error": "slow_down", "interval": 0.1})
            elif code == "dev-1":
                self.reply(200, {"access_token": "kimi-access", "refresh_token": "kimi-refresh", "expires_in": 3600})
            else:
                self.reply(400, {"error": "authorization_pending"})
            return
        self.reply(404, {"error": "not_found"})

    def log_message(self, *args):
        pass


server = ThreadingHTTPServer(("127.0.0.1", 0), H)
sys.stdout.write("http://127.0.0.1:%d\n" % server.server_address[1])
sys.stdout.flush()
server.serve_forever()
`
	file := filepath.Join(home, "device_fixture.py")
	if err := os.WriteFile(file, []byte(script), 0o600); err != nil {
		t.Fatal(err)
	}
	fixture := exec.Command(python, file)
	out, err := fixture.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := fixture.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = fixture.Process.Kill() })
	url, err := bufio.NewReader(out).ReadString('\n')
	if err != nil {
		t.Fatalf("device-code fixture: %v", err)
	}
	return strings.TrimSpace(url)
}

// storedCredential reads a credential's stored JSON from the file-backed
// keychain, whose value is a manifest and its chunks.
func storedCredential(t *testing.T, dir, id string) string {
	t.Helper()
	keys := providers.NewKeychain(dir)
	manifest, err := keys.Get(id + "#auth")
	if err != nil {
		t.Fatalf("credential manifest: %v", err)
	}
	generation, size, ok := strings.Cut(manifest, ":")
	count, err := strconv.Atoi(size)
	if !ok || err != nil {
		t.Fatalf("credential manifest %q is not generation:count", manifest)
	}
	var text strings.Builder
	for index := range count {
		chunk, err := keys.Get(fmt.Sprintf("%s#auth.%s.%d", id, generation, index))
		if err != nil {
			t.Fatalf("credential chunk %d: %v", index, err)
		}
		text.WriteString(chunk)
	}
	var decoded map[string]any
	if err := json.Unmarshal([]byte(text.String()), &decoded); err != nil {
		t.Fatalf("stored credential %s: %v", text.String(), err)
	}
	if _, ok := decoded["expires"]; ok {
		decoded["expires"] = "TIMESTAMP"
	}
	canonical, err := json.Marshal(decoded)
	if err != nil {
		t.Fatal(err)
	}
	return string(canonical)
}
