//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"regexp"
	"sort"
	"strings"
	"testing"
	"time"
)

var (
	codemodeWall = regexp.MustCompile("Wall time [0-9.]+ seconds")
	codemodeTemp = regexp.MustCompile("(/[^ \\n]*/)?pi-codemode-[0-9a-f]{16}\\.[a-z]+")
)

// codemodeText hides what differs between runs: the wall time, the temp files a script's images and its truncated
// output are saved to.
func codemodeText(text string) string {
	text = codemodeWall.ReplaceAllString(text, "Wall time N seconds")
	return codemodeTemp.ReplaceAllString(text, "TMPFILE")
}

type codemodeCase struct {
	name string
	code string
}

// codemodeCases are the scripts the model runs, one codemode call each.
func codemodeCases() []codemodeCase {
	return codemodeSome([]codemodeCase{
		{"plain", "return 1 + 1;"},
		{"output", "console.log('a', {b: 1}); text('x'); console.error('e'); text({k: [1, 2]}); return 'done';"},
		{"echo", "return await tools.docs__echo({text: 'hi'});"},
		{"echo-raw", "const r = await tools.docs__echo({text: 'hi'}); return JSON.stringify(r);"},
		{"sum", "const r = await tools.docs__sum({a: 2, b: 3}); return JSON.stringify(r);"},
		{"fail", "const r = await tools.docs__fail({why: 'because'}); return JSON.stringify(r);"},
		{"rpcerror", "try { await tools.docs__rpcerror({}); } catch (e) { return 'caught ' + e.name + ': ' + e.message; }"},
		{"noargs", "try { const r = await tools.docs__rpcerror(); return JSON.stringify(r); } catch (e) { return 'caught ' + e.message; }"},
		{"badargs", "try { const r = await tools.docs__sum({b: 'x'}); return JSON.stringify(r); } catch (e) { return 'caught ' + e.message; }"},
		{"unknown", "try { await tools.docs__nope({}); } catch (e) { return 'caught ' + e.message; }"},
		{"parallel", "const r = await Promise.all([1, 2, 3].map(n => tools.docs__echo({text: 'p' + n}))); return r.map(x => x.content[0].text);"},
		{"allsettled", "const r = await Promise.allSettled([tools.docs__echo({text: 'a'}), tools.docs__rpcerror({}), tools.docs__fail({})]); return r.map(x => x.status);"},
		{"throw", "throw new RangeError('boom');"},
		{"syntax", "let = = ;"},
		{"nonerror", "throw {a: 1};"},
		{"exit", "text('before'); exit(); text('after');"},
		{"image", "const r = await tools.docs__pic({}); for (const c of r.content) { if (c.type === 'image') image(c); else text(c.text); }"},
		{"big", "const r = await tools.docs__big({n: 400000}); return r.content[0].text;"},
		{"maxtokens", "// @options: {\"max_output_tokens\": 50}\nreturn 'y'.repeat(1000);"},
		{"timeout", "// @options: {\"timeout_ms\": 400}\nawait tools.docs__slow({ms: 5000});"},
		{"spin", "// @options: {\"timeout_ms\": 400}\nwhile (true) {}"},
		{"badopts", "// @options: {\"timeout_ms\": 0}\nreturn 1;"},
		{"badopts-json", "// @options: {nope}\nreturn 1;"},
		{"badopts-key", "// @options: {\"x\": 1}\nreturn 1;"},
		{"search", "const r = await searchTools('echo'); return r.map(x => x.name);"},
		{"describe", "return await describeTool('docs__sum');"},
		{"alltools", "return ALL_TOOLS.map(t => t.name);"},
		{"store", "store('k', {n: 1}); return load('k');"},
		{"load", "return load('k');"},
		{"unicode", "return 'caf\\u00e9 \\ud83d\\ude00 ' + [...'a\\ud83d\\ude00'].length;"},
		{"recursion", "function f() { return f() + 1; } try { f(); } catch (e) { return e.name + ': ' + e.message; }"},
		{"memory", "try { const a = []; while (true) a.push('x'.repeat(1e6)); } catch (e) { return e.name; }"},
		{"date", "return typeof Date.now() + ' ' + new Date(0).toISOString();"},
		{"fetch", "return typeof fetch + ' ' + typeof setTimeout + ' ' + typeof require;"},
		{"browser", "return typeof tools.docs__browser_open;"},
		{"names", "return Object.keys(tools);"},
		{"structured", "return JSON.stringify(await tools.docs__structured({}));"},
		{"whoami", "return (await tools.docs__whoami({})).content[0].text;"},
	})
}

// codemodeSome narrows the cases to the first POLYMUX_CODEMODE_CASES of them, for exploring one runtime.
func codemodeSome(cases []codemodeCase) []codemodeCase {
	var n int
	if _, err := fmt.Sscanf(os.Getenv("POLYMUX_CODEMODE_CASES"), "%d", &n); err == nil && n > 0 && n < len(cases) {
		return cases[:n]
	}
	return cases
}

// codemodeLines reads what the fake server logged, which is how the two runtimes' requests compare.
func codemodeLines(path string) string {
	data, _ := os.ReadFile(path)
	return string(data)
}

// codemodeOrdered sorts each run of calls, because parallel calls over HTTP reach the server in no fixed order, in
// either runtime.
func codemodeOrdered(log string) string {
	lines := strings.Split(log, "\n")
	var out, run []string
	flush := func() {
		sort.Strings(run)
		out = append(out, run...)
		run = nil
	}
	for _, line := range lines {
		if strings.HasPrefix(line, "call ") || strings.HasPrefix(line, "http tools/call") {
			run = append(run, line)
			continue
		}
		flush()
		out = append(out, line)
	}
	flush()
	return strings.Join(out, "\n")
}

// TestRustServeCodemode runs a script per case through the model's codemode tool against a fake stdio MCP server and
// compares everything the model sees (the declared tools, the codemode description, every result) and what reached the
// server, between the Go server and the Rust one.
func TestRustServeCodemode(t *testing.T) {
	codemodeRun(t, codemodeConfig{cases: codemodeCases(), server: func(t *testing.T, python, fixture, logPath string) string {
		return fmt.Sprintf(`{"name":"docs","command":%q,"args":[%q,"stdio",%q]}`, python, fixture, logPath)
	}})
}

// codemodeConfig is one scenario: the scripts to run and the MCP server definition to run them against.
type codemodeConfig struct {
	unordered bool // parallel calls reach the server in no fixed order
	cases  []codemodeCase
	server func(t *testing.T, python, fixture, logPath string) string
}

func (cfg codemodeConfig) log(path string) string {
	if cfg.unordered {
		return codemodeOrdered(codemodeLines(path))
	}
	return codemodeLines(path)
}

func codemodeRun(t *testing.T, cfg codemodeConfig) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	goOnly := os.Getenv("POLYMUX_CODEMODE_GO_ONLY") != ""
	if goBin == "" || (!goOnly && (rustBin == "" || worker == "")) {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	python, err := exec.LookPath("python3")
	if err != nil {
		t.Skip("python3 is needed for the MCP fixture server")
	}
	fixture := absoluteOctetPath(t, filepath.Join("testdata", "mcp_tools.py"))
	bins := []serveBinary{{file: absoluteOctetPath(t, goBin), runtime: "PiG"}}
	if !goOnly {
		bins = append(bins, serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}})
	}
	var reference []string
	for _, bin := range bins {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			record := func(format string, args ...any) { seen = append(seen, fmt.Sprintf(format, args...)) }
			cases := cfg.cases
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			logPath := filepath.Join(home, "mcp.log")
			steps := []Step{Fixed(nil, TextReply("Orchard here."))}
			for i, c := range cases {
				id := fmt.Sprintf("call-%d", i)
				first := i == 0
				previous := fmt.Sprintf("call-%d", i-1)
				steps = append(steps, Fixed(func(req *ChatRequest) error {
					if first {
						record("declared: %s", strings.Join(declaredTools(t, req), ","))
						record("schema: %s", chatSchemaJSON(t, req, map[string]bool{"codemode": true}))
						record("system: %s", promptParity(systemPrompt(req)))
					} else {
						record("%s: %s", cases[i-1].name, strings.ReplaceAll(codemodeText(toolText(toolContent(req, previous))), home, "HOME"))
						record("%s log: %s", cases[i-1].name, strings.ReplaceAll(cfg.log(logPath), logPath, "LOG"))
					}
					return nil
				}, ToolReply(id, "codemode", map[string]any{"code": c.code})))
			}
			last := fmt.Sprintf("call-%d", len(cases)-1)
			steps = append(steps, Fixed(func(req *ChatRequest) error {
				record("%s: %s", cases[len(cases)-1].name, strings.ReplaceAll(codemodeText(toolText(toolContent(req, last))), home, "HOME"))
				return nil
			}, TextReply("All run.")))
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 60 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			call := func(method, path, body string, want int) []byte {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, want)
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				return page
			}
			var bot struct{ ID string }
			if err := json.Unmarshal(call("POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			server := cfg.server(t, python, fixture, logPath)
			call("POST", "/mcp/servers", server, 200)
			call("PATCH", "/agents/"+bot.ID+"/mcp/docs", `{"enabled":true}`, 200)
			call("POST", "/threads/"+bot.ID+"/messages", `{"id":"go","text":"Run the scripts."}`, 202)
			awaitJob(t, db, "go")
			turn := awaitServeTurn(t, db, "go", "completed", "done")
			record("turn: %s", replyParts(t, db, turn.replyID))
			record("effects: %s", codemodeText(effects(t, db, turn.id)))
			process.stop(t)
			record("log at end: %s", strings.ReplaceAll(cfg.log(logPath), logPath, "LOG"))
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			if os.Getenv("POLYMUX_CODEMODE_DUMP") != "" {
				_ = os.WriteFile(os.Getenv("POLYMUX_CODEMODE_DUMP")+"."+bin.runtime, []byte(strings.Join(seen, "\n")), 0o600)
			}
			if reference == nil {
				reference = seen
				return
			}
			if !reflect.DeepEqual(seen, reference) {
				for i := range max(len(seen), len(reference)) {
					var got, want string
					if i < len(seen) {
						got = seen[i]
					}
					if i < len(reference) {
						want = reference[i]
					}
					if got != want {
						t.Errorf("step %d\nRust = %q\nGo   = %q", i, got, want)
					}
				}
				t.Fatalf("recorded %d steps vs %d", len(seen), len(reference))
			}
			t.Logf("%d codemode steps matched the Go server", len(seen))
		}) {
			return
		}
	}
}

var _ = httptest.NewServer
