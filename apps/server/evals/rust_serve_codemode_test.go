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
		{"v-ref", "try { return JSON.stringify(await tools.docs__refs({item: {label: 'b', id: 1}})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-ref-ok", "try { return JSON.stringify(await tools.docs__refs({item: {label: 'a', id: 1}, pick: null})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-ref-type", "try { return JSON.stringify(await tools.docs__refs({item: {id: 'x'}, pick: 3})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-min", "try { return JSON.stringify(await tools.docs__sum({a: -1})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-max", "try { return JSON.stringify(await tools.docs__sum({a: 1, b: 101})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-enum", "try { return JSON.stringify(await tools.docs__sum({a: 1, mode: 'x'})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-unique", "try { return JSON.stringify(await tools.docs__sum({a: 1, tags: ['a', 'a']})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-coerce", "try { return JSON.stringify(await tools.docs__sum({a: '2', b: '3'})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-extra", "try { return JSON.stringify(await tools.docs__echo({text: 'x', more: 1})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-null", "try { return JSON.stringify(await tools.docs__weird_name_v2({x: null})); } catch (e) { return 'caught ' + e.message; }"},
		{"weird", "return Object.keys(tools).filter(n => n.includes('weird'));"},
		{"search-unicode", "const r = await searchTools('café über'); return r.map(x => x.name);"},
		{"search-words", "const r = await searchTools('adds numbers total'); return r.map(x => x.name);"},
		{"r-date", "try { return JSON.stringify(await tools.docs__rich({when: 'not a date'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-date-ok", "try { return JSON.stringify(await tools.docs__rich({when: '2020-12-12T20:20:40+00:00', day: '2020-02-30'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-mail", "try { return JSON.stringify(await tools.docs__rich({mail: 'nobody'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-ip", "try { return JSON.stringify(await tools.docs__rich({ip: '999.1.1.1'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-uuid", "try { return JSON.stringify(await tools.docs__rich({id: 'xyz'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-uri", "try { return JSON.stringify(await tools.docs__rich({site: 'no scheme'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-uri-ok", "try { return JSON.stringify(await tools.docs__rich({site: 'https://example.com/a?b=c#d'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-step", "try { return JSON.stringify(await tools.docs__rich({step: 0.25})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-step-ok", "try { return JSON.stringify(await tools.docs__rich({step: 1.5})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-step-zero", "try { return JSON.stringify(await tools.docs__rich({step: 0})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-code", "try { return JSON.stringify(await tools.docs__rich({code: 'abcd'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-code-short", "try { return JSON.stringify(await tools.docs__rich({code: 'a'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-pair", "try { return JSON.stringify(await tools.docs__rich({pair: ['a', 1, 2]})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-pair-bad", "try { return JSON.stringify(await tools.docs__rich({pair: [1, 'a']})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-contains", "try { return JSON.stringify(await tools.docs__rich({any: [1, 'a']})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-contains-many", "try { return JSON.stringify(await tools.docs__rich({any: [1, 2, 3, 4, 5]})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-shape", "try { return JSON.stringify(await tools.docs__rich({shape: {kind: 'circle', r: 'big'}})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-shape-tag", "try { return JSON.stringify(await tools.docs__rich({shape: {kind: 'hexagon'}})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-shape-nokind", "try { return JSON.stringify(await tools.docs__rich({shape: {side: 3}})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-either", "try { return JSON.stringify(await tools.docs__rich({either: 5})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-either-ok", "try { return JSON.stringify(await tools.docs__rich({either: 'xy'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-not", "try { return JSON.stringify(await tools.docs__rich({plain: null})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-cond", "try { return JSON.stringify(await tools.docs__rich({cond: {a: 1}})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-cond-else", "try { return JSON.stringify(await tools.docs__rich({cond: {a: 2}})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-map", "try { return JSON.stringify(await tools.docs__rich({map: {n_1: 'x', other: 1, toolongname: 2}})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-map-empty", "try { return JSON.stringify(await tools.docs__rich({map: {}})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-dep", "try { return JSON.stringify(await tools.docs__rich({dep: {a: 1}})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-multi", "try { return JSON.stringify(await tools.docs__rich({mail: 'x', ip: 'y', code: 'z', step: -1})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-drop-null", "try { return JSON.stringify(await tools.docs__sum({a: 1, b: null, mode: null})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-null-required", "try { return JSON.stringify(await tools.docs__sum({a: null})); } catch (e) { return 'caught ' + e.message; }"},
		{"c-trunc", "try { return JSON.stringify(await tools.docs__sum({a: 1, b: 2.7})); } catch (e) { return 'caught ' + e.message; }"},
		{"c-hex", "try { return JSON.stringify(await tools.docs__sum({a: '0x10'})); } catch (e) { return 'caught ' + e.message; }"},
		{"c-empty", "try { return JSON.stringify(await tools.docs__sum({a: ''})); } catch (e) { return 'caught ' + e.message; }"},
		{"c-bool", "try { return JSON.stringify(await tools.docs__sum({a: true, b: 'false'})); } catch (e) { return 'caught ' + e.message; }"},
		{"c-str-num", "try { return JSON.stringify(await tools.docs__echo({text: 12.50})); } catch (e) { return 'caught ' + e.message; }"},
		{"c-str-null", "try { return JSON.stringify(await tools.docs__echo({text: null})); } catch (e) { return 'caught ' + e.message; }"},
		{"c-str-obj", "try { return JSON.stringify(await tools.docs__echo({text: {a: 1}})); } catch (e) { return 'caught ' + e.message; }"},
		{"c-big", "try { return JSON.stringify(await tools.docs__sum({a: '12n', b: '3.5'})); } catch (e) { return 'caught ' + e.message; }"},
		{"c-array", "try { return JSON.stringify(await tools.docs__sum({a: 1, tags: 'solo'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-ahead", "try { return JSON.stringify(await tools.docs__rich({ahead: 'xyz'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-ahead-ok", "try { return JSON.stringify(await tools.docs__rich({ahead: 'abc'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-host", "try { return JSON.stringify(await tools.docs__rich({host: 'bad_host!'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-host-ok", "try { return JSON.stringify(await tools.docs__rich({host: 'a-b.example.com'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-v6", "try { return JSON.stringify(await tools.docs__rich({v6: 'not::ip::v6'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-v6-ok", "try { return JSON.stringify(await tools.docs__rich({v6: '2001:db8::1'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-url", "try { return JSON.stringify(await tools.docs__rich({link: 'nope'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-url-ok", "try { return JSON.stringify(await tools.docs__rich({link: 'https://example.com/x'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-rx", "try { return JSON.stringify(await tools.docs__rich({rx: '('})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-rx-ok", "try { return JSON.stringify(await tools.docs__rich({rx: '^a+$'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-mail-ok", "try { return JSON.stringify(await tools.docs__rich({mail: 'a.b@example.com'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-ip-ok", "try { return JSON.stringify(await tools.docs__rich({ip: '10.0.0.1'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-uuid-ok", "try { return JSON.stringify(await tools.docs__rich({id: '123e4567-e89b-12d3-a456-426614174000'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-enum-conv", "try { return JSON.stringify(await tools.docs__rich({pick: '2', word: 'a'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-enum-bad", "try { return JSON.stringify(await tools.docs__rich({pick: 9, word: 'zz'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-const-conv", "try { return JSON.stringify(await tools.docs__rich({flag: 'true'})); } catch (e) { return 'caught ' + e.message; }"},
		{"r-many", "try { return JSON.stringify(await tools.docs__rich({many: 99})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-typearr", "try { return JSON.stringify(await tools.docs__weird_name_v2({x: {a: 1}})); } catch (e) { return 'caught ' + e.message; }"},
		{"v-bytes", "try { return JSON.stringify(await tools.docs__echo({text: '<a> & é', n: 1e-7, big: 1e21, f: 0.1})); } catch (e) { return 'caught ' + e.message; }"},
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

// sortedEffects orders the receipts, because the calls of one script that run together begin in no fixed order.
func sortedEffects(list string) string {
	parts := strings.Split(list, ", ")
	sort.Strings(parts)
	return strings.Join(parts, ", ")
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
	codemodeRun(t, codemodeConfig{unordered: true, cases: codemodeCases(), server: func(t *testing.T, python, fixture, logPath string) string {
		return fmt.Sprintf(`{"name":"docs","command":%q,"args":[%q,"stdio",%q]}`, python, fixture, logPath)
	}})
}

// codemodeConfig is one scenario: the scripts to run and the MCP server definition to run them against.
type codemodeConfig struct {
	unordered bool // parallel calls reach the server in no fixed order
	cases     []codemodeCase
	server    func(t *testing.T, python, fixture, logPath string) string
}

func (cfg codemodeConfig) log(path string) string {
	if cfg.unordered && os.Getenv("POLYMUX_CODEMODE_ORDERED") == "" {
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
			record("effects: %s", sortedEffects(codemodeText(effects(t, db, turn.id))))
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
