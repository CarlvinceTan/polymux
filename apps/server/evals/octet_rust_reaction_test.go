//go:build darwin

package evals

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

const reactionTool = "react_to_message"
const reactionEmoji = "👩🏽‍💻"
const reactionReply = "I noted it."

func TestRustServerOctetReaction(t *testing.T) {
	binary, worker := reactionBinaries(t)
	for _, scenario := range []string{"current", "foreign"} {
		t.Run(scenario, func(t *testing.T) {
			allowed := scenario == "current"
			args := map[string]any{"emoji": reactionEmoji}
			target, status, result := firstJob, "completed", reactionResult(firstJob)
			if !allowed {
				target, status, result = "other-message", "failed", "reaction is unavailable"
				args["message_id"] = target
			}
			var goTrace []string
			var profile []byte
			for i, implementation := range []string{"go", "rust"} {
				if !t.Run(implementation, func(t *testing.T) {
					dir, db, def := reactionDB(t)
					if !allowed {
						// Membership in both conversations is not permission to cross the run's chat.
						if _, err := db.DB.Exec(`INSERT INTO threads(id,agent_id) VALUES('other',?);
							INSERT INTO thread_members(thread_id,agent_id,position) VALUES('other',?,0)`, agentID, agentID); err != nil {
							t.Fatal(err)
						}
						message := contract.Message{ID: target, ThreadID: "other", Role: "user", Status: "done", Parts: []contract.Part{}, CreatedAt: store.Now()}
						if _, err := db.Append(t.Context(), contract.Event{ConversationID: "other", Type: "message.done"}, &message); err != nil {
							t.Fatal(err)
						}
					}
					held, release := make(chan struct{}), make(chan struct{})
					allow := sync.OnceFunc(func() { close(release) })
					provider := StartEmulator([]Step{
						Fixed(nil, ToolReply(scriptedCall, reactionTool, args)),
						{Expect: func(req *ChatRequest) error {
							if m, ok := toolMessage(req, scriptedCall); !ok || contentText(m.Content) != result {
								return fmt.Errorf("provider tool result %q, want %q", contentText(m.Content), result)
							}
							return nil
						}, Response: func(*ChatRequest) Response {
							close(held)
							<-release
							return TextReply(reactionReply)
						}},
					})
					defer provider.Close()
					var base string
					var stop func()
					if i == 0 {
						base, stop = goReactionServer(t, dir, provider.URL, db, def)
					} else {
						base, stop = startRustAdmission(t, binary, worker, dir, provider.URL, profile)
					}
					defer func() { allow(); stop() }()
					cursor, start := octetCursor(t, db), time.Now()
					postOctetText(t, base, contract.SendRequest{ID: firstJob, Text: freshInput}, http.StatusAccepted)
					select {
					case <-held:
					case <-time.After(5 * time.Second):
						t.Fatalf("tool result did not reach the provider: %v", provider.Failures())
					}
					checkReactionState(t, db, firstJob, target, status, allowed)
					if !allowed {
						checkStoredReaction(t, db, firstJob, false)
					}
					trace := readOctetTurn(t, base, cursor, start, "completed", &turnTiming{}, allow)
					if replay := fetchOctetEvents(t, base, cursor, start); !slices.Equal(trace, replay) {
						t.Fatal("reaction stream and replay differ")
					}
					checkReactionEvents(t, trace, allowed)
					checkHTTPJob(t, db, firstJob, freshInput, reactionReply, 1, 1, true)
					if err := provider.Done(); err != nil {
						t.Fatal(err)
					}
					if i == 0 {
						profile, goTrace = reactionProfile(t, provider.Requests()[0]), trace
					} else {
						compareReactionTrace(t, goTrace, trace)
					}
					t.Logf("%s reaction; %d streamed and replayed events; no external effect receipt", status, len(trace))
				}) {
					return
				}
			}
		})
	}
}

func TestRustServerOctetReactionRecovery(t *testing.T) {
	binary, worker := reactionBinaries(t)
	fenced := octetWireFence(t, absoluteOctetPath(t, worker), "tool_result")
	const job, text = "x2k-user", "effect then crash"
	var profile []byte
	var goTrace []string
	for i, implementation := range []string{"go", "rust"} {
		if !t.Run(implementation, func(t *testing.T) {
			dir, db, def := reactionDB(t)
			initial := StartEmulator([]Step{Fixed(nil, ToolReply(scriptedCall, reactionTool, map[string]any{"emoji": reactionEmoji}))})
			defer initial.Close()
			var stop func()
			defer func() {
				if stop != nil {
					stop()
				}
			}()
			start := time.Now()
			if i == 0 {
				t.Setenv("POLYMUX_OCTET_HOST", fenced)
				child := startOctetChild(t, dir, initial.URL, "reaction", "")
				stop = func() {
					killGroup(t, child.Process.Pid)
					if raw, err := os.ReadFile(filepath.Join(dir, "worker.pid")); err == nil {
						if pid, err := strconv.Atoi(string(raw)); err == nil {
							killGroup(t, pid)
						}
					}
					_ = child.Wait()
				}
			} else {
				var base string
				base, stop = startRustAdmission(t, binary, fenced, dir, initial.URL, profile)
				postOctetText(t, base, contract.SendRequest{ID: job, Text: text, AttachmentIDs: []string{}}, http.StatusAccepted)
			}
			waitFixtureCut(t, filepath.Join(dir, "tool_result-withheld"), func(raw []byte) bool {
				var frame struct {
					CallID  string `json:"call_id"`
					Content string
				}
				return json.Unmarshal(raw, &frame) == nil && frame.CallID == "call-0" && frame.Content == reactionResult(job)
			})
			stop()
			stop = nil
			checkReactionState(t, db, job, job, "completed", true)
			file := filepath.Join(dir, "octet", "sess-1.jsonl")
			before, _ := readToolCut(t, file, false, reactionTool)
			if err := initial.Done(); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				profile = reactionProfile(t, initial.Requests()[0])
			}
			var reactions int
			query := `SELECT count(*) FROM events WHERE thread_id=? AND json_extract(data,'$.type')='message.reactions'`
			if err := db.DB.QueryRow(query, agentID).Scan(&reactions); err != nil || reactions != 1 {
				t.Fatalf("expected one durable reaction at the cut: %d (%v)", reactions, err)
			}
			cursor := octetCursor(t, db)
			restart := StartEmulator([]Step{Fixed(nil, TextReply(reactionReply))})
			defer restart.Close()
			var base string
			if i == 0 {
				t.Setenv("POLYMUX_OCTET_HOST", worker)
				base, stop = goReactionServer(t, dir, restart.URL, db, def)
			} else {
				base, stop = startRustAdmission(t, binary, worker, dir, restart.URL, profile)
			}
			trace := readOctetTurn(t, base, cursor, start, "completed", &turnTiming{}, func() {})
			checkToolRestartEvents(t, trace)
			after, outcome := readToolCut(t, file, true, reactionTool)
			if !bytes.HasPrefix(after, before) || !strings.Contains(outcome, "indeterminate after restart") {
				t.Fatal("recovery did not append an indeterminate result to the original call")
			}
			if err := restart.Done(); err != nil || restart.Count() != 1 ||
				!hasToolResult(restart.Requests()[0], scriptedCall, outcome) {
				t.Fatalf("unexpected recovery provider evidence: %v", err)
			}
			checkStoredReaction(t, db, job, true)
			runID := RunID(job, agentID)
			checkUnsavedToolState(t, db, runID, job, "done", 2, 1, false, reactionTool)
			reply, err := db.Message(t.Context(), "reply:"+runID)
			if err != nil || store.Text(reply) != reactionReply {
				t.Fatalf("unexpected recovered reply: %q (%v)", store.Text(reply), err)
			}
			if i == 0 {
				goTrace = trace
			} else {
				compareReactionTrace(t, goTrace, trace)
			}
			t.Logf("SIGKILL after committed reaction, before worker save: one preserved reaction, no new tool or reaction events, %d recovery frames", len(trace))
		}) {
			return
		}
	}
}

func reactionBinaries(t *testing.T) (string, string) {
	t.Helper()
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	return binary, worker
}

func reactionDB(t *testing.T) (string, *store.Store, agentruntime.Definition) {
	t.Helper()
	dir := absoluteOctetPath(t, t.TempDir())
	db, err := store.Open(t.Context(), filepath.Join(dir, "db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	def := agentruntime.Definition{Agent: contract.Agent{ID: agentID, Name: "Polly", Model: evalModel}, Tools: []string{}}
	if err := db.Register(t.Context(), []contract.Agent{def.Agent}); err != nil {
		t.Fatal(err)
	}
	return dir, db, def
}

func goReactionServer(t *testing.T, dir, provider string, db *store.Store, def agentruntime.Definition) (string, func()) {
	t.Helper()
	api, err := server.New(t.Context(), db, server.Config{
		DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def},
		Factory: reactionFactory(dir, provider), Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}
	web := httptest.NewServer(api)
	return web.URL, func() { web.Close(); api.Close() }
}

func reactionProfile(t *testing.T, req *ChatRequest) []byte {
	t.Helper()
	var profile map[string]json.RawMessage
	if err := json.Unmarshal(requestProfile(t, req), &profile); err != nil {
		t.Fatal(err)
	}
	profile["fixture_reaction"] = json.RawMessage("true")
	raw, err := json.Marshal(profile)
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

func reactionResult(id string) string {
	actor := agentID
	data, _ := json.Marshal(map[string]any{"message_id": id, "reactions": []contract.Reaction{{Emoji: reactionEmoji, AgentID: &actor}}})
	return string(data)
}

func checkStoredReaction(t *testing.T, db *store.Store, id string, allowed bool) {
	t.Helper()
	message, err := db.Message(t.Context(), id)
	want := 0
	if allowed {
		want = 1
	}
	if err != nil || len(message.Reactions) != want || allowed && (message.Reactions[0].Emoji != reactionEmoji ||
		message.Reactions[0].AgentID == nil || *message.Reactions[0].AgentID != agentID) {
		t.Fatalf("wrong persisted reaction for %s: %+v (%v)", id, message.Reactions, err)
	}
}

func checkReactionState(t *testing.T, db *store.Store, job, message, status string, allowed bool) {
	t.Helper()
	checkStoredReaction(t, db, message, allowed)
	run, err := db.Run(t.Context(), RunID(job, agentID))
	if err != nil || run.Status != "running" || len(run.Tools) != 1 || run.Tools[0].ID != "call-0" ||
		run.Tools[0].Name != reactionTool || run.Tools[0].Status != status {
		t.Fatalf("wrong persisted tool state: %+v (%v)", run, err)
	}
	var effects int
	if err := db.DB.QueryRow("SELECT count(*) FROM effects").Scan(&effects); err != nil || effects != 0 {
		t.Fatalf("reversible reaction reserved an external effect: %d (%v)", effects, err)
	}
}

func checkReactionEvents(t *testing.T, trace []string, allowed bool) {
	t.Helper()
	var kinds []string
	for _, raw := range trace {
		var event contract.Event
		if err := json.Unmarshal([]byte(raw), &event); err != nil {
			t.Fatal(err)
		}
		switch event.Type {
		case "tool.start", "message.tool_call", "tool.done":
			kinds = append(kinds, event.Type)
		case "message.reactions":
			kinds = append(kinds, event.Type)
			if event.RunID != nil || event.MessageID == nil || *event.MessageID != firstJob ||
				event.AgentID == nil || *event.AgentID != agentID || event.Message == nil || len(event.Message.Reactions) != 1 {
				t.Fatalf("unexpected reaction SSE payload: %s", raw)
			}
		}
	}
	want := []string{"tool.start", "message.tool_call", "tool.done"}
	if allowed {
		want = slices.Insert(want, 2, "message.reactions")
	}
	if !slices.Equal(kinds, want) {
		t.Fatalf("tool events %v, want %v", kinds, want)
	}
}

func compareReactionTrace(t *testing.T, goTrace, rustTrace []string) {
	t.Helper()
	for i := range min(len(goTrace), len(rustTrace)) {
		if goTrace[i] != rustTrace[i] {
			t.Fatalf("reaction SSE event %d differs:\nGo %s\nRust %s", i+1, goTrace[i], rustTrace[i])
		}
	}
	if len(goTrace) != len(rustTrace) {
		t.Fatalf("reaction SSE lengths differ: Go %d Rust %d", len(goTrace), len(rustTrace))
	}
}
