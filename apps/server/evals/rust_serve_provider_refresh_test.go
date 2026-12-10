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
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

// TestRustServeProviderRefresh signs in to Kimi Code through a loopback device
// server whose token expires inside PiG's five-minute margin, then tests the
// provider: both servers must refresh the sign-in once (same request, same
// stored result) and leave it alone on the next test. Only Kimi Code's host can
// move to a loopback; PiG hardcodes the others. Keychain access stays in the
// file backend the eval guard sets.
func TestRustServeProviderRefresh(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	python, err := exec.LookPath("python3")
	if err != nil {
		t.Skip("python3 is needed for the OAuth fixture")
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
			fixture := refreshFixture(t, home, python)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey,
				"KIMI_CODE_OAUTH_HOST="+fixture)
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
			var login contract.ProviderLogin
			if err := json.Unmarshal(call(http.MethodPost, "/providers/logins", `{"type":"kimi-coding","auth":"oauth"}`, 200), &login); err != nil || login.ID == "" {
				t.Fatalf("invalid login start: %v", err)
			}
			var state contract.ProviderLogin
			after := -1
			for range 40 {
				raw := call(http.MethodGet, fmt.Sprintf("/providers/logins/%s?after=%d", login.ID, after), "", 200)
				if err := json.Unmarshal(raw, &state); err != nil {
					t.Fatal(err)
				}
				if state.Done {
					break
				}
				after = state.Revision
			}
			if !state.Done || state.Provider == nil || len(state.Provider.Connections) != 1 {
				t.Fatalf("sign-in did not finish: %+v", state)
			}
			id, connection := state.Provider.ID, state.Provider.Connections[0].ID
			keys := filepath.Join(data, "provider-keys")
			var got []string
			record := func(label, text string) { got = append(got, label+"="+text) }
			// Signing in stored an access token that expires in a minute.
			record("signed-in", storedCredential(t, keys, connection))
			// Testing refreshes it; testing again finds the new token fresh.
			for round := 1; round <= 2; round++ {
				status := serveRequest(t, client, http.MethodPost, process.url+"/providers/"+id+"/test", owner, "", 200)
				status.Body.Close()
				record(fmt.Sprintf("test-%d-status", round), fmt.Sprint(status.StatusCode))
				record(fmt.Sprintf("test-%d-credential", round), storedCredential(t, keys, connection))
			}
			response, err := client.Get(fixture + "/log")
			if err != nil {
				t.Fatal(err)
			}
			raw, _ := io.ReadAll(response.Body)
			response.Body.Close()
			record("requests", string(raw))
			for i := range got {
				got[i] = regexp.MustCompile(`"expires":-?[0-9.eE+]+`).ReplaceAllString(got[i], `"expires":TIMESTAMP`)
			}
			if !strings.Contains(strings.Join(got, "\n"), "kimi-access-1") {
				t.Fatalf("the sign-in was never refreshed: %v", got)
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
			t.Logf("%d refresh steps matched the Go server", len(got))
		}) {
			return
		}
	}
}

// refreshFixture is a loopback Kimi Code OAuth server: a device code that is
// approved at once with a token that lives a minute, and a refresh that issues
// the next numbered token for an hour.
func refreshFixture(t *testing.T, home, python string) string {
	t.Helper()
	const script = `import json, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs

lock = threading.Lock()
log = []
refreshes = 0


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
        global refreshes
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
        form = parse_qs(body)
        with lock:
            log.append({"path": self.path, "grant": (form.get("grant_type") or [""])[0], "refresh": (form.get("refresh_token") or [""])[0],
                        "client": (form.get("client_id") or [""])[0], "type": self.headers.get("Content-Type") or "", "accept": self.headers.get("Accept") or ""})
        if self.path == "/api/oauth/device_authorization":
            self.reply(200, {"device_code": "dev-1", "user_code": "KIMI-1", "verification_uri": "https://kimi.example/device",
                             "verification_uri_complete": "https://kimi.example/device?code=KIMI-1", "interval": 0.1, "expires_in": 600})
            return
        if self.path == "/api/oauth/token":
            if (form.get("grant_type") or [""])[0] == "refresh_token":
                with lock:
                    refreshes += 1
                    n = refreshes
                self.reply(200, {"access_token": "kimi-access-%d" % n, "refresh_token": "kimi-refresh-%d" % n, "expires_in": 3600})
            else:
                self.reply(200, {"access_token": "kimi-access-0", "refresh_token": "kimi-refresh-0", "expires_in": 60})
            return
        self.reply(404, {"error": "not_found"})

    def log_message(self, *args):
        pass


server = ThreadingHTTPServer(("127.0.0.1", 0), H)
sys.stdout.write("http://127.0.0.1:%d\n" % server.server_address[1])
sys.stdout.flush()
server.serve_forever()
`
	file := filepath.Join(home, "refresh_fixture.py")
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
		t.Fatalf("refresh fixture: %v", err)
	}
	return strings.TrimSpace(url)
}
