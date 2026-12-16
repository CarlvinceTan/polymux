//go:build unix

package evals

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/plugins"
)

// guardMarket serves an index with one scoped gate plugin, "guard", whose service logs every call it is asked about
// and answers by tool name, and returns the market's address.
func guardMarket(t *testing.T) string {
	t.Helper()
	return guardMarketWith(t, gatePluginScript)
}

// gatePluginScript is the guard plugin's service.
const gatePluginScript = `#!/usr/bin/env python3
import http.server, json, os, signal, sys

PORT = int(os.environ["POLYMUX_PLUGIN_PORT"])
TOKEN = os.environ["POLYMUX_PLUGIN_TOKEN"]
LOG = os.path.join(os.path.dirname(os.environ["POLYMUX_PLUGIN_SETTINGS"]), "gate.log")

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def send(self, status, doc):
        data = json.dumps(doc).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def do_GET(self):
        if self.headers.get("Authorization") != "Bearer " + TOKEN:
            self.send_response(401)
            self.end_headers()
            return
        self.send(200, {"ok": True})
    def do_POST(self):
        if self.headers.get("Authorization") != "Bearer " + TOKEN:
            self.send_response(401)
            self.end_headers()
            return
        length = int(self.headers.get("Content-Length") or "0")
        body = json.loads(self.rfile.read(length) or "null")
        with open(LOG, "a") as handle:
            handle.write(self.path + " " + json.dumps(body, sort_keys=True) + "\n")
        tool = body.get("tool", "")
        if tool == "read":
            return self.send(200, {"allow": False, "reason": "Reading is off."})
        if tool == "docs__sum":
            return self.send(200, {"allow": False, "reason": "No sums."})
        if tool in ("docs__fail", "write"):
            return self.send(200, {"allow": False})
        if tool == "docs__rpcerror":
            return self.send(500, {})
        self.send(200, {"allow": True})

server = http.server.HTTPServer(("127.0.0.1", PORT), Handler)
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
server.serve_forever()
`

// guardMarketWith is guardMarket with the plugin service's own script.
func guardMarketWith(t *testing.T, script string) string {
	t.Helper()
	manifest := `{
  "name": "guard",
  "title": "Guard",
  "description": "Test gate plugin",
  "symbol": "lock",
  "version": "1.0.0",
  "kind": "scoped",
  "service": "service.py",
  "provides": ["gate"],
  "engines": {"plugins": 7}
}`
	pkg := tarGzExec(t, map[string]struct {
		body string
		mode int64
	}{
		"plugin.json": {body: manifest, mode: 0o644},
		"service.py":  {body: script, mode: 0o755},
	})
	sum := sha256.Sum256(pkg)
	digest := hex.EncodeToString(sum[:])
	target := runtime.GOOS + "-" + runtime.GOARCH
	var marketURL string
	market := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/index.json":
			doc := plugins.Index{Format: 1, Title: "Gates Index", Plugins: []plugins.Entry{{
				Name: "guard", Title: "Guard", Description: "Test gate plugin", Symbol: "lock", Author: "Eval", Homepage: "https://eval.test", Kind: "scoped",
				Versions: []plugins.Release{{Version: "1.0.0", PublishTimestamp: 1740000000, Engines: plugins.Engines{Plugins: 7},
					Source: plugins.Source{Artifacts: map[string]plugins.Artifact{target: {URL: marketURL + "/guard.tar.gz", SHA256: digest}}}}},
			}}}
			page, _ := json.Marshal(doc)
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write(page)
		case "/guard.tar.gz":
			w.Header().Set("Content-Type", "application/gzip")
			_, _ = w.Write(pkg)
		default:
			http.NotFound(w, r)
		}
	}))
	t.Cleanup(market.Close)
	marketURL = market.URL
	return market.URL
}

// gateLog is what the guard service was asked, in a fixed order because calls a script makes together reach it in
// no fixed order, with the folder and the bot made comparable.
func gateLog(h *codemodeHandle) string {
	lines := strings.Split(strings.TrimSpace(codemodeLines(filepath.Join(h.home, "data", "plugins", "guard", "data", "gate.log"))), "\n")
	sort.Strings(lines)
	return strings.ReplaceAll(strings.Join(lines, "\n"), h.bot, "AGENT")
}

// TestRustServeGate puts a gate plugin on a bot's chat and runs tools the plugin allows and refuses: the plugin is
// asked about every call the model makes and every call a script makes, with the bot's folder and the arguments, and a
// refusal reaches the model as the plugin's reason, without leaving a tool row or an effect.
func TestRustServeGate(t *testing.T) {
	marketURL := guardMarket(t)
	if _, err := exec.LookPath("python3"); err != nil {
		t.Skip("python3 is needed for the plugin service")
	}
	type step struct{ id, tool, args string }
	script := func(code string) string { return code }
	calls := []step{
		{"bash-1", "bash", `{"command":"echo hi"}`},
		{"read-1", "read", `{"path":"notes.txt"}`},
		{"write-1", "write", `{"path":"a.txt","content":"x"}`},
		{"nested-1", "codemode", fmt.Sprintf(`{"code":%q}`, script("const out = []; for (const call of [() => tools.docs__echo({text: 'one'}), () => tools.docs__sum({a: 1, b: 2}), () => tools.docs__fail({}), () => tools.docs__rpcerror({})]) { try { out.push(JSON.stringify(await call())); } catch (e) { out.push('caught ' + e.message); } } return out;"))},
		{"nested-2", "codemode", fmt.Sprintf(`{"code":%q}`, script("const r = await Promise.allSettled([tools.docs__echo({text: 'a'}), tools.docs__sum({a: 1}), tools.docs__echo({text: 'b'})]); return r.map(x => x.status + ':' + (x.reason ? x.reason.message : 'ok'));"))},
		{"status-1", "set_status", `{"status":"Working"}`},
	}
	codemodeScenarioWith(t, []string{"POLYMUX_PLUGIN_INDEX=" + marketURL + "/index.json"}, func(python, fixture, logPath string) string {
		return fmt.Sprintf(`{"name":"docs","command":%q,"args":[%q,"stdio",%q]}`, python, fixture, logPath)
	}, func(h *codemodeHandle) []Step {
		steps := []Step{}
		for i, c := range calls {
			previous := ""
			if i > 0 {
				previous = calls[i-1].id
			}
			i, c, previous := i, c, previous
			var args map[string]any
			if err := json.Unmarshal([]byte(c.args), &args); err != nil {
				t.Fatal(err)
			}
			steps = append(steps, Fixed(func(req *ChatRequest) error {
				if i == 0 {
					h.record("declared: %s", strings.Join(declaredTools(h.t, req), ","))
				} else {
					h.record("%s: %s", previous, codemodeText(toolText(toolContent(req, previous))))
					h.record("gate log: %s", gateLog(h))
				}
				return nil
			}, ToolReply(c.id, c.tool, args)))
		}
		last := calls[len(calls)-1].id
		return append(steps, Fixed(func(req *ChatRequest) error {
			h.record("%s: %s", last, codemodeText(toolText(toolContent(req, last))))
			h.record("gate log: %s", gateLog(h))
			return nil
		}, TextReply("Done.")))
	}, func(h *codemodeHandle) {
		if code := h.status("POST", "/plugins", `{"name":"guard"}`); code != 202 {
			h.t.Fatalf("install: HTTP %d", code)
		}
		for end := time.Now().Add(15 * time.Second); ; time.Sleep(50 * time.Millisecond) {
			if h.status("GET", "/plugins/guard/api/ping", "") == 200 {
				break
			}
			if time.Now().After(end) {
				h.t.Fatal("the plugin service never answered")
			}
		}
		h.call("PATCH", "/plugins/guard", fmt.Sprintf(`{"chats":[%q]}`, h.bot), 200)
		h.send("go", "Use the tools.")
		h.outcome("go")
	})
	_ = os.Getenv
}

// TestRustServeGateBadBytes has the gate plugin answer with bytes that are not UTF-8 inside the reason. Go's JSON
// decoder reads each such byte as U+FFFD, one per byte (a truncated sequence is not folded into one), so the refusal
// reaches the model with those characters, and Rust must read the answer the same way.
func TestRustServeGateBadBytes(t *testing.T) {
	if _, err := exec.LookPath("python3"); err != nil {
		t.Skip("python3 is needed for the plugin service")
	}
	script := strings.Replace(gatePluginScript, `            return self.send(200, {"allow": False, "reason": "Reading is off."})`,
		`            data = b'{"allow": false, "reason": "Off \xff then \xe2\x82 and \xed\xa0\x80 end"}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return`, 1)
	if script == gatePluginScript {
		t.Fatal("the guard script did not change")
	}
	marketURL := guardMarketWith(t, script)
	codemodeScenarioWith(t, []string{"POLYMUX_PLUGIN_INDEX=" + marketURL + "/index.json"}, func(python, fixture, logPath string) string {
		return fmt.Sprintf(`{"name":"docs","command":%q,"args":[%q,"stdio",%q]}`, python, fixture, logPath)
	}, func(h *codemodeHandle) []Step {
		return []Step{
			Fixed(func(req *ChatRequest) error { return nil }, ToolReply("read-1", "read", map[string]any{"path": "notes.txt"})),
			Fixed(func(req *ChatRequest) error {
				text := codemodeText(toolText(toolContent(req, "read-1")))
				if !strings.Contains(text, "\uFFFD") {
					h.t.Errorf("the refusal kept no replacement character: %q", text)
				}
				h.record("read-1: %s", text)
				return nil
			}, TextReply("Done.")),
		}
	}, func(h *codemodeHandle) {
		if code := h.status("POST", "/plugins", `{"name":"guard"}`); code != 202 {
			h.t.Fatalf("install: HTTP %d", code)
		}
		for end := time.Now().Add(15 * time.Second); ; time.Sleep(50 * time.Millisecond) {
			if h.status("GET", "/plugins/guard/api/ping", "") == 200 {
				break
			}
			if time.Now().After(end) {
				h.t.Fatal("the plugin service never answered")
			}
		}
		h.call("PATCH", "/plugins/guard", fmt.Sprintf(`{"chats":[%q]}`, h.bot), 200)
		h.send("go", "Use the tool.")
		h.outcome("go")
	})
}
