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
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// completionStep is one answer of a loopback OpenAI-compatible endpoint: text, or a failure.
var calls atomic.Int64

var openedPath = regexp.MustCompile("open '[^']*'")

type completionStep struct {
	// tool answers with a call to the named tool, whose arguments are args.
	tool, args string
	text       string
	status  int
	body    string
	headers map[string]string
}

// completionEndpoint stands in for one provider of the chain and records what it is asked.
type completionEndpoint struct {
	name  string
	mu    sync.Mutex
	steps map[string][]completionStep // by model; the last step repeats
	trace *[]string
}

func (e *completionEndpoint) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	raw, _ := io.ReadAll(r.Body)
	var body struct {
		Model    string `json:"model"`
		Effort   string `json:"reasoning_effort"`
		Messages []struct {
			Role    string          `json:"role"`
			Content json.RawMessage `json:"content"`
		} `json:"messages"`
	}
	_ = json.Unmarshal(raw, &body)
	if dump := os.Getenv("POLYMUX_EVAL_DUMP"); dump != "" {
		if file, err := os.OpenFile(filepath.Join(dump, "fallback-requests.log"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600); err == nil {
			_, _ = fmt.Fprintf(file, "%s %s\n", e.name, raw)
			_ = file.Close()
		}
	}
	e.mu.Lock()
	history := ""
	for _, message := range body.Messages {
		if message.Role == "system" || message.Role == "developer" {
			continue
		}
		history += " " + message.Role
		content := string(message.Content)
		if content == "null" || content == "" {
			content = `""`
		}
		if message.Role == "assistant" {
			history += ":" + content
		}
		if message.Role == "tool" {
			history += ":" + openedPath.ReplaceAllString(content, "open 'PATH'")
		}
	}
	*e.trace = append(*e.trace, e.name+" "+body.Model+" "+body.Effort+history)
	steps := e.steps[body.Model]
	step := completionStep{status: 500, body: "{\"error\":{\"message\":\"no step left\"}}"}
	if len(steps) > 0 {
		step = steps[0]
		if len(steps) > 1 {
			e.steps[body.Model] = steps[1:]
		}
	}
	e.mu.Unlock()
	if step.text == "" && step.tool == "" {
		for name, value := range step.headers {
			w.Header().Set(name, value)
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(step.status)
		_, _ = io.WriteString(w, step.body)
		return
	}
	w.Header().Set("Content-Type", "text/event-stream")
	chunk := func(delta map[string]any, finish any, usage any) {
		line, _ := json.Marshal(map[string]any{"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": body.Model,
			"choices": []map[string]any{{"index": 0, "delta": delta, "finish_reason": finish}}, "usage": usage})
		_, _ = fmt.Fprintf(w, "data: %s\n\n", line)
		if f, ok := w.(http.Flusher); ok {
			f.Flush()
		}
	}
	if step.tool != "" {
		chunk(map[string]any{"role": "assistant", "tool_calls": []map[string]any{{"index": 0, "id": fmt.Sprintf("call_%s_%d", step.tool, calls.Add(1)), "type": "function", "function": map[string]any{"name": step.tool, "arguments": step.args}}}}, nil, nil)
		chunk(map[string]any{}, "tool_calls", map[string]any{"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18})
		_, _ = io.WriteString(w, "data: [DONE]\n\n")
		return
	}
	chunk(map[string]any{"role": "assistant", "content": step.text}, nil, nil)
	chunk(map[string]any{}, "stop", map[string]any{"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18})
	_, _ = io.WriteString(w, "data: [DONE]\n\n")
}

var quotaStep = completionStep{status: 429, body: "{\"error\":{\"type\":\"insufficient_quota\"}}"}

func refusedStep(message string) completionStep {
	return completionStep{status: 400, body: "{\"error\":{\"message\":\"" + message + "\"}}"}
}

// fallbackSetup is one bot and the providers it can reach.
type fallbackSetup struct {
	reasoning string
	// tools are the bot's tools; none when empty.
	tools    []string
	fallback *contract.AgentFallback
	// providers lists each provider's models, in order; the first is the bot's own.
	models [][]string
}

// fallbackTurn is one message of a run and what each provider answers while it is handled.
type fallbackTurn struct {
	id, text string
	steps    map[string]map[string][]completionStep // provider -> model -> answers
}

// TestRustServeFallbackChain runs one bot through both servers with three loopback providers and compares which
// models are tried in what order, with what reasoning, what the user is told and how the turn ends.
func TestRustServeFallbackChain(t *testing.T) {
	names := []string{"own", "plain", "twin"}
	models := [][]string{{"chosen", "other"}, {"smaller", "favourite"}, {"chosen"}}
	ok := func(text string) []completionStep { return []completionStep{{text: text}} }
	down := []completionStep{quotaStep}
	bad := []completionStep{{status: 401, body: "{}"}}
	cases := []struct {
		name  string
		setup fallbackSetup
		turns []fallbackTurn
	}{
		{name: "auto", setup: fallbackSetup{reasoning: "off", models: models}, turns: []fallbackTurn{
			{id: "fb-quota", text: "Own is spent.", steps: map[string]map[string][]completionStep{"own": {"chosen": down}, "twin": {"chosen": ok("twin answer")}}},
			// The spent model cools down, so the next turn goes straight to the twin.
			{id: "fb-cool", text: "Again.", steps: map[string]map[string][]completionStep{"own": {"chosen": down}, "twin": {"chosen": ok("twin again")}}},
		}},
		{name: "auto-preferred", setup: fallbackSetup{reasoning: "off", models: models}, turns: []fallbackTurn{
			{id: "fb-plain", text: "Twin is down too.", steps: map[string]map[string][]completionStep{"own": {"chosen": down}, "twin": {"chosen": down}, "plain": {"smaller": ok("plain answer")}}},
		}},
		{name: "off", setup: fallbackSetup{reasoning: "off", fallback: &contract.AgentFallback{Mode: "off"}, models: models}, turns: []fallbackTurn{
			{id: "fb-off", text: "Stay put.", steps: map[string]map[string][]completionStep{"own": {"chosen": []completionStep{{status: 401, body: "{}"}}}, "twin": {"chosen": ok("never")}}},
		}},
		{name: "custom", setup: fallbackSetup{reasoning: "off", models: models, fallback: &contract.AgentFallback{Mode: "custom", Models: []contract.FallbackModel{{Provider: "plain", Model: "smaller"}, {Provider: "twin", Model: "chosen"}}}}, turns: []fallbackTurn{
			{id: "fb-custom", text: "Follow my order.", steps: map[string]map[string][]completionStep{"own": {"chosen": []completionStep{{status: 401, body: "{}"}}}, "plain": {"smaller": ok("plain smaller")}}},
		}},
		{name: "rejected-then-answered", setup: fallbackSetup{reasoning: "off", models: models}, turns: []fallbackTurn{
			{id: "fb-refused", text: "Refused here.", steps: map[string]map[string][]completionStep{"own": {"chosen": []completionStep{refusedStep("own refused it")}}, "twin": {"chosen": ok("twin took it")}}},
		}},
		{name: "all-rejected", setup: fallbackSetup{reasoning: "off", models: models}, turns: []fallbackTurn{
			{id: "fb-allrefused", text: "Refused everywhere.", steps: map[string]map[string][]completionStep{"own": {"chosen": []completionStep{refusedStep("own refused it")}}, "twin": {"chosen": []completionStep{refusedStep("twin refused it")}}, "plain": {"favourite": []completionStep{refusedStep("plain refused it")}}}},
		}},
		{name: "unavailable", setup: fallbackSetup{reasoning: "off", models: models}, turns: []fallbackTurn{
			{id: "fb-unavailable", text: "Nobody is up.", steps: map[string]map[string][]completionStep{"own": {"chosen": []completionStep{{status: 401, body: "{}"}}}, "twin": {"chosen": []completionStep{{status: 401, body: "{}"}}}, "plain": {"smaller": []completionStep{{status: 401, body: "{}"}}}}},
		}},
		{name: "reasoning", setup: fallbackSetup{reasoning: "high", models: models, fallback: &contract.AgentFallback{Mode: "custom", Models: []contract.FallbackModel{{Provider: "plain", Model: "smaller", Reasoning: "low"}, {Provider: "own", Model: "other", Reasoning: "max"}}}}, turns: []fallbackTurn{
			{id: "fb-reasoning", text: "Think about it.", steps: map[string]map[string][]completionStep{"own": {"chosen": bad, "other": bad}, "plain": {"smaller": bad}}},
		}},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			compareFallback(t, names, c.setup, c.turns)
		})
	}
}

// TestRustServeFallbackRequests follows turns that make several provider requests through a fallback chain. Go's
// fallback layer runs for every request, so a turn that is answered by a replacement model shows its switch notice
// with each request, and a turn whose own model fails after a tool call switches in the middle; the Rust host works on
// whole worker attempts. The two must show the same notices and send the same requests to the same providers.
func TestRustServeFallbackRequests(t *testing.T) {
	names := []string{"own", "plain", "twin"}
	models := [][]string{{"chosen", "other"}, {"smaller", "favourite"}, {"chosen"}}
	ok := func(text string) completionStep { return completionStep{text: text} }
	call := completionStep{tool: "read", args: "{\"path\":\"no-such-file.txt\"}"}
	setup := fallbackSetup{reasoning: "off", models: models, tools: []string{"read"}}
	steps := func(own, twin []completionStep) map[string]map[string][]completionStep {
		return map[string]map[string][]completionStep{"own": {"chosen": own}, "twin": {"chosen": twin}}
	}
	cases := []struct {
		name  string
		turns []fallbackTurn
	}{
		{"tool-on-replacement", []fallbackTurn{{id: "fr-tool", text: "Own is spent.", steps: steps([]completionStep{quotaStep}, []completionStep{call, ok("twin answer")})}}},
		{"two-tools-on-replacement", []fallbackTurn{{id: "fr-two", text: "Own is spent.", steps: steps([]completionStep{quotaStep}, []completionStep{call, call, ok("twin answer")})}}},
		{"fails-after-a-tool", []fallbackTurn{{id: "fr-mid", text: "Own fails midway.", steps: steps([]completionStep{call, quotaStep}, []completionStep{ok("twin finished")})}}},
		{"fails-after-two-tools", []fallbackTurn{{id: "fr-mid2", text: "Own fails late.", steps: steps([]completionStep{call, call, quotaStep}, []completionStep{ok("twin finished")})}}},
		{"blip-after-a-tool", []fallbackTurn{{id: "fr-blip", text: "Own blips.", steps: steps([]completionStep{call, {status: 500, body: "{}"}, ok("own recovered")}, []completionStep{ok("twin never")})}}},
		{"next-turn-after-a-switch", []fallbackTurn{
			{id: "fr-first", text: "Own is spent.", steps: steps([]completionStep{quotaStep}, []completionStep{call, ok("twin answer")})},
			{id: "fr-next", text: "And again.", steps: steps([]completionStep{quotaStep}, []completionStep{call, ok("twin again")})},
		}},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			compareFallback(t, names, setup, c.turns)
		})
	}
}

func compareFallback(t *testing.T, names []string, setup fallbackSetup, turns []fallbackTurn) {
	t.Helper()
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	var results [2][]radiusOutcome
	for index, bin := range []struct{ name, file string }{{"PiG", goBin}, {"Octet", rustBin}} {
		var traceMu sync.Mutex
		var trace []string
		endpoints := map[string]*completionEndpoint{}
		urls := map[string]string{}
		for _, name := range names {
			endpoint := &completionEndpoint{name: name, steps: map[string][]completionStep{}, trace: &trace}
			server := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				traceMu.Lock()
				defer traceMu.Unlock()
				endpoint.ServeHTTP(w, r)
			}))
			server.Config.SetKeepAlivesEnabled(false)
			server.Start()
			t.Cleanup(server.Close)
			endpoints[name], urls[name] = endpoint, server.URL
		}
		runtime := bin.name
		serve := serveBinary{file: absoluteOctetPath(t, bin.file), runtime: runtime}
		if runtime == "PiG" {
			serve.flags = []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		} else {
			serve.flags = []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		}
		t.Run(runtime, func(t *testing.T) {
			label := map[string]string{"PiG": "fb-pig---", "Octet": "fb-octet--"}[runtime]
			dir := filepath.Join(os.TempDir(), label+strconv.FormatInt(time.Now().UnixNano(), 10))
			if err := os.MkdirAll(dir, 0o700); err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = os.RemoveAll(dir) })
			home := absoluteOctetPath(t, dir)
			data := filepath.Join(home, "data")
			seedFallbackAgent(t, data, names, urls, setup)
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
			for _, turn := range turns {
				traceMu.Lock()
				trace = nil
				for name, models := range turn.steps {
					endpoints[name].steps = map[string][]completionStep{}
					for model, steps := range models {
						endpoints[name].steps[model] = append([]completionStep(nil), steps...)
					}
				}
				traceMu.Unlock()
				body, _ := json.Marshal(contract.SendRequest{ID: turn.id, Text: turn.text})
				serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", owner, string(body), http.StatusAccepted).Body.Close()
				outcome := awaitGatewayRun(t, db, turn.id)
				outcome.events = gatewayEvents(t, db, turn.id)
				traceMu.Lock()
				outcome.requests = append([]string(nil), trace...)
				traceMu.Unlock()
				t.Logf("%s: run=%s code=%q detail=%q reply=%q events=%q requests=%q", turn.id, outcome.run, outcome.code, short(outcome.detail), short(outcome.reply), outcome.events, outcome.requests)
				results[index] = append(results[index], outcome)
			}
		})
	}
	if len(results[0]) != len(turns) || len(results[1]) != len(turns) {
		t.FailNow()
	}
	for i, turn := range turns {
		pig, octet := results[0][i], results[1][i]
		var diff []string
		for name, pair := range map[string][2]string{"run": {pig.run, octet.run}, "code": {pig.code, octet.code}, "detail": {pig.detail, octet.detail}, "reply": {pig.reply, octet.reply},
			"events": {fmt.Sprint(pig.events), fmt.Sprint(octet.events)}, "requests": {strings.Join(pig.requests, "|"), strings.Join(octet.requests, "|")}} {
			if pair[0] != pair[1] {
				diff = append(diff, fmt.Sprintf("%s: PiG %q Octet %q", name, pair[0], pair[1]))
			}
		}
		if len(diff) > 0 {
			t.Errorf("%s: PiG and Octet disagree:\n  %s", turn.id, strings.Join(diff, "\n  "))
		}
	}
}

func seedFallbackAgent(t *testing.T, data string, names []string, urls map[string]string, setup fallbackSetup) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	agent := contract.Agent{ID: agentID, Name: "Fallback probe", Model: setup.models[0][0], Provider: names[0], Reasoning: setup.reasoning, Fallback: setup.fallback}
	body, err := json.Marshal(agentruntime.Definition{Agent: agent, Tools: append([]string{}, setup.tools...)})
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
	var list []providers.Provider
	for i, name := range names {
		var models []providers.Model
		for _, id := range setup.models[i] {
			models = append(models, providers.Model{ID: id, Tags: []string{"text"}, Enabled: true})
		}
		list = append(list, providers.Provider{ID: name, Name: strings.ToUpper(name[:1]) + name[1:], Type: "custom", Enabled: true, BaseURL: urls[name] + "/v1",
			Connections: []contract.ProviderConnection{{ID: name, Enabled: true}}, Models: models})
	}
	if err := reg.Save(list); err != nil {
		t.Fatal(err)
	}
	for _, name := range names {
		if err := reg.SetKey(name, "disposable-key-"+name+"-1234"); err != nil {
			t.Fatal(err)
		}
	}
	providerID, defaultModel := names[0], setup.models[0][0]
	if _, err := prefs.Update(contract.SettingsPatch{DefaultProvider: &providerID, DefaultModel: &defaultModel}); err != nil {
		t.Fatal(err)
	}
}

// TestRustServeRejectionText sends one refused request of every shape through both servers and compares the
// reason the run ends with: Go's text is PiG's per-provider format of the status and the body.
func TestRustServeRejectionText(t *testing.T) {
	refusals := []struct {
		name   string
		status int
		body   string
	}{
		{"flat", 400, "{\"message\":\"flat refusal\"}"},
		{"envelope", 400, "{\"error\":{\"message\":\"envelope refusal\",\"code\":\"bad_thing\"}}"},
		{"fields", 400, "{\"error\":{\"message\":\"all fields\",\"type\":\"invalid_request_error\",\"param\":null,\"code\":\"c1\"}}"},
		{"nested", 400, "{\"error\":{\"message\":\"nested\",\"metadata\":{\"raw\":\"x\"}}}"},
		{"plain", 400, "plain text refusal"},
		{"empty", 400, ""},
		{"string-error", 400, "{\"error\":\"just a string\"}"},
		{"array", 400, "[\"one\",\"two\"]"},
		{"json-string", 400, "\"quoted\""},
		{"no-message", 400, "{\"error\":{\"code\":\"only_code\"}}"},
		{"secret", 400, "{\"error\":{\"message\":\"echo token=abc123def and sk-abcdefghijklmnop1\"}}"},
		{"unprocessable", 422, "{\"error\":{\"message\":\"unprocessable\"}}"},
		{"too-large", 413, "{\"error\":{\"message\":\"too large\"}}"},
		{"newline", 400, "line one\nline two\ttabbed"},
		{"bidi", 400, "{\"error\":{\"message\":\"hidden\u202eprose\"}}"},
		{"integer-keys", 400, "{\"error\":{\"b\":1,\"2\":2,\"message\":\"ordered\",\"1\":3.50,\"big\":1e21}}"},
		{"huge", 400, "{\"error\":{\"message\":\"" + strings.Repeat("huge ", 1500) + "\"}}"},
		{"long", 400, "{\"error\":{\"message\":\"" + strings.Repeat("long ", 400) + "\"}}"},
	}
	for _, refusal := range refusals {
		t.Run(refusal.name, func(t *testing.T) {
			step := []completionStep{{status: refusal.status, body: refusal.body}}
			compareFallback(t, []string{"own"}, fallbackSetup{reasoning: "off", models: [][]string{{"chosen"}}, fallback: &contract.AgentFallback{Mode: "off"}}, []fallbackTurn{
				{id: "rej-" + refusal.name, text: "Refused.", steps: map[string]map[string][]completionStep{"own": {"chosen": step}}},
			})
		})
	}
}