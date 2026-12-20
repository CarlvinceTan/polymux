//go:build darwin

package runtime

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/MichaelKinsy/PiG/agent"
	"github.com/MichaelKinsy/PiG/ai"
)

const fixtureModel = "polymux-fixture"

var textDefinition = Definition{
	Agent:  Agent{ID: "assistant", Model: fixtureModel},
	Tools:  []string{},
	Prompt: "Keep the user's line breaks.",
}

type modelRequest struct {
	Model    string `json:"model"`
	Messages []struct {
		Role    string          `json:"role"`
		Content json.RawMessage `json:"content"`
	} `json:"messages"`
	Tools []json.RawMessage `json:"tools"`
	wire  json.RawMessage
}

func octetBinary(t *testing.T) string {
	t.Helper()
	binary := os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" {
		t.Skip("set POLYMUX_OCTET_HOST to polymux-runtime or Octet v0.10.10 octet-host")
	}
	if !filepath.IsAbs(binary) {
		t.Fatal("POLYMUX_OCTET_HOST must be an absolute path")
	}
	return binary
}

func openTextRun(t *testing.T, dir, endpoint, binary, path string) (Session, func()) {
	t.Helper()
	if binary != "" {
		session, err := openOctetText(binary, dir, endpoint, fixtureModel, textDefinition, path)
		if err != nil {
			t.Fatal(err)
		}
		return session, func() { _ = session.Close() }
	}
	storage, release, err := NewDurableStorage(dir)
	if err != nil {
		t.Fatal(err)
	}
	runner, err := NewDurable(t.Context(), dir, endpoint, fixtureModel, "fixture", Client{}, storage)
	if err != nil {
		_ = release()
		t.Fatal(err)
	}
	session, err := runner.Open(t.Context(), textDefinition, path)
	if err != nil {
		_ = runner.Close()
		_ = release()
		t.Fatal(err)
	}
	return session, func() {
		for _, close := range []func() error{session.Close, runner.Close, release} {
			if err := close(); err != nil {
				t.Error(err)
			}
		}
	}
}

func textChunk(w io.Writer, text string) {
	fmt.Fprintf(w, "data: {\"id\":\"fixture\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":%q},\"finish_reason\":null}]}\n\n", text)
}

// textExchange runs two settled turns over the real model protocol, stopping
// the runtime and storage between them without seeding the second session.
func textExchange(t *testing.T, binary string) []modelRequest {
	t.Helper()
	dir := t.TempDir()
	ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
	defer cancel()
	const partial = "Answer"
	var observed [2]chan struct{}
	for i := range observed {
		observed[i] = make(chan struct{})
	}
	var calls atomic.Int32
	requests := make(chan modelRequest, 2)
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		n := int(calls.Add(1))
		var body modelRequest
		if n > 2 || r.Method != "POST" || r.URL.Path != "/v1/chat/completions" ||
			json.NewDecoder(r.Body).Decode(&body.wire) != nil || json.Unmarshal(body.wire, &body) != nil {
			http.Error(w, "unexpected model request", http.StatusBadRequest)
			return
		}
		requests <- body
		w.Header().Set("Content-Type", "text/event-stream")
		textChunk(w, partial)
		w.(http.Flusher).Flush()
		if binary != "" {
			// Require the native host to forward text before settlement.
			// The embedded PiG fixture does not deliver the single held chunk.
			select {
			case <-observed[n-1]:
			case <-r.Context().Done():
				return
			case <-ctx.Done():
				return
			}
		}
		textChunk(w, fmt.Sprintf(" %d.\n\nSecond line.", n))
		fmt.Fprintf(w, "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n")
		fmt.Fprintf(w, "data: {\"id\":\"fixture\",\"choices\":[],\"usage\":{\"prompt_tokens\":%d,\"completion_tokens\":%d,\"total_tokens\":%d,\"prompt_tokens_details\":{\"cached_tokens\":2}}}\n\ndata: [DONE]\n\n", 13+n, 5+n, 18+2*n)
	}))
	defer provider.Close()

	path := ""
	turns := [][]string{{"Hello.\n\nKeep this newline.", "Separate block.\nStill the same block."}, {"Continue from that."}}
	for i, parts := range turns {
		session, closeRun := openTextRun(t, dir, provider.URL+"/v1", binary, path)
		var once sync.Once
		var streamed strings.Builder
		var mu sync.Mutex
		input := turn(parts[0])
		for _, part := range parts[1:] {
			input.Parts = append(input.Parts, Part{Kind: "text", Text: new(part)})
		}
		result, err := session.Send(ctx, input, func(d Delta) error {
			mu.Lock()
			defer mu.Unlock()
			streamed.WriteString(d.Text)
			if streamed.Len() >= len(partial) {
				once.Do(func() { close(observed[i]) })
			}
			return nil
		})
		if path != "" && session.Path() != path {
			t.Error("reopen changed conversation identity")
		}
		path = session.Path()
		closeRun()
		mu.Lock()
		streamedText := streamed.String()
		mu.Unlock()
		if err != nil {
			t.Fatalf("turn %d (requests=%d, streamed=%q): %v", i+1, calls.Load(), streamedText, err)
		}
		want := Result{Text: fmt.Sprintf("Answer %d.\n\nSecond line.", i+1),
			Usage: Usage{InputTokens: int64(12 + i), OutputTokens: int64(6 + i)}}
		if result != want {
			t.Fatalf("turn %d: %+v, want %+v", i+1, result, want)
		}
		if binary != "" && streamedText != result.Text {
			t.Errorf("Octet streamed %q, want %q", streamedText, result.Text)
		} else if !strings.HasPrefix(result.Text, streamedText) {
			t.Errorf("streamed text isn't a prefix of the settled answer: %q", streamedText)
		}
	}
	if calls.Load() != 2 || len(requests) != 2 {
		t.Fatalf("got %d provider calls, want two", calls.Load())
	}
	return []modelRequest{<-requests, <-requests}
}

func TestOctetTextSession(t *testing.T) {
	binary := octetBinary(t)
	isolatePiG(t)
	for _, backend := range []struct{ name, binary string }{{"PiG", ""}, {"Octet", binary}} {
		t.Run(backend.name, func(t *testing.T) {
			requests := textExchange(t, backend.binary)
			for i, request := range requests {
				if request.Model != fixtureModel || len(request.Tools) != 0 {
					t.Errorf("turn %d: model=%q, %d tools", i+1, request.Model, len(request.Tools))
				}
			}
			first, reopened := requests[0].Messages, requests[1].Messages
			if len(first) != 2 || len(reopened) != 4 ||
				reopened[0].Role != "system" || reopened[1].Role != "user" ||
				reopened[2].Role != "assistant" || reopened[3].Role != "user" ||
				!reflect.DeepEqual(first, reopened[:2]) ||
				string(reopened[2].Content) != `"Answer 1.\n\nSecond line."` {
				t.Fatalf("turn history was not reopened intact: %+v", reopened)
			}
		})
	}
}

var turnClock = regexp.MustCompile(`^Current UTC time: \d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ \([A-Za-z]+\)`)

func comparableRequest(t *testing.T, raw json.RawMessage) map[string]any {
	t.Helper()
	var body map[string]any
	if err := json.Unmarshal(raw, &body); err != nil {
		t.Fatal(err)
	}
	messages, _ := body["messages"].([]any)
	for _, entry := range messages {
		message, _ := entry.(map[string]any)
		if message["role"] != "user" {
			continue
		}
		const clock = "Current UTC time: <fixture-clock>"
		switch content := message["content"].(type) {
		case string:
			message["content"] = turnClock.ReplaceAllString(content, clock)
		case []any:
			if len(content) > 0 {
				first, _ := content[0].(map[string]any)
				if text, ok := first["text"].(string); ok && first["type"] == "text" {
					first["text"] = turnClock.ReplaceAllString(text, clock)
				}
			}
		}
	}
	return body
}

// TestOctetExactRequests is deliberately a separate gate from text-session
// smoke coverage. The text lane is not qualified while this comparison fails.
func TestOctetExactRequests(t *testing.T) {
	binary := octetBinary(t)
	isolatePiG(t)
	pig, octet := textExchange(t, ""), textExchange(t, binary)
	for i := range pig {
		wantBody, gotBody := comparableRequest(t, pig[i].wire), comparableRequest(t, octet[i].wire)
		if !reflect.DeepEqual(gotBody, wantBody) {
			want, _ := json.Marshal(wantBody)
			got, _ := json.Marshal(gotBody)
			t.Errorf("turn %d provider-visible request differs\nPiG:   %s\nOctet: %s", i+1, want, got)
		}
	}
}

type sideEffectTool struct {
	calls     *atomic.Int32
	terminate bool
}

func (*sideEffectTool) Name() string                           { return "side_effect" }
func (*sideEffectTool) Label() string                          { return "Side effect" }
func (*sideEffectTool) Description() string                    { return "Run one side effect." }
func (*sideEffectTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolModeSequential }
func (*sideEffectTool) Schema() ai.ToolSchema {
	return ai.ToolSchema{Name: "side_effect", Description: "Run one side effect.", Parameters: map[string]any{
		"type": "object", "additionalProperties": false, "properties": map[string]any{},
	}}
}
func (s *sideEffectTool) Execute(context.Context, string, json.RawMessage, agent.ToolUpdateCallback) (agent.AgentToolResult, error) {
	s.calls.Add(1)
	return agent.AgentToolResult{
		Content:   []ai.ToolResultMessageContent{ai.TextContent{Text: "effect-ok"}},
		Terminate: s.terminate,
	}, nil
}

// TestOctetHostTool proves a Go-hosted tool runs once and its result reaches
// the model in the same turn on both engines.
func TestOctetHostTool(t *testing.T) {
	binary := octetBinary(t)
	isolatePiG(t)
	for _, backend := range []struct{ name, binary string }{{"PiG", ""}, {"Octet", binary}} {
		t.Run(backend.name, func(t *testing.T) {
			dir := t.TempDir()
			calls := &atomic.Int32{}
			tool := &sideEffectTool{calls: calls}
			definition := textDefinition
			definition.ExtraTools = []agent.AgentTool{tool}
			var providerCalls atomic.Int32
			provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				var body modelRequest
				if err := json.NewDecoder(r.Body).Decode(&body.wire); err != nil {
					http.Error(w, err.Error(), http.StatusBadRequest)
					return
				}
				providerCalls.Add(1)
				w.Header().Set("Content-Type", "text/event-stream")
				if !strings.Contains(string(body.wire), `"tool_calls"`) && !strings.Contains(string(body.wire), `"role":"tool"`) {
					fmt.Fprint(w, "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"type\":\"function\",\"function\":{\"name\":\"side_effect\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n")
					fmt.Fprint(w, "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n")
					return
				}
				if !strings.Contains(string(body.wire), "effect-ok") {
					http.Error(w, "missing tool result", http.StatusBadRequest)
					return
				}
				textChunk(w, "tool done")
				fmt.Fprint(w, "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
			}))
			defer provider.Close()
			var session Session
			var err error
			var closeRun func()
			if backend.binary != "" {
				session, err = openOctetText(backend.binary, dir, provider.URL+"/v1", fixtureModel, definition, "")
				if err == nil {
					closeRun = func() { _ = session.Close() }
				}
			} else {
				storage, release, err := NewDurableStorage(dir)
				if err != nil {
					t.Fatal(err)
				}
				runner, err := NewDurable(t.Context(), dir, provider.URL+"/v1", fixtureModel, "fixture", Client{}, storage)
				if err != nil {
					t.Fatal(err)
				}
				session, err = runner.Open(t.Context(), definition, "")
				if err != nil {
					t.Fatal(err)
				}
				closeRun = func() { _ = session.Close(); _ = runner.Close(); _ = release() }
			}
			if err != nil || session == nil {
				t.Fatal(err)
			}
			defer closeRun()
			result, err := session.Send(t.Context(), turn("use the tool"), nil)
			if err != nil {
				t.Fatal(err)
			}
			if result.Text != "tool done" || calls.Load() != 1 || providerCalls.Load() != 2 {
				t.Fatalf("text=%q calls=%d provider=%d", result.Text, calls.Load(), providerCalls.Load())
			}
		})
	}
}

// TestOctetPersistedToolHead stops after a tool result, then resumes from that
// persisted head without appending a user message.
func TestOctetPersistedToolHead(t *testing.T) {
	binary := octetBinary(t)
	isolatePiG(t)
	dir := t.TempDir()
	calls := &atomic.Int32{}
	definition := textDefinition
	definition.ExtraTools = []agent.AgentTool{&sideEffectTool{calls: calls, terminate: true}}
	var providerCalls atomic.Int32
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body modelRequest
		if err := json.NewDecoder(r.Body).Decode(&body.wire); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		switch providerCalls.Add(1) {
		case 1:
			fmt.Fprint(w, "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"type\":\"function\",\"function\":{\"name\":\"side_effect\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n")
			fmt.Fprint(w, "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n")
		case 2:
			wire := string(body.wire)
			if !strings.Contains(wire, `"role":"tool"`) || !strings.Contains(wire, "effect-ok") ||
				strings.Count(wire, `"role":"user"`) != 1 {
				http.Error(w, "resume did not start at the persisted tool result", http.StatusBadRequest)
				return
			}
			textChunk(w, "resumed")
			fmt.Fprint(w, "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
		default:
			http.Error(w, "unexpected model request", http.StatusBadRequest)
		}
	}))
	defer provider.Close()
	session, err := openOctetText(binary, dir, provider.URL+"/v1", fixtureModel, definition, "")
	if err != nil {
		t.Fatal(err)
	}
	defer session.Close()
	if _, err := session.Send(t.Context(), turn("use the tool"), nil); err != nil {
		t.Fatal(err)
	}
	if calls.Load() != 1 || providerCalls.Load() != 1 {
		t.Fatalf("first turn calls=%d provider=%d", calls.Load(), providerCalls.Load())
	}
	result, err := session.Resume(t.Context(), nil)
	if err != nil {
		t.Fatal(err)
	}
	if result.Text != "resumed" || calls.Load() != 1 || providerCalls.Load() != 2 {
		t.Fatalf("resume text=%q calls=%d provider=%d", result.Text, calls.Load(), providerCalls.Load())
	}
}

func TestOctetRejectsUnsupported(t *testing.T) {
	dir, endpoint := t.TempDir(), "http://127.0.0.1:1234/v1"
	t.Run("PiG session", func(t *testing.T) {
		if _, err := openOctetText("", dir, endpoint, fixtureModel, textDefinition, "durable:42"); err == nil {
			t.Fatal("a PiG conversation must not silently start an empty Octet session")
		}
	})
	t.Run("ephemeral definition", func(t *testing.T) {
		d := textDefinition
		d.Ephemeral = true
		if _, err := openOctetText("", dir, endpoint, fixtureModel, d, ""); err == nil {
			t.Fatal("the fixture must not persist ephemeral conversations")
		}
	})
	t.Run("empty input", func(t *testing.T) {
		session, err := openOctetText("", dir, endpoint, fixtureModel, textDefinition, "")
		if err != nil {
			t.Fatal(err)
		}
		if _, err := session.Send(t.Context(), turn(""), nil); err == nil || !strings.Contains(err.Error(), "nonempty") {
			t.Fatalf("empty input: %v", err)
		}
	})
}

func TestOctetAbort(t *testing.T) {
	binary := octetBinary(t)
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	opened, disconnected := make(chan struct{}), make(chan struct{})
	var calls atomic.Int32
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body modelRequest
		if json.NewDecoder(r.Body).Decode(&body) != nil {
			http.Error(w, "invalid model request", http.StatusBadRequest)
			return
		}
		switch calls.Add(1) {
		case 1:
			w.Header().Set("Content-Type", "text/event-stream")
			textChunk(w, "held")
			w.(http.Flusher).Flush()
			close(opened)
			<-r.Context().Done()
			close(disconnected)
		case 2:
			w.Header().Set("Content-Type", "text/event-stream")
			textChunk(w, "after abort")
			fmt.Fprint(w, "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n")
			fmt.Fprint(w, "data: [DONE]\n\n")
		default:
			http.Error(w, "late model retry", http.StatusBadRequest)
		}
	}))
	defer provider.Close()
	session, closeRun := openTextRun(t, t.TempDir(), provider.URL+"/v1", binary, "")
	defer closeRun()
	result := make(chan error, 1)
	go func() {
		_, err := session.Send(ctx, Message{Parts: []Part{{Text: new("Stop this.")}}}, nil)
		result <- err
	}()
	select {
	case <-opened:
	case err := <-result:
		t.Fatalf("turn ended before abort: %v", err)
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	if err := session.Abort(ctx); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-result:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("abort result: %v", err)
		}
	case <-ctx.Done():
		t.Fatal("Octet host did not exit after abort")
	}
	select {
	case <-disconnected:
	case <-ctx.Done():
		t.Fatal("provider stream did not close")
	}
	if calls.Load() != 1 {
		t.Fatal("Octet retried after abort")
	}
	// A session created by an interrupted first turn must reopen, not try to
	// create its JSONL again.
	sent, err := session.Send(ctx, turn("Try again."), nil)
	if err != nil || sent.Text != "after abort" {
		t.Fatalf("send after abort: %+v %v", sent, err)
	}
}
