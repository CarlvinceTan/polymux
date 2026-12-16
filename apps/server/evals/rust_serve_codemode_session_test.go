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
	"strings"
	"testing"
	"time"
)

// codemodeHandle is what a scenario drives: one server, one bot with the fake MCP server enabled.
type codemodeHandle struct {
	t       *testing.T
	db      *sql.DB
	call    func(method, path, body string, want int) []byte
	bot     string
	home    string
	logPath string
	record  func(format string, args ...any)
	client  *http.Client
	url     string
	owner   string
}

// codemodeScenario runs one scripted conversation on the Go server and the Rust one and compares everything recorded.
func codemodeScenario(t *testing.T, server func(python, fixture, logPath string) string, steps func(h *codemodeHandle) []Step, drive func(h *codemodeHandle)) {
	codemodeScenarioWith(t, nil, server, steps, drive)
}

// codemodeScenarioWith is codemodeScenario with extra environment for the server and no MCP server when server is nil.
func codemodeScenarioWith(t *testing.T, env []string, server func(python, fixture, logPath string) string, steps func(h *codemodeHandle) []Step, drive func(h *codemodeHandle)) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	python, err := exec.LookPath("python3")
	if err != nil {
		t.Skip("python3 is needed for the MCP fixture server")
	}
	fixture := absoluteOctetPath(t, filepath.Join("testdata", "mcp_tools.py"))
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			h := &codemodeHandle{t: t, home: absoluteOctetPath(t, t.TempDir())}
			h.record = func(format string, args ...any) {
				seen = append(seen, strings.ReplaceAll(fmt.Sprintf(format, args...), h.home, "HOME"))
			}
			data := filepath.Join(h.home, "data")
			h.logPath = filepath.Join(h.home, "mcp.log")
			emulator := &Emulator{model: evalModel, key: evalKey, steps: append([]Step{Fixed(nil, TextReply("Orchard here."))}, steps(h)...)}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			bin.env = append(bin.env, env...)
			process := startServe(t, bin, h.home, data)
			client := &http.Client{Timeout: 60 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			h.client, h.url, h.owner = client, process.url, owner
			h.db, err = sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer h.db.Close()
			h.call = func(method, path, body string, want int) []byte {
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
			if err := json.Unmarshal(h.call("POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			h.bot = bot.ID
			awaitServeTurn(t, h.db, "created:"+bot.ID, "completed", "done")
			if server != nil {
				h.call("POST", "/mcp/servers", server(python, fixture, h.logPath), 200)
				h.call("PATCH", "/agents/"+bot.ID+"/mcp/docs", `{"enabled":true}`, 200)
			}
			drive(h)
			process.stop(t)
			h.record("log at end: %s", strings.ReplaceAll(codemodeOrdered(codemodeLines(h.logPath)), h.logPath, "LOG"))
			if dir := os.Getenv("POLYMUX_EVAL_DUMP"); dir != "" {
				_ = os.WriteFile(filepath.Join(dir, strings.ReplaceAll(t.Name(), "/", "_")+".txt"), []byte(strings.Join(seen, "\n")), 0o600)
			}
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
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
			t.Logf("%d steps matched the Go server: %s", len(seen), strings.Join(seen, "\n"))
		}) {
			return
		}
	}
}

// status makes a request and returns its HTTP status.
func (h *codemodeHandle) status(method, path, body string) int {
	h.t.Helper()
	req, err := http.NewRequestWithContext(h.t.Context(), method, h.url+path, strings.NewReader(body))
	if err != nil {
		h.t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer "+h.owner)
	resp, err := h.client.Do(req)
	if err != nil {
		return 0
	}
	defer resp.Body.Close()
	_, _ = io.Copy(io.Discard, resp.Body)
	return resp.StatusCode
}

// send posts a user message and waits for its job to end.
func (h *codemodeHandle) send(id, text string) {
	h.t.Helper()
	h.call("POST", "/threads/"+h.bot+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, id, text), 202)
	awaitJob(h.t, h.db, id)
}

// outcome records how a job's run ended: its status, error code, the reply and the effects.
func (h *codemodeHandle) outcome(id string) {
	h.t.Helper()
	var run, code, status, run0 string
	err := h.db.QueryRow(`SELECT r.id,r.status,COALESCE(json_extract(r.data,'$.error.code'),''),COALESCE(m.status,'')
		FROM jobs j JOIN runs r ON r.job_id=j.id LEFT JOIN messages m ON m.id=json_extract(r.data,'$.messageID')
		WHERE j.id=?`, id).Scan(&run0, &run, &code, &status)
	if err != nil {
		h.t.Fatalf("outcome %s: %v", id, err)
	}
	parts := ""
	if err := h.db.QueryRow(`SELECT COALESCE(m.id,'') FROM runs r LEFT JOIN messages m ON m.id=json_extract(r.data,'$.messageID') WHERE r.id=?`, run0).Scan(&parts); err == nil && parts != "" {
		parts = replyParts(h.t, h.db, parts)
	}
	h.record("%s: run=%s code=%q reply=%s parts=%q effects=%s", id, run, code, status, parts, sortedEffects(codemodeText(effects(h.t, h.db, run0))))
}

// history lists what the model is told of the conversation, without the system prompt.
func history(req *ChatRequest) string {
	var lines []string
	for _, m := range req.Messages {
		if m.Role == "system" {
			continue
		}
		line := m.Role + ": " + codemodeText(contentText(m.Content))
		var calls []struct {
			ID       string                           `json:"id"`
			Function struct{ Name, Arguments string } `json:"function"`
		}
		if json.Unmarshal(m.ToolCalls, &calls) == nil {
			for _, call := range calls {
				line += fmt.Sprintf(" call %s %s(%s)", call.ID, call.Function.Name, call.Function.Arguments)
			}
		}
		if m.ToolCallID != "" {
			line += " for=" + m.ToolCallID
		}
		lines = append(lines, line)
	}
	return historyNoise.ReplaceAllString(strings.Join(lines, "\n  "), "${1}${2}${3}${4}N")
}

// historyNoise hides what differs between two servers' conversations: clock times and generated IDs.
var historyNoise = regexp.MustCompile(`(UTC time: )\S+|("ID":")[0-9a-f]{32}|(reply:run:)[0-9a-f]{64}|("agentID":")[0-9a-f]{32}`)

// waitLog waits for the fixture server's log to contain text.
func (h *codemodeHandle) waitLog(text string) {
	h.t.Helper()
	for end := time.Now().Add(10 * time.Second); time.Now().Before(end); time.Sleep(25 * time.Millisecond) {
		if strings.Contains(codemodeLines(h.logPath), text) {
			return
		}
	}
	h.t.Fatalf("the MCP server never logged %q: %s", text, codemodeLines(h.logPath))
}

// TestRustServeCodemodeStop stops a turn while a script waits on an MCP call that never answers, then sends another
// message: the conversation keeps its history, the server is told the call was cancelled and the effect is settled.
func TestRustServeCodemodeStop(t *testing.T) {
	codemodeScenario(t, func(python, fixture, logPath string) string {
		return fmt.Sprintf(`{"name":"docs","command":%q,"args":[%q,"stdio",%q]}`, python, fixture, logPath)
	}, func(h *codemodeHandle) []Step {
		return []Step{
			Fixed(func(req *ChatRequest) error {
				h.record("first declared: %s", strings.Join(declaredTools(h.t, req), ","))
				return nil
			}, ToolReply("hang-1", "codemode", map[string]any{"code": "text('before'); await tools.docs__hang({}); text('after');"})),
			Fixed(func(req *ChatRequest) error {
				h.record("second history:\n  %s", history(req))
				return nil
			}, ToolReply("echo-1", "codemode", map[string]any{"code": "return await tools.docs__echo({text: 'again'});"})),
			Fixed(func(req *ChatRequest) error {
				h.record("echo after stop: %s", codemodeText(toolText(toolContent(req, "echo-1"))))
				return nil
			}, TextReply("Back.")),
		}
	}, func(h *codemodeHandle) {
		h.call("POST", "/threads/"+h.bot+"/messages", `{"id":"one","text":"Hang please."}`, 202)
		h.waitLog("call hang")
		h.call("POST", "/threads/"+h.bot+"/stop", "", 200)
		awaitJob(h.t, h.db, "one")
		h.waitLog("notifications/cancelled")
		h.outcome("one")
		h.send("two", "Are you there?")
		h.outcome("two")
	})
}

// TestRustServeCodemodeDegraded opens a session whose MCP server fails to start the first time: the turn is told its
// connections are unavailable and gets no codemode tool, and the next turn connects again.
func TestRustServeCodemodeDegraded(t *testing.T) {
	codemodeScenario(t, func(python, fixture, logPath string) string {
		script := fmt.Sprintf("if [ -f \"$0\" ]; then exec %s %s stdio %s; else touch \"$0\"; exit 1; fi", python, fixture, logPath)
		return fmt.Sprintf(`{"name":"docs","command":"sh","args":["-c",%q,%q]}`, script, logPath+".marker")
	}, func(h *codemodeHandle) []Step {
		check := func(label string) func(req *ChatRequest) error {
			return func(req *ChatRequest) error {
				h.record("%s declared: %s", label, strings.Join(declaredTools(h.t, req), ","))
				h.record("%s system: %s", label, promptParity(systemPrompt(req)))
				return nil
			}
		}
		return []Step{
			Fixed(check("degraded"), TextReply("No tools.")),
			Fixed(check("recovered"), ToolReply("echo-1", "codemode", map[string]any{"code": "return await tools.docs__echo({text: 'back'});"})),
			Fixed(func(req *ChatRequest) error {
				h.record("echo: %s", codemodeText(toolText(toolContent(req, "echo-1"))))
				return nil
			}, TextReply("Recovered.")),
			Fixed(check("reused"), ToolReply("whoami-1", "codemode", map[string]any{"code": "return (await tools.docs__echo({text: 'kept'})).content[0].text;"})),
			Fixed(func(req *ChatRequest) error {
				h.record("kept: %s", codemodeText(toolText(toolContent(req, "whoami-1"))))
				return nil
			}, TextReply("Kept.")),
		}
	}, func(h *codemodeHandle) {
		h.send("one", "First.")
		h.outcome("one")
		h.send("two", "Second.")
		h.outcome("two")
		h.send("three", "Third.")
		h.outcome("three")
	})
}

// TestRustServeCodemodeBurst sends two chat bubbles, runs a script that calls a tool, then sends a third: a tool call a
// script makes ends the reply burst as any work tool does, so the third bubble is allowed.
func TestRustServeCodemodeBurst(t *testing.T) {
	codemodeScenario(t, func(python, fixture, logPath string) string {
		return fmt.Sprintf(`{"name":"docs","command":%q,"args":[%q,"stdio",%q]}`, python, fixture, logPath)
	}, func(h *codemodeHandle) []Step {
		result := func(label, id string) func(req *ChatRequest) error {
			return func(req *ChatRequest) error {
				h.record("%s: %s", label, runHash.ReplaceAllString(codemodeText(toolText(toolContent(req, id))), "RUN"))
				return nil
			}
		}
		return []Step{
			Fixed(nil, ToolReply("s1", "send_to_user", map[string]any{"text": "One."})),
			Fixed(result("first", "s1"), ToolReply("s2", "send_to_user", map[string]any{"text": "Two."})),
			Fixed(result("second", "s2"), ToolReply("s3", "send_to_user", map[string]any{"text": "Three."})),
			Fixed(result("third", "s3"), ToolReply("c1", "codemode", map[string]any{"code": "return await tools.docs__echo({text: 'burst'});"})),
			Fixed(result("script", "c1"), ToolReply("s4", "send_to_user", map[string]any{"text": "Four."})),
			Fixed(result("fourth", "s4"), TextReply("NO_RESPONSE")),
		}
	}, func(h *codemodeHandle) {
		h.send("one", "Go.")
		h.outcome("one")
	})
}
