//go:build darwin

package evals

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
	core "github.com/CarlvinceTan/polymux/packages/runtime"
	"github.com/MichaelKinsy/PiG/agent"
)

type steerBoundaryFactory struct {
	server.Factory
	beforeDrain func(context.Context) error
}

func (f steerBoundaryFactory) Open(ctx context.Context, def agentruntime.Definition, path string) (agentruntime.Session, error) {
	def.TurnContext = f.wrap(def.TurnContext)
	session, err := f.Factory.Open(ctx, def, path)
	if err != nil {
		return nil, err
	}
	binder, ok := session.(agentruntime.TurnBinder)
	if !ok {
		_ = session.Close()
		return nil, fmt.Errorf("expected a PiG session with turn binding")
	}
	return steerBoundarySession{Session: session, binder: binder, factory: f}, nil
}

func (f steerBoundaryFactory) wrap(resolve func() (context.Context, bool)) func() (context.Context, bool) {
	return func() (context.Context, bool) {
		original, ok := resolve()
		if !ok {
			return original, false
		}
		return core.WithSteers(original, func(ctx context.Context, persist func([]core.Message) error) error {
			if err := f.beforeDrain(ctx); err != nil {
				return err
			}
			return core.DrainSteers(original, persist)
		}), true
	}
}

type steerBoundarySession struct {
	agentruntime.Session
	binder  agentruntime.TurnBinder
	factory steerBoundaryFactory
}

func (s steerBoundarySession) BindTurn(before agent.BeforeToolCallHook, resolve func() (context.Context, bool)) {
	s.binder.BindTurn(before, s.factory.wrap(resolve))
}

func TestRustServerOctetSteerBatch(t *testing.T) {
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	worker = octetWireFence(t, absoluteOctetPath(t, worker), "steer_ready")
	ids := [2]string{"steer-before-tool", "steer-after-tool"}
	texts := [2]string{"Keep the earlier note.", "Also include the late note."}
	var traces [2][]string
	for n, name := range []string{"pig", "rust"} {
		if !t.Run(name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
			defer cancel()
			dir := absoluteOctetPath(t, t.TempDir())
			db, err := store.Open(ctx, filepath.Join(dir, "db"))
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			marker := filepath.Join(dir, "effects")
			def := agentruntime.Definition{
				Agent: contract.Agent{ID: agentID, Name: "Polly", Model: evalModel}, Tools: []string{},
				ExtraTools: []agent.AgentTool{&fileEffect{path: marker}},
			}
			if err := db.Register(ctx, []contract.Agent{def.Agent}); err != nil {
				t.Fatal(err)
			}
			started, tool, boundary, prepare, next, reply := make(chan struct{}), make(chan struct{}), make(chan struct{}),
				make(chan struct{}), make(chan struct{}), make(chan struct{})
			provider := StartEmulator([]Step{
				{Response: func(*ChatRequest) Response {
					close(started)
					select {
					case <-tool:
					case <-ctx.Done():
					}
					return ToolReply(scriptedCall, "side_effect", map[string]any{})
				}},
				{Response: func(*ChatRequest) Response {
					close(next)
					select {
					case <-reply:
					case <-ctx.Done():
					}
					return TextReply(toolReply)
				}},
			})
			defer provider.Close()
			var stop func()
			defer func() {
				cancel()
				if stop != nil {
					stop()
				}
			}()
			runID := RunID(firstJob, agentID)
			var base string
			if n == 0 {
				storage, closeStorage, err := agentruntime.NewDurableStorage(dir)
				if err != nil {
					t.Fatal(err)
				}
				runtime, err := agentruntime.NewDurable(ctx, dir, provider.URL, evalModel, evalKey, agentruntime.Client{}, storage)
				if err != nil {
					closeStorage()
					t.Fatal(err)
				}
				var once sync.Once
				factory := steerBoundaryFactory{Factory: runtime, beforeDrain: func(ctx context.Context) error {
					run, err := db.Run(ctx, runID)
					if err != nil || len(run.Tools) == 0 || run.Tools[0].Status != "completed" {
						return err
					}
					once.Do(func() { close(boundary) })
					select {
					case <-prepare:
						return nil
					case <-ctx.Done():
						return ctx.Err()
					}
				}}
				api, err := server.New(ctx, db, server.Config{
					DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def},
					Factory: factory, Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
				})
				if err != nil {
					_ = runtime.Close()
					closeStorage()
					t.Fatal(err)
				}
				web := httptest.NewServer(api)
				base, stop = web.URL, func() { web.Close(); api.Close(); _ = runtime.Close(); closeStorage() }
			} else {
				profile := []byte(`{"system_prompt":"","fixture_effect":true,"fixture_effect_ledger":true,"fixture_steering":true,
					"tools":[{"name":"side_effect","description":"Run one side effect.","parameters":{"type":"object","additionalProperties":false,"properties":{}}}]}`)
				base, stop = startRustAdmission(t, binary, worker, dir, provider.URL, profile)
			}
			cursor, start := octetCursor(t, db), time.Now()
			postOctetText(t, base, contract.SendRequest{ID: firstJob, Text: freshInput}, http.StatusAccepted)
			waitBatchSignal(t, ctx, started, "initial provider request")
			postBatchSteer(t, base, ids[0], texts[0])
			checkBatchSteers(t, db, runID, ids[:1], "steer")
			close(tool)

			if n == 0 {
				select {
				case <-boundary:
				case <-next:
					r, err := db.Run(ctx, runID)
					t.Fatalf("PiG requested again without reaching the gate: tool=%+v run=%s (%v)", r.Tools, r.Status, err)
				case <-time.After(5 * time.Second):
					r, err := db.Run(ctx, runID)
					t.Fatalf("PiG did not reach the gate: tool=%+v run=%s provider=%d (%v)", r.Tools, r.Status, provider.Count(), err)
				}
			} else {
				waitBatchFence(t, dir, "steer_ready")
				checkToolTranscript(t, dir)
			}
			checkToolMarker(t, marker)
			run, err := db.Run(ctx, runID)
			if err != nil || len(run.Tools) != 1 || run.Tools[0].Status != "completed" || run.Status != "running" {
				t.Fatalf("late steer must arrive after tool.done: %+v (%v)", run, err)
			}
			postBatchSteer(t, base, ids[1], texts[1])
			checkBatchSteers(t, db, runID, ids[:], "steer")
			if provider.Count() != 1 {
				t.Fatal("second provider request escaped before the late POST")
			}
			if n == 0 {
				close(prepare)
			} else {
				releaseBatchFence(t, dir, "steer_ready")
				waitBatchFence(t, dir, "steer_commit")
				checkBatchSteers(t, db, runID, ids[:], "done")
				checkToolTranscript(t, dir, texts[:]...)
				select {
				case <-next:
					t.Fatal("second provider request escaped while the commit was withheld")
				case <-time.After(100 * time.Millisecond):
				}
				if provider.Count() != 1 {
					t.Fatal("second provider request escaped before the batch commit")
				}
				releaseBatchFence(t, dir, "steer_commit")
			}
			waitBatchSignal(t, ctx, next, "provider request with both steers")
			checkBatchSteers(t, db, runID, ids[:], "done")
			checkBatchRequests(t, provider.Requests(), texts)
			trace := readOctetTurn(t, base, cursor, start, "completed", &turnTiming{}, func() { close(reply) })
			if replay := fetchOctetEvents(t, base, cursor, start); !slices.Equal(trace, replay) {
				t.Fatal("live batch SSE and replay differ")
			}
			checkBatchSteers(t, db, runID, ids[:], "done")
			checkBatchFinal(t, db, runID)
			checkToolMarker(t, marker)
			if err := provider.Done(); err != nil {
				t.Fatal(err)
			}
			traces[n] = projectBatchSSE(t, trace, name)
			t.Logf("%d SSE events; two ordered steers including one after tool.done; both jobs done on the original run", len(trace))
		}) {
			return
		}
	}
	if !slices.Equal(traces[0], traces[1]) {
		for i := range min(len(traces[0]), len(traces[1])) {
			if traces[0][i] != traces[1][i] {
				t.Fatalf("batch SSE event %d:\nPiG  %s\nRust %s", i+1, traces[0][i], traces[1][i])
			}
		}
		t.Fatalf("batch SSE lengths: PiG %d, Rust %d", len(traces[0]), len(traces[1]))
	}
}

func postBatchSteer(t *testing.T, base, id, text string) {
	t.Helper()
	request := contract.SendRequest{ID: id, Text: text}
	first := postOctetText(t, base, request, http.StatusAccepted)
	if replay := postOctetText(t, base, request, http.StatusOK); replay != first {
		t.Fatal("retry changed the admitted steer")
	}
}

func waitBatchSignal(t *testing.T, ctx context.Context, signal <-chan struct{}, detail string) {
	t.Helper()
	select {
	case <-signal:
	case <-ctx.Done():
		t.Fatalf("did not reach %s", detail)
	}
}

func waitBatchFence(t *testing.T, dir, kind string) {
	t.Helper()
	waitFixtureCut(t, filepath.Join(dir, kind+"-withheld"), func(data []byte) bool {
		var frame struct {
			Type   string
			CallID string `json:"call_id"`
		}
		return json.Unmarshal(data, &frame) == nil && frame.Type == kind && frame.CallID == scriptedCall
	})
}

func releaseBatchFence(t *testing.T, dir, kind string) {
	t.Helper()
	if err := os.WriteFile(filepath.Join(dir, kind+"-release"), []byte("release"), 0600); err != nil {
		t.Fatal(err)
	}
}

func checkBatchSteers(t *testing.T, db *store.Store, parent string, ids []string, state string) {
	t.Helper()
	for i, id := range ids {
		var got, delivery, run string
		var seq, runs int
		err := db.DB.QueryRow(`SELECT state,delivery,json_extract(input,'$.parentRunID'),enqueued_seq,
			(SELECT count(*) FROM runs) FROM jobs WHERE id=?`, id).Scan(&got, &delivery, &run, &seq, &runs)
		if err != nil || got != state || delivery != "steer" || run != parent || seq != i+2 || runs != 1 {
			t.Fatalf("%s state=%q delivery=%q parent=%q seq=%d runs=%d (%v)", id, got, delivery, run, seq, runs, err)
		}
	}
}

func checkBatchFinal(t *testing.T, db *store.Store, runID string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	for {
		var state string
		if err := db.DB.QueryRowContext(ctx, "SELECT state FROM jobs WHERE id=?", firstJob).Scan(&state); err != nil {
			t.Fatal(err)
		}
		if state == "done" {
			break
		}
		select {
		case <-ctx.Done():
			t.Fatal("original job did not finish")
		case <-time.After(10 * time.Millisecond):
		}
	}
	run, err := db.Run(ctx, runID)
	if err != nil || run.Status != "completed" || run.Attempt != 1 || len(run.Tools) != 1 || run.Tools[0].Status != "completed" {
		t.Fatalf("unexpected final run: %+v (%v)", run, err)
	}
	msg, err := db.Message(ctx, "reply:"+runID)
	if err != nil || msg.Status != "done" || store.Text(msg) != toolReply {
		t.Fatalf("unexpected final reply: %+v (%v)", msg, err)
	}
}

func checkBatchRequests(t *testing.T, requests []*ChatRequest, texts [2]string) {
	t.Helper()
	if len(requests) != 2 {
		t.Fatalf("expected exactly two provider requests, got %d", len(requests))
	}
	first, second := requestText(requests[0]), requestText(requests[1])
	if strings.Contains(first, agentruntime.SteerNote) || strings.Count(second, agentruntime.SteerNote) != len(texts) {
		t.Fatal("expected no steering notes in request one and exactly one per steer in request two")
	}
	for _, text := range texts {
		if strings.Contains(first, text) {
			t.Fatalf("first provider request contains steer %q", text)
		}
	}
	last := requests[1]
	var ordered []string
	for _, m := range last.Messages {
		text := contentText(m.Content)
		switch {
		case m.Role == "user" && strings.Contains(text, freshInput):
			ordered = append(ordered, "initial")
		case m.Role == "assistant" && strings.Contains(string(m.ToolCalls), scriptedCall):
			var calls []struct {
				ID       string
				Function struct{ Name, Arguments string }
			}
			if err := json.Unmarshal(m.ToolCalls, &calls); err != nil || len(calls) != 1 ||
				calls[0].ID != scriptedCall || calls[0].Function.Name != "side_effect" || calls[0].Function.Arguments != "{}" {
				t.Fatalf("unexpected provider call %s (%v)", m.ToolCalls, err)
			}
			ordered = append(ordered, "call")
		case m.Role == "tool" && m.ToolCallID == scriptedCall && text == "effect-ok":
			ordered = append(ordered, "result")
		case m.Role == "user" && strings.Contains(text, agentruntime.SteerNote):
			var parts []struct{ Type, Text string }
			if err := json.Unmarshal(m.Content, &parts); err != nil || len(parts) < 2 {
				t.Fatalf("malformed steer in provider request: %s (%v)", m.Content, err)
			}
			note, body := parts[len(parts)-2], parts[len(parts)-1]
			if note.Type != "text" || note.Text != agentruntime.SteerNote || body.Type != "text" {
				t.Fatalf("steer note and text must be separate final parts: %s", m.Content)
			}
			for _, want := range texts {
				if body.Text == want {
					ordered = append(ordered, want)
				}
			}
		}
	}
	want := []string{"initial", "call", "result", texts[0], texts[1]}
	if !slices.Equal(ordered, want) {
		t.Fatalf("provider order %q want %q: %v", ordered, want, last.Messages)
	}
	for _, text := range texts {
		if strings.Count(second, text) != 1 {
			t.Fatalf("provider did not receive %q exactly once", text)
		}
	}
}

func projectBatchSSE(t *testing.T, trace []string, runtime string) []string {
	t.Helper()
	call, excerpt := scriptedCall, "effect-ok"
	if runtime == "rust" {
		call, excerpt = scriptedCall, ""
	}
	normalizeTool := func(tool *contract.ToolActivity) {
		if tool.ID != call || tool.Output != nil && *tool.Output != excerpt {
			t.Fatalf("%s unexpected tool presentation: %+v", runtime, tool)
		}
		tool.ID = "<host-call>"
		if tool.Output != nil {
			value := "<host-excerpt>"
			tool.Output = &value
		}
	}
	var projected []string
	for _, raw := range trace {
		var event contract.Event
		if err := json.Unmarshal([]byte(raw), &event); err != nil {
			t.Fatal(err)
		}
		if event.Tool != nil {
			normalizeTool(event.Tool)
		}
		if event.Run != nil {
			if event.Run.ToolID != nil {
				if *event.Run.ToolID != call {
					t.Fatalf("%s unexpected active tool ID %q", runtime, *event.Run.ToolID)
				}
				value := "<host-call>"
				event.Run.ToolID = &value
			}
			for i := range event.Run.Tools {
				normalizeTool(&event.Run.Tools[i])
			}
		}
		out, err := json.Marshal(event)
		if err != nil {
			t.Fatal(err)
		}
		projected = append(projected, string(out))
	}
	return projected
}
