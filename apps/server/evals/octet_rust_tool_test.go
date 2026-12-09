//go:build darwin

package evals

import (
	"bufio"
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
	"github.com/MichaelKinsy/PiG/agent"
)

const scriptedCall = "scripted-call"
const toolReply = "The fixture effect ran <&>"

func TestRustServerOctetTool(t *testing.T) {
	testRustServerOctetTool(t, false, false)
}

func TestRustServerOctetEffectLedger(t *testing.T) {
	t.Run("returned", func(t *testing.T) { testRustServerOctetTool(t, true, false) })
	t.Run("interrupted", func(t *testing.T) { testRustServerOctetCrash(t, true) })
}

func TestRustServerOctetSteer(t *testing.T) {
	testRustServerOctetTool(t, false, true)
}

func testRustServerOctetTool(t *testing.T, ledger, steer bool) {
	t.Helper()
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	if steer {
		worker = octetWireFence(t, absoluteOctetPath(t, worker), "steer_commit")
	}
	var profile []byte
	type evidence struct {
		trace   []string
		wire    [2]string
		steered string
	}
	var results [2]evidence
	for i, name := range []string{"go", "rust"} {
		if !t.Run(name, func(t *testing.T) {
			dir, err := filepath.EvalSymlinks(t.TempDir())
			if err != nil {
				t.Fatal(err)
			}
			effect := filepath.Join(dir, "effects")
			db, err := store.Open(t.Context(), filepath.Join(dir, "db"))
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			def := agentruntime.Definition{
				Agent: contract.Agent{ID: agentID, Name: "Polly", Model: evalModel}, Tools: []string{},
				ExtraTools: []agent.AgentTool{&fileEffect{path: effect}},
			}
			if err := db.Register(t.Context(), []contract.Agent{def.Agent}); err != nil {
				t.Fatal(err)
			}
			held, release := make(chan struct{}), make(chan struct{})
			first, sendTool := make(chan struct{}), make(chan struct{})
			steps := []Step{
				Fixed(nil, ToolReply(scriptedCall, "side_effect", map[string]any{})),
				{
					Expect: func(req *ChatRequest) error {
						if !hasToolResult(req, scriptedCall, "effect-ok") {
							return fmt.Errorf("provider did not receive the scripted tool result")
						}
						return nil
					},
					Response: func(*ChatRequest) Response {
						close(held)
						<-release
						return TextReply(toolReply)
					},
				},
			}
			if steer {
				steps[0].Response = func(*ChatRequest) Response {
					close(first)
					<-sendTool
					return ToolReply(scriptedCall, "side_effect", map[string]any{})
				}
			}
			provider := StartEmulator(steps)
			defer provider.Close()
			var toolReleased bool
			allowTool := func() {
				if !toolReleased {
					toolReleased = true
					close(sendTool)
				}
			}
			released := false
			allow := func() {
				if !released {
					close(release)
					released = true
				}
			}
			var base string
			var stop func()
			defer func() {
				allowTool()
				allow()
				if stop != nil {
					stop()
				}
			}()
			if i == 0 {
				if ledger {
					t.Setenv("POLYMUX_OCTET_EFFECT_LEDGER", "1")
				}
				if steer {
					t.Setenv("POLYMUX_OCTET_STEER", "1")
					t.Setenv("POLYMUX_OCTET_HOST", worker)
				}
				api, err := server.New(t.Context(), db, server.Config{
					DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def},
					Factory: newOctetFactory(dir, provider.URL, evalModel), Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
				})
				if err != nil {
					t.Fatal(err)
				}
				web := httptest.NewServer(api)
				base, stop = web.URL, func() { web.Close(); api.Close() }
			} else {
				base, stop = startRustAdmission(t, binary, worker, dir, provider.URL, profile)
			}
			cursor, start := octetCursor(t, db), time.Now()
			postOctetText(t, base, contract.SendRequest{ID: firstJob, Text: freshInput, AttachmentIDs: []string{}}, http.StatusAccepted)
			const steerID, steerText = "during-tool-user", "Keep going, and include this update."
			var admitted string
			if steer {
				select {
				case <-first:
				case <-time.After(5 * time.Second):
					t.Fatalf("first model request did not arrive: %v", provider.Failures())
				}
				request := contract.SendRequest{ID: steerID, Text: steerText, AttachmentIDs: []string{}}
				admitted = postOctetText(t, base, request, http.StatusAccepted)
				if replay := postOctetText(t, base, request, http.StatusOK); replay != admitted {
					t.Fatal("steer retry changed the admitted message")
				}
				checkParkedSteer(t, db, firstJob, steerID)
				allowTool()
				waitFixtureCut(t, filepath.Join(dir, "steer_commit-withheld"), func(data []byte) bool {
					var ack struct {
						Type   string
						CallID string `json:"call_id"`
					}
					return json.Unmarshal(data, &ack) == nil && ack.Type == "steer_commit" && ack.CallID == scriptedCall
				})
				checkConsumedSteer(t, db, steerID)
				checkToolTranscript(t, dir, steerText)
				select {
				case <-held:
					t.Fatal("next provider request escaped while the commit was withheld")
				case <-time.After(100 * time.Millisecond):
				}
				if provider.Count() != 1 {
					t.Fatal("next provider request escaped before the steer commit was acknowledged")
				}
				if err := os.WriteFile(filepath.Join(dir, "steer_commit-release"), []byte("release"), 0600); err != nil {
					t.Fatal(err)
				}
			}
			select {
			case <-held:
			case <-time.After(5 * time.Second):
				t.Fatalf("tool follow-up did not reach provider: %v", provider.Failures())
			}
			checkToolMarker(t, effect)
			checkToolRun(t, db, "running", ledger)
			checkToolReply(t, db, "streaming", "")
			if steer {
				checkConsumedSteer(t, db, steerID)
			}

			trace := readOctetTurn(t, base, cursor, start, "completed", &turnTiming{}, allow)
			if replay := fetchOctetEvents(t, base, cursor, start); !slices.Equal(trace, replay) {
				t.Fatal("live and replayed tool events differ")
			}
			checkToolEvents(t, trace, steer)
			jobs := 1
			if steer {
				jobs++
				checkConsumedSteer(t, db, steerID)
			}
			checkHTTPJob(t, db, firstJob, freshInput, toolReply, 1, jobs, true)
			checkToolRun(t, db, "completed", ledger)
			checkToolReply(t, db, "done", toolReply)
			checkToolMarker(t, effect)
			if steer {
				checkToolTranscript(t, dir, steerText)
			} else {
				checkToolTranscript(t, dir)
			}
			if err := provider.Done(); err != nil {
				t.Fatal(err)
			}
			reqs := provider.Requests()
			if len(reqs) != 2 {
				t.Fatalf("expected two model requests, got %d", len(reqs))
			}
			if i == 0 {
				profile = octetEffectProfile(t, reqs[0], ledger, false)
				if steer {
					var fields map[string]json.RawMessage
					if err := json.Unmarshal(profile, &fields); err != nil {
						t.Fatal(err)
					}
					fields["fixture_steering"] = json.RawMessage("true")
					profile, err = json.Marshal(fields)
					if err != nil {
						t.Fatal(err)
					}
				}
			}
			clock := normalizeDirectRequest(t, reqs[0], start, "", freshInput)
			followup := reqs[1]
			wantMessages := 4
			if steer {
				wantMessages++
			}
			if len(followup.Messages) != wantMessages || followup.Messages[0].Role != "system" ||
				followup.Messages[1].Role != "user" || followup.Messages[2].Role != "assistant" ||
				followup.Messages[3].Role != "tool" || followup.Messages[3].ToolCallID != scriptedCall ||
				contentText(followup.Messages[3].Content) != "effect-ok" {
				t.Fatalf("unexpected follow-up provider history: %s", followup.raw)
			}
			if steer {
				// The reminder rides on the latest user message, which is now the steer.
				followup.raw = stripVoiceReminder(followup.raw)
				m := followup.Messages[4]
				m.Content = stripVoiceReminder(m.Content)
				var parts []struct{ Type, Text string }
				if err := json.Unmarshal(m.Content, &parts); err != nil || m.Role != "user" || len(parts) != 2 ||
					parts[0].Type != "text" || parts[0].Text != agentruntime.SteerNote ||
					parts[1].Type != "text" || parts[1].Text != steerText ||
					bytes.Count(followup.raw, []byte(steerText)) != 1 ||
					bytes.Contains(reqs[0].raw, []byte(steerText)) {
					t.Fatalf("next provider request did not contain exactly one new steer: %s (%v)", m.Content, err)
				}
				t.Log("next provider request carried the new user input once; its job is done on the original run")
			}
			var calls []struct {
				ID       string
				Function struct{ Name, Arguments string }
			}
			if err := json.Unmarshal(followup.Messages[2].ToolCalls, &calls); err != nil || len(calls) != 1 ||
				calls[0].ID != scriptedCall || calls[0].Function.Name != "side_effect" || calls[0].Function.Arguments != "{}" {
				t.Fatalf("unexpected provider tool call: %s (%v)", followup.Messages[2].ToolCalls, err)
			}
			if got := normalizeUserClock(t, followup, 1, []string{freshInput}); got != clock ||
				!bytes.Equal(followup.Messages[1].Content, reqs[0].Messages[1].Content) {
				t.Fatal("tool follow-up changed the original input")
			}
			results[i] = evidence{trace: trace, wire: [2]string{string(reqs[0].raw), string(followup.raw)}}
			if steer {
				results[i].steered = normalizeOctetEvent(t, admitted, start)
			}
			t.Logf("one fixed effect, two provider requests, %d SSE events, completed tool history and job", len(trace))
		}) {
			return
		}
	}
	if !slices.Equal(results[0].trace, results[1].trace) {
		for i := range min(len(results[0].trace), len(results[1].trace)) {
			if results[0].trace[i] != results[1].trace[i] {
				t.Fatalf("event %d differs:\nGo %s\nRust %s", i+1, results[0].trace[i], results[1].trace[i])
			}
		}
		t.Fatal("tool SSE lengths differ")
	}
	if results[0].wire != results[1].wire {
		t.Fatal("provider request bytes differ after clock normalization")
	}
	if results[0].steered != results[1].steered {
		t.Fatal("admitted steer responses differ")
	}
	t.Log("Go and Rust matched both provider requests and the complete tool SSE trace")
}

func checkConsumedSteer(t *testing.T, db *store.Store, id string) {
	t.Helper()
	var state, delivery, parent string
	var seq, runs int
	err := db.DB.QueryRow(`SELECT state,delivery,json_extract(input,'$.parentRunID'),enqueued_seq,
		(SELECT count(*) FROM runs) FROM jobs WHERE id=?`, id).
		Scan(&state, &delivery, &parent, &seq, &runs)
	if err != nil || state != "done" || delivery != "steer" || parent != RunID(firstJob, agentID) || seq != 2 || runs != 1 {
		t.Fatalf("steer not consumed by original run: state=%s delivery=%s parent=%s seq=%d runs=%d (%v)", state, delivery, parent, seq, runs, err)
	}
}

func octetEffectProfile(t *testing.T, req *ChatRequest, ledger, pause bool) []byte {
	t.Helper()
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(requestProfile(t, req), &fields); err != nil {
		t.Fatal(err)
	}
	fields["fixture_effect"] = json.RawMessage("true")
	if ledger {
		fields["fixture_effect_ledger"] = json.RawMessage("true")
	}
	if pause {
		fields["fixture_effect_pause"] = json.RawMessage("true")
	}
	data, err := json.Marshal(fields)
	if err != nil {
		t.Fatal(err)
	}
	return data
}

func checkToolMarker(t *testing.T, file string) {
	t.Helper()
	data, err := os.ReadFile(file)
	if err != nil || string(data) != "effect\n" {
		t.Fatalf("expected one fixture effect: %q (%v)", data, err)
	}
}

func checkToolRun(t *testing.T, db *store.Store, status string, ledger bool) {
	t.Helper()
	id := RunID(firstJob, agentID)
	run, err := db.Run(t.Context(), id)
	if err != nil || run.Status != status || len(run.Tools) != 1 || run.ToolID != nil ||
		status == "running" && (run.Activity != "generating" || run.Summary != "Composing reply") {
		t.Fatalf("unexpected tool run: %+v (%v)", run, err)
	}
	tool := run.Tools[0]
	if tool.Name != "side_effect" || tool.ID != scriptedCall || tool.RunID != id || tool.Status != "completed" ||
		tool.Summary == nil || *tool.Summary != "" || tool.Output == nil || *tool.Output != "" {
		t.Fatalf("unexpected tool history: %+v", tool)
	}
	if ledger {
		checkEffectLedger(t, db, id, "returned")
	} else {
		var effects int
		if err := db.DB.QueryRow("SELECT count(*) FROM effects WHERE run_id=?", id).Scan(&effects); err != nil || effects != 0 {
			t.Fatalf("fixture unexpectedly reserved effects: %d (%v)", effects, err)
		}
	}
}

func checkEffectLedger(t *testing.T, db *store.Store, id, status string) {
	t.Helper()
	var count int
	var call, name, digest, got string
	err := db.DB.QueryRow(`SELECT (SELECT count(*) FROM effects),call_id,name,digest,status FROM effects WHERE run_id=?`, id).
		Scan(&count, &call, &name, &digest, &got)
	want := fmt.Sprintf("%x", sha256.Sum256([]byte("{}")))
	if err != nil || count != 1 || call != scriptedCall || name != "side_effect" || digest != want || got != status {
		t.Fatalf("ledger: count=%d call=%q name=%q hash=%q status=%q; want one %s (%v)", count, call, name, digest, got, status, err)
	}
}

func checkToolReply(t *testing.T, db *store.Store, status, text string) {
	t.Helper()
	message, err := db.Message(t.Context(), "reply:"+RunID(firstJob, agentID))
	if err != nil || message.Status != status || len(message.Parts) == 0 ||
		message.Parts[0].Kind != "tool" || message.Parts[0].Name == nil || *message.Parts[0].Name != "side_effect" {
		t.Fatalf("tool chip missing: %+v (%v)", message, err)
	}
	if text == "" && len(message.Parts) != 1 ||
		text != "" && (len(message.Parts) != 2 || message.Parts[1].Text == nil || *message.Parts[1].Text != text) {
		t.Fatalf("unexpected reply parts: %+v", message.Parts)
	}
}

func checkToolEvents(t *testing.T, trace []string, steer bool) {
	t.Helper()
	kinds := make([]string, 0, len(trace))
	for _, raw := range trace {
		var event contract.Event
		if err := json.Unmarshal([]byte(raw), &event); err != nil {
			t.Fatal(err)
		}
		kinds = append(kinds, event.Type)
		if event.Type == "message.done" && event.RunID != nil && event.Usage == nil {
			t.Fatal("terminal reply omitted usage")
		}
	}
	want := []string{"message.start", "message.done", "run.start", "run.update", "agent.presence",
		"message.start", "run.update"}
	if steer {
		want = append(want, "message.start", "message.done")
	}
	want = append(want, "tool.start", "message.tool_call", "tool.done",
		"message.delta", "message.done", "run.done", "agent.presence")
	if !slices.Equal(kinds, want) {
		t.Fatalf("tool event order %q, want %q", kinds, want)
	}
}

func checkToolTranscript(t *testing.T, dir string, wantSteers ...string) {
	t.Helper()
	file, err := os.Open(filepath.Join(dir, "octet", "sess-1.jsonl"))
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	type message struct {
		Content []map[string]json.RawMessage
	}
	var parts []map[string]json.RawMessage
	var steers []string
	scanner := bufio.NewScanner(file)
	for scanner.Scan() {
		var entry struct {
			Value struct {
				Type string
				User *message
			}
		}
		if err := json.Unmarshal(scanner.Bytes(), &entry); err != nil {
			t.Fatal(err)
		}
		if entry.Value.Type == "message" && entry.Value.User != nil {
			content := entry.Value.User.Content
			parts = append(parts, content...)
			if len(content) == 2 {
				var note, text string
				if json.Unmarshal(content[0]["Text"], &note) == nil && json.Unmarshal(content[1]["Text"], &text) == nil &&
					note == agentruntime.SteerNote {
					steers = append(steers, text)
				}
			}
		}
	}
	if err := scanner.Err(); err != nil {
		t.Fatal(err)
	}
	count := 0
	for _, part := range parts {
		raw, ok := part["ToolResult"]
		if !ok {
			continue
		}
		count++
		var result struct {
			CallID  string `json:"tool_call_id"`
			IsError bool   `json:"is_error"`
			Content []map[string]string
		}
		if err := json.Unmarshal(raw, &result); err != nil || result.CallID != scriptedCall || result.IsError ||
			len(result.Content) != 1 || result.Content[0]["Text"] != "effect-ok" {
			t.Fatalf("unexpected saved tool result: %s (%v)", raw, err)
		}
	}
	if count != 1 {
		t.Fatalf("expected one saved tool result, got %d", count)
	}
	if !slices.Equal(steers, wantSteers) {
		t.Fatalf("saved steers %q, want %q", steers, wantSteers)
	}
}
