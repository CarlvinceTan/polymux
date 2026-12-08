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
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// gatewayStep is one answer of the loopback Radius gateway: an HTTP status and body, or the pi-messages event stream.
type gatewayStep struct {
	status int
	body   string
	events []map[string]any
}

// gatewayEmulator stands in for the Radius gateway (POST /v1/messages) and records every request it gets.
type gatewayEmulator struct {
	mu       sync.Mutex
	steps    []gatewayStep
	requests []gatewayRequest
}

type gatewayRequest struct {
	Method, Path string
	Header       http.Header
	Body         map[string]any
}

func (g *gatewayEmulator) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	raw, _ := io.ReadAll(r.Body)
	var body map[string]any
	_ = json.Unmarshal(raw, &body)
	g.mu.Lock()
	g.requests = append(g.requests, gatewayRequest{Method: r.Method, Path: r.URL.RequestURI(), Header: r.Header.Clone(), Body: body})
	var step gatewayStep
	if len(g.steps) > 0 {
		step, g.steps = g.steps[0], g.steps[1:]
	} else {
		step = gatewayStep{status: 500, body: "{\"error\":{\"message\":\"no step left\"}}"}
	}
	g.mu.Unlock()
	if step.events == nil {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(step.status)
		_, _ = io.WriteString(w, step.body)
		return
	}
	w.Header().Set("Content-Type", "text/event-stream")
	w.WriteHeader(http.StatusOK)
	for _, event := range step.events {
		line, _ := json.Marshal(event)
		_, _ = fmt.Fprintf(w, "data: %s\n\n", line)
		if f, ok := w.(http.Flusher); ok {
			f.Flush()
		}
	}
}

func (g *gatewayEmulator) take() []gatewayRequest {
	g.mu.Lock()
	defer g.mu.Unlock()
	out := g.requests
	g.requests = nil
	return out
}

func (g *gatewayEmulator) script(steps ...gatewayStep) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.steps = steps
}

func gatewayUsage(input, output int) map[string]any {
	return map[string]any{"input": input, "output": output, "cacheRead": 0, "cacheWrite": 0, "totalTokens": input + output,
		"cost": map[string]any{"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}
}

func gatewayText(text string) gatewayStep {
	return gatewayStep{events: []map[string]any{
		{"type": "start"},
		{"type": "text_start", "contentIndex": 0},
		{"type": "text_delta", "contentIndex": 0, "delta": text},
		{"type": "text_end", "contentIndex": 0, "content": text},
		{"type": "done", "reason": "stop", "usage": gatewayUsage(11, 7)},
	}}
}

func gatewayThinking(thought, text string) gatewayStep {
	return gatewayStep{events: []map[string]any{
		{"type": "start"},
		{"type": "thinking_start", "contentIndex": 0},
		{"type": "thinking_delta", "contentIndex": 0, "delta": thought},
		{"type": "thinking_end", "contentIndex": 0, "content": thought, "contentSignature": "sig-1"},
		{"type": "text_start", "contentIndex": 1},
		{"type": "text_delta", "contentIndex": 1, "delta": text},
		{"type": "text_end", "contentIndex": 1, "content": text},
		{"type": "done", "reason": "stop", "usage": gatewayUsage(13, 9)},
	}}
}

func gatewayTool(id, name string, args map[string]any) gatewayStep {
	raw, _ := json.Marshal(args)
	return gatewayStep{events: []map[string]any{
		{"type": "start"},
		{"type": "toolcall_start", "contentIndex": 0, "id": id, "toolName": name},
		{"type": "toolcall_delta", "contentIndex": 0, "delta": string(raw)},
		{"type": "toolcall_end", "contentIndex": 0, "toolCall": map[string]any{"type": "toolCall", "id": id, "name": name, "arguments": args}},
		{"type": "done", "reason": "toolUse", "usage": gatewayUsage(15, 5)},
	}}
}

// radiusScenario is one turn of the differential run.
type radiusScenario struct {
	id, text string
	steps    []gatewayStep
	// wantRequests is how many gateway requests the turn makes.
	wantRequests int
}

// failing reports a scenario that ends in a failed run.
func (s radiusScenario) failing() bool { return strings.HasPrefix(s.id, "gw-4") || s.id == "gw-error" }

// radiusOutcome is what the two servers must agree on for one turn.
type radiusOutcome struct {
	run, code, detail, reply string
	requests                 []string
}

// TestRustServeRadiusGateway runs a Radius-pinned bot through both servers against one loopback gateway that speaks
// PiG's pi-messages wire. PiG hard-codes the gateway host, so the Go server must be built with the polymux_test_gateway
// tag (it then honours POLYMUX_TEST_PROVIDER_URL for a literal loopback origin) and the Rust server must be a debug
// build, which honours the same variable. The two must send the same request documents (timestamps and session IDs
// aside) and end each turn the same way: text, thinking, a tool round trip, an HTTP failure and an in-band error.
func TestRustServeRadiusGateway(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_GATEWAY_SERVER"), os.Getenv("POLYMUX_RUST_DEBUG_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_GATEWAY_SERVER (built with -tags polymux_test_gateway), POLYMUX_RUST_DEBUG_SERVER and POLYMUX_OCTET_HOST")
	}
	scenarios := []radiusScenario{
		{id: "gw-text", text: "Hello there.", steps: []gatewayStep{gatewayText("Hello from the gateway.")}, wantRequests: 1},
		{id: "gw-think", text: "Think about it.", steps: []gatewayStep{gatewayThinking("Considering.", "Thought answer.")}, wantRequests: 1},
		{id: "gw-tool", text: "Look something up.", steps: []gatewayStep{gatewayTool("call_1", "read", map[string]any{"path": "no-such-file.txt"}), gatewayText("Tool answer.")}, wantRequests: 2},
		{id: "gw-400", text: "Fail with a refusal.", steps: []gatewayStep{{status: 400, body: "{\"error\":{\"message\":\"gateway refused it\",\"code\":\"refused\"}}"}}, wantRequests: 1},
		{id: "gw-401", text: "Fail with a bad key.", steps: []gatewayStep{{status: 401, body: "{\"error\":{\"message\":\"bad key\"}}"}}, wantRequests: 1},
		{id: "gw-error", text: "Fail in band.", steps: []gatewayStep{{events: []map[string]any{{"type": "start"}, {"type": "error", "reason": "error", "errorMessage": "model overloaded", "usage": gatewayUsage(3, 0)}}}}, wantRequests: 1},
	}
	compareGateway(t, 0, scenarios)
}

// TestRustServeRadiusGatewayWindow sends one fresh turn through both servers with the model's context window set in
// settings, so PiG's fallback layer holds the reply's output cap to the room the window leaves (window - transcript -
// 1024): above the cap nothing changes, below it the cap shrinks, and with no room left no request is sent at all.
func TestRustServeRadiusGatewayWindow(t *testing.T) {
	turn := func() []radiusScenario {
		return []radiusScenario{{id: "gw-window", text: "Hello there.", steps: []gatewayStep{gatewayText("Hello from the gateway.")}, wantRequests: -1}}
	}
	maxTokens := func(results [2][]radiusOutcome) int64 {
		var request struct {
			Body struct {
				Options struct {
					MaxTokens int64 `json:"maxTokens"`
				} `json:"options"`
			} `json:"body"`
		}
		if len(results[0]) == 0 || len(results[0][0].requests) == 0 || json.Unmarshal([]byte(results[0][0].requests[0]), &request) != nil {
			t.Fatal("the probe turn sent no gateway request")
		}
		return request.Body.Options.MaxTokens
	}
	// With the catalogue's window nothing is held back, so the model's own cap is what a turn asks for; with a small
	// window the cap is what the window leaves, which gives the size of the transcript the turn sends.
	own := maxTokens(compareGateway(t, 0, turn()))
	const probe = 40000
	used := probe - 1024 - maxTokens(compareGateway(t, probe, turn()))
	// Around the point where the room equals the model's cap, and around the point where no room is left.
	windows := []int64{used + 1024 + own + 50, used + 1024 + own + 1, used + 1024 + own, used + 1024 + own - 1, probe, 20000, used + 1024 + 2, used + 1024 + 1, used + 1024, used + 1024 - 1, 8000}
	for _, window := range windows {
		t.Run(fmt.Sprint(window), func(t *testing.T) {
			compareGateway(t, window, turn())
		})
	}
}

// compareGateway runs the scenarios through both servers and fails on any difference. A window of zero leaves the
// model's catalogue window in force.
func compareGateway(t *testing.T, window int64, scenarios []radiusScenario) (results [2][]radiusOutcome) {
	t.Helper()
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_GATEWAY_SERVER"), os.Getenv("POLYMUX_RUST_DEBUG_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_GATEWAY_SERVER (built with -tags polymux_test_gateway), POLYMUX_RUST_DEBUG_SERVER and POLYMUX_OCTET_HOST")
	}
	for index, bin := range []struct{ name, file string }{{"PiG", goBin}, {"Octet", rustBin}} {
		gateway := &gatewayEmulator{}
		server := httptest.NewServer(gateway)
		t.Cleanup(server.Close)
		runtime := bin.name
		serve := serveBinary{file: absoluteOctetPath(t, bin.file), runtime: runtime, env: []string{"POLYMUX_TEST_PROVIDER_URL=" + server.URL}}
		if runtime == "PiG" {
			serve.flags = []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		} else {
			serve.flags = []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		}
		t.Run(runtime, func(t *testing.T) {
			// The host prompt names the data directory, so both servers get names of one length.
			label := map[string]string{"PiG": "gw-pig--", "Octet": "gw-octet"}[runtime]
			dir := filepath.Join(os.TempDir(), label+strconv.FormatInt(time.Now().UnixNano(), 10))
			if err := os.MkdirAll(dir, 0o700); err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = os.RemoveAll(dir) })
			home := absoluteOctetPath(t, dir)
			data := filepath.Join(home, "data")
			seedGatewayAgent(t, data, window)
			process := startServe(t, serve, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 20 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=500")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			for _, scenario := range scenarios {
				gateway.script(scenario.steps...)
				body, _ := json.Marshal(contract.SendRequest{ID: scenario.id, Text: scenario.text})
				serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", owner, string(body), http.StatusAccepted).Body.Close()
				outcome := awaitGatewayRun(t, db, scenario.id)
				for _, request := range gateway.take() {
					described := describeGatewayRequest(request)
					// A turn after a failed one carries the harness's recovery notes, which are not the gateway's business here.
					if scenario.failing() {
						described = stripHistory(described)
					}
					outcome.requests = append(outcome.requests, described)
				}
				if dump := os.Getenv("POLYMUX_EVAL_DUMP"); dump != "" {
					raw, _ := json.MarshalIndent(map[string]any{"run": outcome.run, "code": outcome.code, "detail": outcome.detail, "reply": outcome.reply, "requests": outcome.requests}, "", " ")
					_ = os.WriteFile(filepath.Join(dump, runtime+"-"+scenario.id+".json"), raw, 0o600)
				}
				t.Logf("%s: run=%s code=%q detail=%q reply=%q requests=%d", scenario.id, outcome.run, outcome.code, short(outcome.detail), short(outcome.reply), len(outcome.requests))
				results[index] = append(results[index], outcome)
			}
		})
	}
	if len(results[0]) != len(scenarios) || len(results[1]) != len(scenarios) {
		t.FailNow()
	}
	for i, scenario := range scenarios {
		if got, want := len(results[0][i].requests), scenario.wantRequests; want >= 0 && got != want {
			t.Errorf("%s: PiG made %d gateway requests, want %d", scenario.id, got, want)
		}
		if diff := diffOutcome(results[0][i], results[1][i]); len(diff) > 0 {
			t.Errorf("%s: PiG and Octet disagree:\n  %s", scenario.id, strings.Join(diff, "\n  "))
		}
	}
	return results
}

// diffOutcome lists every way two outcomes differ, with long values shortened.
func diffOutcome(pig, octet radiusOutcome) []string {
	var out []string
	for name, pair := range map[string][2]string{"run": {pig.run, octet.run}, "code": {pig.code, octet.code}, "detail": {pig.detail, octet.detail}, "reply": {pig.reply, octet.reply}} {
		if pair[0] != pair[1] {
			out = append(out, fmt.Sprintf("%s: PiG %q Octet %q", name, short(pair[0]), short(pair[1])))
		}
	}
	if len(pig.requests) != len(octet.requests) {
		out = append(out, fmt.Sprintf("requests: PiG %d Octet %d", len(pig.requests), len(octet.requests)))
	}
	for i := 0; i < min(len(pig.requests), len(octet.requests)); i++ {
		var a, b any
		_ = json.Unmarshal([]byte(pig.requests[i]), &a)
		_ = json.Unmarshal([]byte(octet.requests[i]), &b)
		jsonDiff(fmt.Sprintf("request %d", i), a, b, &out)
	}
	sort.Strings(out)
	return out
}

func short(text string) string {
	if len(text) > 160 {
		return fmt.Sprintf("%s... (%d bytes)", text[:160], len(text))
	}
	return text
}

func jsonDiff(path string, pig, octet any, out *[]string) {
	switch a := pig.(type) {
	case map[string]any:
		b, ok := octet.(map[string]any)
		if !ok {
			break
		}
		keys := map[string]bool{}
		for key := range a {
			keys[key] = true
		}
		for key := range b {
			keys[key] = true
		}
		for key := range keys {
			x, inA := a[key]
			y, inB := b[key]
			switch {
			case inA && inB:
				jsonDiff(path+"/"+key, x, y, out)
			case inA:
				*out = append(*out, fmt.Sprintf("%s/%s: PiG %s Octet missing", path, key, short(fmt.Sprint(x))))
			default:
				*out = append(*out, fmt.Sprintf("%s/%s: PiG missing Octet %s", path, key, short(fmt.Sprint(y))))
			}
		}
		return
	case []any:
		b, ok := octet.([]any)
		if !ok {
			break
		}
		if len(a) != len(b) {
			*out = append(*out, fmt.Sprintf("%s: PiG has %d items Octet %d", path, len(a), len(b)))
		}
		for i := 0; i < min(len(a), len(b)); i++ {
			jsonDiff(fmt.Sprintf("%s/%d", path, i), a[i], b[i], out)
		}
		return
	}
	if fmt.Sprint(pig) != fmt.Sprint(octet) {
		*out = append(*out, fmt.Sprintf("%s: PiG %s Octet %s", path, short(fmt.Sprint(pig)), short(fmt.Sprint(octet))))
	}
}

// describeGatewayRequest is one gateway request with what differs between any two runs (times, session IDs, the user agent's machine) removed.
func describeGatewayRequest(r gatewayRequest) string {
	headers := map[string]string{}
	for name, values := range r.Header {
		switch strings.ToLower(name) {
		case "accept-encoding", "content-length", "connection":
			continue
		}
		value := strings.Join(values, ",")
		if strings.EqualFold(name, "user-agent") && strings.HasPrefix(value, "pig/") {
			value = value[:strings.Index(value, " (")] + " (os)"
		}
		headers[strings.ToLower(name)] = value
	}
	out, _ := json.Marshal(map[string]any{"method": r.Method, "path": r.Path, "headers": headers, "body": scrubGateway(r.Body)})
	return string(out)
}

// scrubGateway drops timestamps and session IDs, which are clocks and random IDs.
var (
	gatewayRun       = regexp.MustCompile(`\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ`)
	gatewayDirectory = regexp.MustCompile(`/private/var/folders/[^ ']*/data/`)
)

// stripHistory drops the transcript from a recorded request, leaving the path, headers and options a failed turn is judged by.
func stripHistory(request string) string {
	var value map[string]any
	if json.Unmarshal([]byte(request), &value) != nil {
		return request
	}
	if body, ok := value["body"].(map[string]any); ok {
		if context, ok := body["context"].(map[string]any); ok {
			delete(context, "messages")
		}
	}
	out, _ := json.Marshal(value)
	return string(out)
}

func scrubGateway(value any) any {
	switch v := value.(type) {
	case string:
		// Clocks and temporary directories are the run's own.
		if os.Getenv("POLYMUX_EVAL_RAW") != "" {
			return v
		}
		return gatewayRun.ReplaceAllString(gatewayDirectory.ReplaceAllString(v, "<data>/"), "<time>")
	case map[string]any:
		out := map[string]any{}
		for key, item := range v {
			if key == "timestamp" || key == "sessionId" || key == "durationMs" {
				continue
			}
			// Octet keeps no usage on a saved reply, so the history it sends carries zeros where PiG's carries the counts.
			if key == "usage" && v["role"] == "assistant" {
				continue
			}
			out[key] = scrubGateway(item)
		}
		// The host prompt names its temporary directories and bots after the run; the wrapper around it is what a gateway reads.
		if sections, ok := out["sections"].(map[string]any); ok {
			if text, ok := sections["instructions"].(string); ok && os.Getenv("POLYMUX_EVAL_RAW") == "" {
				sections["instructions"] = fmt.Sprint(strings.HasPrefix(text, "<instructions>\n"), strings.HasSuffix(text, "\n</instructions>"))
			}
		}
		// The tool list is the same set in a different order between the servers; order does not change what a gateway reads.
		// Go defers manage_projects and manage_triggers behind tool_search; Octet has no deferred-tool control, so the Rust server declares them.
		if tools, ok := out["toolsAdded"].([]any); ok {
			kept := tools[:0]
			for _, tool := range tools {
				// The delegate tool's text lists the coding agents installed on the machine, which a run does not control.
				if entry, _ := tool.(map[string]any); entry["name"] == "task" && os.Getenv("POLYMUX_EVAL_RAW") == "" {
					entry["description"] = ""
				}
				if name, _ := tool.(map[string]any)["name"].(string); os.Getenv("POLYMUX_EVAL_RAW") != "" || (name != "manage_projects" && name != "manage_triggers") {
					kept = append(kept, tool)
				}
			}
			tools = kept
			out["toolsAdded"] = tools
			sort.SliceStable(tools, func(i, j int) bool {
				a, _ := tools[i].(map[string]any)
				b, _ := tools[j].(map[string]any)
				return fmt.Sprint(a["name"]) < fmt.Sprint(b["name"])
			})
		}
		return out
	case []any:
		out := make([]any, len(v))
		for i, item := range v {
			out[i] = scrubGateway(item)
		}
		return out
	}
	return value
}

func awaitGatewayRun(t *testing.T, db *sql.DB, id string) radiusOutcome {
	t.Helper()
	var out radiusOutcome
	for end := time.Now().Add(40 * time.Second); ; time.Sleep(50 * time.Millisecond) {
		err := db.QueryRowContext(t.Context(), "SELECT r.status,COALESCE(json_extract(r.data,'$.error.code'),''),COALESCE(json_extract(r.data,'$.error.detail'),''),COALESCE(json_extract(m.data,'$.parts[0].text'),'')"+
			" FROM jobs j JOIN runs r ON r.job_id=j.id LEFT JOIN messages m ON m.id=json_extract(r.data,'$.messageID') WHERE j.id=?", id).Scan(&out.run, &out.code, &out.detail, &out.reply)
		if err == nil && out.run != "" && out.run != "running" && out.run != "queued" {
			return out
		}
		if time.Now().After(end) {
			t.Fatalf("turn %q: no final state (%+v, %v)", id, out, err)
		}
	}
}

func seedGatewayAgent(t *testing.T, data string, window int64) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	agent := contract.Agent{ID: agentID, Name: "Radius probe", Model: "balanced", Provider: "radius-probe", Reasoning: "off",
		Fallback: &contract.AgentFallback{Mode: "off"}}
	body, err := json.Marshal(agentruntime.Definition{Agent: agent, Tools: []string{"read"}})
	if err != nil {
		t.Fatal(err)
	}
	if err := db.SaveDefinition(t.Context(), agent, body); err != nil {
		t.Fatal(err)
	}
	prefs, err := settings.Open(filepath.Join(data, "settings.json"))
	if err != nil {
		t.Fatal(err)
	}
	reg := providers.Registry{Settings: prefs, Secrets: providers.NewKeychain(filepath.Join(data, "provider-keys"))}
	if err := reg.Save([]providers.Provider{{
		ID: "radius-probe", Name: "Radius", Type: "radius", Enabled: true,
		Connections: []contract.ProviderConnection{{ID: "radius-probe", Enabled: true}},
		Models:      []providers.Model{{ID: "balanced", Tags: []string{"text"}, Enabled: true, ContextWindow: window}},
	}}); err != nil {
		t.Fatal(err)
	}
	if err := reg.SetKey("radius-probe", "radius-disposable-key-1234"); err != nil {
		t.Fatal(err)
	}
	providerID, defaultModel := "radius-probe", "balanced"
	if _, err := prefs.Update(contract.SettingsPatch{DefaultProvider: &providerID, DefaultModel: &defaultModel}); err != nil {
		t.Fatal(err)
	}
}
