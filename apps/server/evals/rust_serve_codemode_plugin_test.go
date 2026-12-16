//go:build unix

package evals

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/plugins"
)

// TestRustServeCodemodePlugin installs a plugin whose service offers tools, then runs scripts that call them: the tools
// join the codemode description, a call reaches the service with its chat, bot and arguments, and what the service
// answers (text, structured output, a picture, an error) is what the script reads.
func TestRustServeCodemodePlugin(t *testing.T) {
	marketURL := toolboxMarket(t)
	run := func(name, code string) codemodeCase { return codemodeCase{name, code} }
	cases := []codemodeCase{
		run("shout", "return await tools.toolbox__shout({text: 'hi'});"),
		run("shout-raw", "return JSON.stringify(await tools.toolbox__shout({text: 'again'}));"),
		run("pic", "const r = await tools.toolbox__pic({}); return r.content.map(c => c.type);"),
		run("boom", "try { await tools.toolbox__boom({}); } catch (e) { return 'caught ' + e.message; }"),
		run("down", "try { await tools.toolbox__down({}); } catch (e) { return 'caught ' + e.message; }"),
		run("badargs", "try { await tools.toolbox__shout({}); } catch (e) { return 'caught ' + e.message; }"),
		run("names", "return ALL_TOOLS.map(t => t.name);"),
		run("search", "return (await searchTools('shout')).map(x => x.name);"),
	}
	codemodeScenarioWith(t, []string{"POLYMUX_PLUGIN_INDEX=" + marketURL + "/index.json"}, nil, func(h *codemodeHandle) []Step {
		steps := []Step{}
		for i, c := range cases {
			id := fmt.Sprintf("call-%d", i)
			previous := fmt.Sprintf("call-%d", i-1)
			first := i == 0
			i, c := i, c
			steps = append(steps, Fixed(func(req *ChatRequest) error {
				if first {
					h.record("declared: %s", strings.Join(declaredTools(h.t, req), ","))
					h.record("schema: %s", chatSchemaJSON(h.t, req, map[string]bool{"codemode": true}))
				} else {
					h.record("%s: %s", cases[i-1].name, strings.ReplaceAll(codemodeText(toolText(toolContent(req, previous))), h.home, "HOME"))
				}
				return nil
			}, ToolReply(id, "codemode", map[string]any{"code": c.code})))
		}
		last := fmt.Sprintf("call-%d", len(cases)-1)
		steps = append(steps, Fixed(func(req *ChatRequest) error {
			h.record("%s: %s", cases[len(cases)-1].name, strings.ReplaceAll(codemodeText(toolText(toolContent(req, last))), h.home, "HOME"))
			return nil
		}, TextReply("Done.")))
		return steps
	}, func(h *codemodeHandle) {
		h.installToolbox()
		h.send("go", "Use the tools.")
		h.outcome("go")
		h.record("service log: %s", strings.ReplaceAll(codemodeLines(filepath.Join(h.home, "data", "plugins", "toolbox", "data", "calls.log")), h.bot, "AGENT"))
	})
}

// toolboxMarket serves an index with one plugin, "toolbox", whose service offers tools, and returns its address.
func toolboxMarket(t *testing.T) string {
	t.Helper()
	script := `#!/usr/bin/env python3
import http.server, json, os, signal, sys

PORT = int(os.environ["POLYMUX_PLUGIN_PORT"])
TOKEN = os.environ["POLYMUX_PLUGIN_TOKEN"]
LOG = os.path.join(os.path.dirname(os.environ["POLYMUX_PLUGIN_SETTINGS"]), "calls.log")
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg=="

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
            handle.write(self.path + " " + json.dumps(body, sort_keys=True) + "\\n")
        name = self.path.rsplit("/", 1)[-1]
        args = body.get("args") or {}
        if name == "shout":
            text = str(args.get("text", "")).upper()
            return self.send(200, {"text": text, "structured": {"length": len(text)}})
        if name == "pic":
            return self.send(200, {"text": "a picture", "images": [{"data": PNG, "mimeType": "image/png"}, {"data": "", "mimeType": "image/png"}, {"data": PNG, "mimeType": "text/plain"}]})
        if name == "boom":
            return self.send(200, {"text": "it broke", "isError": True})
        if name == "down":
            return self.send(500, {"text": "no"})
        self.send(404, {})

server = http.server.HTTPServer(("127.0.0.1", PORT), Handler)
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
server.serve_forever()
`
	manifest := `{
  "name": "toolbox",
  "title": "Toolbox",
  "description": "Test tools plugin",
  "symbol": "bolt",
  "version": "1.0.0",
  "kind": "global",
  "service": "service.py",
  "provides": ["tools"],
  "engines": {"plugins": 7},
  "tools": [
    {"name": "shout", "description": "Upper-cases the text.", "parameters": {"type": "object", "properties": {"text": {"type": "string", "description": "What to shout."}}, "required": ["text"]}},
    {"name": "pic", "description": "Returns pictures.", "parameters": {"type": "object", "properties": {}}},
    {"name": "boom", "description": "Always fails.", "parameters": {"type": "object", "properties": {}}},
    {"name": "down", "description": "The service answers 500.", "parameters": {"type": "object", "properties": {}}}
  ]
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
			doc := plugins.Index{Format: 1, Title: "Tools Index", Plugins: []plugins.Entry{{
				Name: "toolbox", Title: "Toolbox", Description: "Test tools plugin", Symbol: "bolt", Author: "Eval", Homepage: "https://eval.test", Kind: "global",
				Versions: []plugins.Release{{Version: "1.0.0", PublishTimestamp: 1740000000, Engines: plugins.Engines{Plugins: 7},
					Source: plugins.Source{Artifacts: map[string]plugins.Artifact{target: {URL: marketURL + "/toolbox.tar.gz", SHA256: digest}}}}},
			}}}
			page, _ := json.Marshal(doc)
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write(page)
		case "/toolbox.tar.gz":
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

// installToolbox installs the plugin and waits for its service to answer.
func (h *codemodeHandle) installToolbox() {
	h.t.Helper()
	if code := h.status("POST", "/plugins", `{"name":"toolbox"}`); code != 202 {
		h.t.Fatalf("install: HTTP %d", code)
	}
	for end := time.Now().Add(15 * time.Second); ; time.Sleep(50 * time.Millisecond) {
		if h.status("GET", "/plugins/toolbox/api/ping", "") == 200 {
			return
		}
		if time.Now().After(end) {
			h.t.Fatal("the plugin service never answered")
		}
	}
}

// TestRustServeCodemodePluginDegraded opens a session whose MCP server fails the first time: the plugin's tools stay
// callable, the prompt says the connections are down, and the next turn offers the server's tools beside them.
func TestRustServeCodemodePluginDegraded(t *testing.T) {
	marketURL := toolboxMarket(t)
	codemodeScenarioWith(t, []string{"POLYMUX_PLUGIN_INDEX=" + marketURL + "/index.json"}, func(python, fixture, logPath string) string {
		script := fmt.Sprintf("if [ -f \"$0\" ]; then exec %s %s stdio %s; else touch \"$0\"; exit 1; fi", python, fixture, logPath)
		return fmt.Sprintf(`{"name":"docs","command":"sh","args":["-c",%q,%q]}`, script, logPath+".marker")
	}, func(h *codemodeHandle) []Step {
		check := func(label string) func(req *ChatRequest) error {
			return func(req *ChatRequest) error {
				h.record("%s declared: %s", label, strings.Join(declaredTools(h.t, req), ","))
				h.record("%s system: %s", label, promptParity(systemPrompt(req)))
				h.record("%s schema: %s", label, chatSchemaJSON(h.t, req, map[string]bool{"codemode": true}))
				return nil
			}
		}
		return []Step{
			Fixed(check("degraded"), ToolReply("names-1", "codemode", map[string]any{"code": "return ALL_TOOLS.map(t => t.name);"})),
			Fixed(func(req *ChatRequest) error {
				h.record("names: %s", codemodeText(toolText(toolContent(req, "names-1"))))
				return nil
			}, ToolReply("shout-1", "codemode", map[string]any{"code": "return JSON.stringify(await tools.toolbox__shout({text: 'degraded'}));"})),
			Fixed(func(req *ChatRequest) error {
				h.record("shout: %s", codemodeText(toolText(toolContent(req, "shout-1"))))
				return nil
			}, TextReply("Done.")),
			Fixed(check("recovered"), ToolReply("names-2", "codemode", map[string]any{"code": "return ALL_TOOLS.map(t => t.name);"})),
			Fixed(func(req *ChatRequest) error {
				h.record("names: %s", codemodeText(toolText(toolContent(req, "names-2"))))
				return nil
			}, TextReply("Done.")),
		}
	}, func(h *codemodeHandle) {
		h.installToolbox()
		h.send("one", "First.")
		h.outcome("one")
		h.send("two", "Second.")
		h.outcome("two")
	})
}
