//go:build darwin

package evals

import (
	"bufio"
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
	"github.com/MichaelKinsy/PiG/agent"
)

func TestRustServerOctetUnsavedToolResult(t *testing.T) {
	testRustServerOctetCrash(t, false)
}

func testRustServerOctetCrash(t *testing.T, ledger bool) {
	t.Helper()
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	const job, text = "x2k-user", "effect then crash" // Same admission as the Go X2 child.
	id := RunID(job, agentID)
	worker = absoluteOctetPath(t, worker)
	cutWorker := worker
	if !ledger {
		cutWorker = octetWireFence(t, worker, "tool_result")
	}
	var profile []byte
	var traces [2][]string
	var requests [2]string
	var outcomes [2]string
	const recovered = "The earlier tool outcome is not confirmed."
	for n, name := range []string{"go", "rust"} {
		if !t.Run(name, func(t *testing.T) {
			dir := absoluteOctetPath(t, t.TempDir())
			dbPath, marker := filepath.Join(dir, "db"), filepath.Join(dir, "effects")
			def := agentruntime.Definition{
				Agent: contract.Agent{ID: agentID, Name: "Polly", Model: evalModel}, Tools: []string{},
				ExtraTools: []agent.AgentTool{&fileEffect{path: marker}},
			}
			db, err := store.Open(t.Context(), dbPath)
			if err != nil {
				t.Fatal(err)
			}
			if err := db.Register(t.Context(), []contract.Agent{def.Agent}); err != nil {
				_ = db.Close()
				t.Fatal(err)
			}
			if err := db.Close(); err != nil {
				t.Fatal(err)
			}
			initial := StartEmulator([]Step{Fixed(nil, ToolReply(scriptedCall, "side_effect", map[string]any{}))})
			defer initial.Close()
			fence := filepath.Join(dir, "tool_result-withheld")
			firstClock := time.Now()
			var kill func()
			defer func() {
				if kill != nil {
					kill()
				}
			}()
			if n == 0 {
				t.Setenv("POLYMUX_OCTET_HOST", cutWorker)
				mode := "start"
				if ledger {
					mode = "effect-ledger"
					t.Setenv("POLYMUX_OCTET_EFFECT_LEDGER", "1")
				}
				child := startOctetChild(t, dir, initial.URL, mode, "")
				kill = func() {
					killGroup(t, child.Process.Pid)
					if raw, err := os.ReadFile(filepath.Join(dir, "worker.pid")); err == nil {
						if pid, err := strconv.Atoi(string(raw)); err == nil {
							killGroup(t, pid)
						}
					}
					if err := child.Wait(); err == nil {
						t.Error("Go fixture did not crash")
					}
				}
			} else {
				var base string
				base, kill = startRustAdmission(t, binary, cutWorker, dir, initial.URL, profile)
				postOctetText(t, base, contract.SendRequest{ID: job, Text: text, AttachmentIDs: []string{}}, http.StatusAccepted)
			}
			if ledger {
				waitFixtureCut(t, marker, func(data []byte) bool { return string(data) == "effect\n" })
			} else {
				waitOctetResultFence(t, fence)
			}
			kill()
			kill = nil

			checkToolMarker(t, marker)
			if err := initial.Done(); err != nil {
				t.Fatal(err)
			}
			if n == 0 {
				profile = octetEffectProfile(t, initial.Requests()[0], ledger, ledger)
			}
			db, err = store.Open(t.Context(), dbPath)
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			var cut contract.Run
			if ledger {
				cut = checkLedgerCut(t, db, id, job, false)
			} else {
				cut = checkUnsavedToolState(t, db, id, job, "running", 1, 2, true)
			}
			cursor := octetCursor(t, db)
			path, err := db.Session(t.Context(), agentID)
			if err != nil || path != "octet:"+filepath.Join(dir, "octet", "sess-1.jsonl") {
				t.Fatalf("crash transcript path %q (%v)", path, err)
			}
			before, _ := readToolCut(t, strings.TrimPrefix(path, "octet:"), false)
			var steps []Step
			if ledger {
				t.Log("killed with ledger started, marker written, tool still running, and no saved tool result")
			} else {
				t.Log("killed after marker and tool.done, with a tool call but no result in Octet's saved transcript")
				steps = []Step{Fixed(nil, TextReply(recovered))}
			}
			restarted := StartEmulator(steps)
			defer restarted.Close()
			var base string
			var stop func()
			if n == 0 {
				t.Setenv("POLYMUX_OCTET_HOST", worker)
				api, err := server.New(t.Context(), db, server.Config{
					DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def},
					Factory: newOctetFactory(dir, restarted.URL, evalModel), Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
				})
				if err != nil {
					t.Fatal(err)
				}
				web := httptest.NewServer(api)
				base, stop = web.URL, func() { web.Close(); api.Close() }
			} else {
				base, stop = startRustAdmission(t, binary, worker, dir, restarted.URL, profile)
			}
			defer stop()
			if ledger {
				trace := readOctetTurn(t, base, cursor, firstClock, "interrupted", &turnTiming{}, func() {})
				if replay := fetchOctetEvents(t, base, cursor, firstClock); !slices.Equal(trace, replay) {
					t.Fatal("interrupted ledger SSE and HTTP replay differ")
				}
				checkLedgerRestartEvents(t, trace)
				traces[n] = trace
				got := checkLedgerCut(t, db, id, job, true)
				if got.CreatedAt != cut.CreatedAt {
					t.Fatal("restart replaced original run")
				}
				checkToolMarker(t, marker)
				after, _ := readToolCut(t, strings.TrimPrefix(path, "octet:"), false)
				if !bytes.Equal(after, before) || restarted.Count() != 0 {
					t.Fatal("interrupted tool changed the transcript or reached the provider")
				}
				if err := restarted.Done(); err != nil {
					t.Fatal(err)
				}
				t.Logf("ledger unknown, job done, run/tool interrupted, %d SSE events, zero provider requests", len(trace))
				return
			}
			trace := readOctetTurn(t, base, cursor, firstClock, "completed", &turnTiming{}, func() {})
			if replay := fetchOctetEvents(t, base, cursor, firstClock); !slices.Equal(trace, replay) {
				t.Fatal("crash recovery SSE and HTTP replay differ")
			}
			traces[n] = trace
			got := checkUnsavedToolState(t, db, id, job, "done", 2, 1, false)
			if got.CreatedAt != cut.CreatedAt || got.Error != nil || got.Outcome == nil || *got.Outcome != "reply" {
				t.Fatalf("wrong recovered run: %+v", got)
			}
			reply, err := db.Message(t.Context(), "reply:"+id)
			if err != nil || store.Text(reply) != recovered {
				t.Fatalf("unexpected recovered reply: %+v (%v)", reply, err)
			}
			checkToolMarker(t, marker)
			after, savedOutcome := readToolCut(t, strings.TrimPrefix(path, "octet:"), true)
			if !bytes.HasPrefix(after, before) {
				t.Fatal("restart changed the original saved tool call")
			}
			if err := restarted.Done(); err != nil || restarted.Count() != 1 {
				t.Fatalf("restart provider calls: count=%d (%v)", restarted.Count(), err)
			}
			req := restarted.Requests()[0]
			result, ok := toolMessage(req, scriptedCall)
			outcome := contentText(result.Content)
			if !ok || outcome != savedOutcome || !strings.Contains(outcome, "indeterminate after restart") ||
				len(req.Messages) != 4 || req.Messages[1].Role != "user" || req.Messages[2].Role != "assistant" {
				t.Fatalf("unexpected restart provider history: %s", req.raw)
			}
			checkToolRestartEvents(t, trace)
			initialReq := initial.Requests()[0]
			initialClock := normalizeUserClock(t, initialReq, 1, []string{text})
			if clock := normalizeUserClock(t, req, 1, []string{text}); clock != initialClock ||
				!bytes.Equal(req.Messages[1].Content, initialReq.Messages[1].Content) {
				t.Fatal("restart changed the original provider input")
			}
			requests[n], outcomes[n] = string(req.raw), outcome
			t.Logf("recovered job done; run=%s attempt=%d, %d SSE events, model received %q", got.Status, got.Attempt, len(trace), outcome)
		}) {
			return
		}
	}
	if requests[0] != requests[1] || outcomes[0] != outcomes[1] {
		t.Fatalf("recovered provider request differs: Go result %q, Rust result %q", outcomes[0], outcomes[1])
	}
	if !slices.Equal(traces[0], traces[1]) {
		for i := range min(len(traces[0]), len(traces[1])) {
			if traces[0][i] != traces[1][i] {
				t.Fatalf("restart SSE %d differs:\nGo %s\nRust %s", i+1, traces[0][i], traces[1][i])
			}
		}
		t.Fatal("restart SSE lengths differ")
	}
	t.Log("Go and Rust matched restart SSE and left the single effect marker untouched")
}

func checkLedgerCut(t *testing.T, db *store.Store, id, job string, restarted bool) contract.Run {
	t.Helper()
	state, runStatus, toolStatus, replyStatus, effectStatus := "running", "running", "running", "streaming", "started"
	if restarted {
		state, runStatus, toolStatus, replyStatus, effectStatus = "done", "interrupted", "interrupted", "error", "unknown"
	}
	checkEffectLedger(t, db, id, effectStatus)
	var got string
	if err := db.DB.QueryRow("SELECT state FROM jobs WHERE id=?", job).Scan(&got); err != nil || got != state {
		t.Fatalf("job state %q want %q (%v)", got, state, err)
	}
	run, err := db.Run(t.Context(), id)
	if err != nil || run.Status != runStatus || run.Attempt != 1 || len(run.Tools) != 1 ||
		run.Tools[0].ID != scriptedCall || run.Tools[0].Status != toolStatus ||
		!restarted && (run.ToolID == nil || *run.ToolID != scriptedCall) ||
		restarted && (run.ToolID != nil || run.Error == nil || run.Error.Code != "interrupted") {
		t.Fatalf("unexpected run at ledger %s: %+v (%v)", effectStatus, run, err)
	}
	reply, err := db.Message(t.Context(), "reply:"+id)
	if err != nil || reply.Status != replyStatus || len(reply.Parts) != 1 || reply.Parts[0].Kind != "tool" {
		t.Fatalf("unexpected reply: %+v (%v)", reply, err)
	}
	if got, ok := db.Submission(t.Context(), id); !ok || got != 2 {
		t.Fatalf("submission %d %v, want unchanged 2", got, ok)
	}
	var active bool
	if err := db.DB.QueryRow("SELECT json_extract(data,'$.active') FROM agents WHERE id=?", agentID).Scan(&active); err != nil || active == restarted {
		t.Fatalf("active=%v restarted=%v (%v)", active, restarted, err)
	}
	return run
}

func checkLedgerRestartEvents(t *testing.T, trace []string) {
	t.Helper()
	var kinds []string
	for _, data := range trace {
		var event contract.Event
		if err := json.Unmarshal([]byte(data), &event); err != nil {
			t.Fatal(err)
		}
		kinds = append(kinds, event.Type)
	}
	if !slices.Equal(kinds, []string{"message.error", "tool.done", "run.done"}) {
		t.Fatalf("unexpected ledger restart events: %v", kinds)
	}
}

func checkUnsavedToolState(t *testing.T, db *store.Store, id, job, state string, attempt, submission int64, active bool, names ...string) contract.Run {
	t.Helper()
	name := "side_effect"
	if len(names) > 0 {
		name = names[0]
	}
	deadline := time.Now().Add(3 * time.Second)
	for {
		var got string
		if err := db.DB.QueryRow("SELECT state FROM jobs WHERE id=?", job).Scan(&got); err != nil {
			t.Fatal(err)
		}
		if got == state {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("job state %q want %q", got, state)
		}
		time.Sleep(10 * time.Millisecond)
	}
	run, err := db.Run(t.Context(), id)
	wantRun, wantReply := "running", "streaming"
	if !active {
		wantRun, wantReply = "completed", "done"
	}
	if err != nil || run.Status != wantRun || run.Attempt != attempt || run.ToolID != nil ||
		len(run.Tools) != 1 || run.Tools[0].Name != name || run.Tools[0].ID != scriptedCall || run.Tools[0].Status != "completed" {
		t.Fatalf("unexpected tool run at %s: %+v (%v)", state, run, err)
	}
	reply, err := db.Message(t.Context(), "reply:"+id)
	if err != nil || reply.Status != wantReply || len(reply.Parts) == 0 || reply.Error != nil {
		t.Fatalf("unexpected reply at %s: %+v (%v)", state, reply, err)
	}
	if got, ok := db.Submission(t.Context(), id); !ok || got != submission {
		t.Fatalf("submission %d %v, want %d", got, ok, submission)
	}
	var present bool
	if err := db.DB.QueryRow("SELECT json_extract(data,'$.active') FROM agents WHERE id=?", agentID).Scan(&present); err != nil || present != active {
		t.Fatalf("presence %v want %v (%v)", present, active, err)
	}
	return run
}

func checkToolRestartEvents(t *testing.T, trace []string) {
	t.Helper()
	var kinds []string
	for _, raw := range trace {
		var event contract.Event
		if err := json.Unmarshal([]byte(raw), &event); err != nil {
			t.Fatal(err)
		}
		kind := event.Type
		if kind == "run.update" && event.Run != nil {
			kind += ":" + event.Run.Status
		}
		kinds = append(kinds, kind)
	}
	want := []string{"run.update:resuming", "run.update:running", "agent.presence", "message.start",
		"run.update:running", "message.delta", "message.done", "run.done", "agent.presence"}
	if !slices.Equal(kinds, want) {
		t.Fatalf("unexpected recovery events (including possible tool replay): %v", kinds)
	}
}

func readToolCut(t *testing.T, file string, finished bool, names ...string) ([]byte, string) {
	t.Helper()
	name := "side_effect"
	if len(names) > 0 {
		name = names[0]
	}
	data, err := os.ReadFile(file)
	if err != nil {
		t.Fatal(err)
	}
	type message struct {
		Content []struct {
			ToolCall *struct {
				ID, Name string
			}
			ToolResult *struct {
				CallID  string `json:"tool_call_id"`
				IsError bool   `json:"is_error"`
				Content []struct{ Text string }
			}
		}
	}
	calls, results := 0, 0
	var outcome strings.Builder
	scanner := bufio.NewScanner(bytes.NewReader(data))
	for scanner.Scan() {
		var entry struct {
			Value struct{ Assistant, User *message }
		}
		if err := json.Unmarshal(scanner.Bytes(), &entry); err != nil {
			t.Fatal(err)
		}
		for _, m := range []*message{entry.Value.Assistant, entry.Value.User} {
			if m == nil {
				continue
			}
			for _, part := range m.Content {
				if call := part.ToolCall; call != nil {
					calls++
					if call.ID != scriptedCall || call.Name != name {
						t.Fatalf("unexpected saved call: %+v", call)
					}
				}
				if result := part.ToolResult; result != nil {
					results++
					if result.CallID != scriptedCall || !result.IsError {
						t.Fatalf("unexpected saved result: %+v", result)
					}
					for _, block := range result.Content {
						outcome.WriteString(block.Text)
					}
				}
			}
		}
	}
	if err := scanner.Err(); err != nil {
		t.Fatal(err)
	}
	if calls != 1 || !finished && results != 0 || finished && results != 1 {
		t.Fatalf("unexpected transcript at finished=%v: %d calls, %d results", finished, calls, results)
	}
	return data, outcome.String()
}

func absoluteOctetPath(t *testing.T, path string) string {
	t.Helper()
	abs, err := filepath.Abs(path)
	if err != nil {
		t.Fatal(err)
	}
	real, err := filepath.EvalSymlinks(abs)
	if err != nil {
		t.Fatal(err)
	}
	return real
}

func waitOctetResultFence(t *testing.T, path string) {
	t.Helper()
	waitFixtureCut(t, path, func(data []byte) bool {
		var m struct {
			CallID  string `json:"call_id"`
			Content string
			IsError bool `json:"is_error"`
		}
		return json.Unmarshal(data, &m) == nil && m.CallID == scriptedCall && m.Content == "effect-ok" && !m.IsError
	})
}

func waitFixtureCut(t *testing.T, path string, ready func([]byte) bool) {
	t.Helper()
	deadline := time.Now().Add(6 * time.Second)
	for time.Now().Before(deadline) {
		if data, err := os.ReadFile(path); err == nil && ready(data) {
			return
		}
		time.Sleep(15 * time.Millisecond)
	}
	t.Fatalf("host did not reach crash fence %s", filepath.Base(path))
}

func octetWireFence(t *testing.T, worker, frame string) string {
	t.Helper()
	quote := func(s string) string { return "'" + strings.ReplaceAll(s, "'", "'\\''") + "'" }
	binary := absoluteOctetPath(t, os.Args[0])
	file := filepath.Join(t.TempDir(), "octet-wire-fence")
	script := "#!/bin/sh\nexec " + quote(binary) + " -test.run='^TestOctetWireFenceChild$' -- octet-wire-fence " + quote(worker) + " " + quote(frame) + "\n"
	if err := os.WriteFile(file, []byte(script), 0700); err != nil {
		t.Fatal(err)
	}
	return file
}

// TestOctetWireFenceChild withholds one host frame until the test kills or releases it.
func TestOctetWireFenceChild(t *testing.T) {
	args := os.Args
	if len(args) < 4 || args[len(args)-3] != "octet-wire-fence" {
		t.Skip("subprocess only")
	}
	frame := args[len(args)-1]
	if frame != "tool_result" && frame != "steer_commit" && frame != "steer_ready" {
		t.Fatal("unknown fixture fence")
	}
	cmd := exec.Command(args[len(args)-2])
	cmd.Stdout, cmd.Stderr = os.Stdout, os.Stderr
	var output io.ReadCloser
	var outputDone chan error
	if frame == "steer_ready" {
		cmd.Stdout = nil
		var err error
		output, err = cmd.StdoutPipe()
		if err != nil {
			t.Fatal(err)
		}
		outputDone = make(chan error, 1)
		frame = "steer_commit" // Fence both sides of the exchange.
	}
	input, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() { _ = cmd.Process.Kill(); _ = cmd.Wait() }()
	if outputDone != nil {
		go func() { outputDone <- relaySteerReady(output) }()
	}
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 4096), 1<<20)
	for scanner.Scan() {
		line := append(bytes.Clone(scanner.Bytes()), '\n')
		var head struct{ Type string }
		if err := json.Unmarshal(line, &head); err != nil {
			t.Fatal(err)
		}
		if head.Type == frame {
			if err := os.WriteFile("../"+frame+"-withheld", line, 0600); err != nil {
				t.Fatal(err)
			}
			if frame == "tool_result" {
				// Leave stdin open; the parent kills this entire process group.
				_ = cmd.Wait()
				t.Fatal("Octet exited while its result was withheld")
			}
			waitFixtureCut(t, "../steer_commit-release", func(data []byte) bool { return string(data) == "release" })
			frame = "" // Only intercept once.
		}
		if _, err := input.Write(line); err != nil {
			t.Fatal(err)
		}
	}
	_ = input.Close()
	if frame != "" || scanner.Err() != nil {
		t.Fatalf("host closed before fixture completed: %v", scanner.Err())
	}
	if outputDone != nil {
		if err := <-outputDone; err != nil {
			t.Fatal(err)
		}
	}
	if err := cmd.Wait(); err != nil {
		t.Fatal(err)
	}
	os.Exit(0) // Keep the Go test runner's PASS line off the worker wire.
}

func relaySteerReady(out io.Reader) error {
	scanner := bufio.NewScanner(out)
	scanner.Buffer(make([]byte, 4096), 1<<20)
	for scanner.Scan() {
		line := append(bytes.Clone(scanner.Bytes()), '\n')
		var head struct{ Type string }
		if err := json.Unmarshal(line, &head); err != nil {
			return err
		}
		if head.Type == "steer_ready" {
			if err := os.WriteFile("../steer_ready-withheld", line, 0600); err != nil {
				return err
			}
			deadline := time.Now().Add(6 * time.Second)
			for {
				if data, err := os.ReadFile("../steer_ready-release"); err == nil && string(data) == "release" {
					break
				}
				if time.Now().After(deadline) {
					return fmt.Errorf("host did not release steer_ready")
				}
				time.Sleep(15 * time.Millisecond)
			}
		}
		if _, err := os.Stdout.Write(line); err != nil {
			return err
		}
	}
	return scanner.Err()
}
