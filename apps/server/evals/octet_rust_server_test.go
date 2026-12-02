//go:build darwin

package evals

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
	"github.com/MichaelKinsy/PiG/agent"
)

func TestRustServerOctetRestart(t *testing.T) {
	testRustServerOctetRestart(t, "")
}

func TestRustServerOctetFailures(t *testing.T) {
	for _, mode := range []string{"handshake", "timeout"} {
		t.Run(mode, func(t *testing.T) { testRustServerOctetRestart(t, mode) })
	}
}

func testRustServerOctetRestart(t *testing.T, mode string) {
	t.Helper()
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	crashed := t.TempDir()
	holding, release := make(chan struct{}), make(chan struct{})
	seed := StartEmulator([]Step{
		Fixed(nil, ToolReply("recovery-call", "side_effect", map[string]any{})),
		Fixed(checkRecoveredRequest, HoldReply("", release, func() { close(holding) }, nil)),
	})
	defer seed.Close()
	defer close(release)
	child := startOctetChild(t, crashed, seed.URL, "start", "")
	defer func() {
		if child.ProcessState == nil {
			_ = child.Process.Kill()
			_ = child.Wait()
		}
	}()
	select {
	case <-holding:
	case <-time.After(15 * time.Second):
		log, _ := os.ReadFile(filepath.Join(crashed, "child-start.log"))
		t.Fatalf("did not reach saved tool before kill: %s", log)
	}
	pid := waitPID(t, filepath.Join(crashed, "worker.pid"))
	killGroup(t, child.Process.Pid)
	killGroup(t, pid)
	if err := child.Wait(); err == nil {
		t.Fatal("fixture server did not crash")
	}
	if err := seed.Done(); err != nil {
		t.Fatal(err)
	}
	profile := requestProfile(t, seed.Requests()[1])
	const silence = 1200 * time.Millisecond
	chunks := []string{"First", " then second", " then third", " then silence"}
	wantRun, wantReply, wantText, wantCode, wantSubmission := "completed", "done", "Recovered reply <&>", "", int64(1)
	switch mode {
	case "handshake":
		worker = filepath.Join(t.TempDir(), "no-hello")
		if err := os.WriteFile(worker, []byte("#!/bin/sh\nread -r hello\nexit 0\n"), 0700); err != nil {
			t.Fatal(err)
		}
		wantRun, wantReply, wantText, wantCode, wantSubmission = "failed", "error", "", "provider", 73
	case "timeout":
		var fields map[string]json.RawMessage
		if err := json.Unmarshal(profile, &fields); err != nil {
			t.Fatal(err)
		}
		fields["timeout_ms"] = json.RawMessage(fmt.Sprint(silence.Milliseconds()))
		profile, _ = json.Marshal(fields)
		wantRun, wantReply, wantText, wantCode = "failed", "error", strings.Join(chunks, ""), "timeout"
	}
	var traces [2][]string
	var requests [2]*ChatRequest
	for n, name := range []string{"go", "rust"} {
		t.Run(name, func(t *testing.T) {
			dir, db, cursor := cloneOctetCrash(t, crashed)
			defer db.Close()
			id := RunID("x2k-user", agentID)
			if err := db.SaveSubmission(t.Context(), id, 73); err != nil {
				t.Fatal(err)
			}
			asked, emit := make(chan struct{}), make(chan struct{})
			lastFlush, providerClosed := make(chan time.Time, 1), make(chan time.Time, 1)
			steps := []Step{{
				Expect: checkRecoveredRequest,
				Response: func(*ChatRequest) Response {
					close(asked)
					<-emit
					return TextReply("Recovered reply <&>")
				},
			}}
			switch mode {
			case "handshake":
				steps = nil
			case "timeout":
				hold := HoldReply("", emit, func() { close(asked) }, nil)
				hold.OnFlushed = func() { lastFlush <- time.Now() }
				hold.OnCancel = func() { providerClosed <- time.Now() }
				hold.Chunks, hold.ChunkInterval = chunks, silence/2
				steps[0] = Fixed(checkRecoveredRequest, hold)
			}
			provider := StartEmulator(steps)
			defer provider.Close()
			released := false
			releaseProvider := func() {
				if !released {
					close(emit)
					released = true
				}
			}
			defer releaseProvider()
			start := time.Now()
			var base string
			if name == "go" {
				t.Setenv("POLYMUX_OCTET_HOST", worker)
				factory := newOctetFactory(dir, provider.URL, evalModel)
				var limit time.Duration
				if mode == "timeout" {
					limit = silence
				}
				api, err := server.New(t.Context(), db, server.Config{
					DataDir: dir, Model: evalModel,
					Definitions: []agentruntime.Definition{{
						Agent: contract.Agent{ID: agentID, Name: "Polly", Model: evalModel},
						Tools: []string{}, ExtraTools: []agent.AgentTool{&fileEffect{path: filepath.Join(dir, "effects")}},
					}},
					Factory: factory, TurnSilence: limit, Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
				})
				if err != nil {
					t.Fatal(err)
				}
				web := httptest.NewServer(api)
				defer func() {
					releaseProvider()
					web.Close()
					api.Close()
				}()
				base = web.URL
			} else {
				configuration := filepath.Join(dir, "runtime-profile.json")
				if err := os.WriteFile(configuration, profile, 0600); err != nil {
					t.Fatal(err)
				}
				cmd := exec.CommandContext(t.Context(), binary, "--fixture", filepath.Join(dir, "db"), agentID,
					"--octet", worker, provider.URL, evalModel, configuration)
				cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
				cmd.Stderr = os.Stderr
				out, err := cmd.StdoutPipe()
				if err != nil {
					t.Fatal(err)
				}
				if err := cmd.Start(); err != nil {
					t.Fatal(err)
				}
				defer func() { killGroup(t, cmd.Process.Pid); _ = cmd.Wait() }()
				ready := make(chan string, 1)
				go func() {
					line, _ := bufio.NewReader(out).ReadString('\n')
					ready <- line
				}()
				var startup struct{ Address, Job string }
				select {
				case line := <-ready:
					if err := json.Unmarshal([]byte(line), &startup); err != nil || startup.Job != "x2k-user" {
						t.Fatalf("Rust startup: %q %v", line, err)
					}
				case <-time.After(5 * time.Second):
					t.Fatal("Rust did not claim recovered job")
				}
				base = "http://" + startup.Address
			}
			if mode != "handshake" {
				select {
				case <-asked:
				case <-time.After(6 * time.Second):
					t.Fatalf("%s did not issue the resumed provider request: %v", name, provider.Failures())
				}
			}
			var stream turnTiming
			traces[n] = readOctetTurn(t, base, cursor, start, wantRun, &stream, func() {
				if mode == "" {
					releaseProvider()
				}
			})
			if mode == "timeout" {
				span, quiet := stream.last.Sub(stream.first), stream.failed.Sub(stream.last)
				if !slices.Equal(stream.deltas, chunks) || span <= silence ||
					quiet < silence-100*time.Millisecond || quiet > silence+time.Second {
					t.Fatalf("watchdog: deltas=%q stream=%v quiet=%v, limit=%v", stream.deltas, span, quiet, silence)
				}
				var closed, flushed time.Time
				select {
				case closed = <-providerClosed:
				case <-time.After(3 * time.Second):
					t.Fatal("timed-out worker left provider connection open")
				}
				select {
				case flushed = <-lastFlush:
				default:
					t.Fatal("provider disconnected before its final chunk went out")
				}
				providerQuiet := closed.Sub(flushed)
				if providerQuiet < silence-100*time.Millisecond || providerQuiet > silence+time.Second {
					t.Fatalf("provider disconnected after %v quiet, limit=%v", providerQuiet, silence)
				}
				t.Logf("watchdog: %d deltas over %v, then SSE failure after %v and provider disconnect after %v (limit %v)",
					len(stream.deltas), span, quiet, providerQuiet, silence)
			}
			ctx, cancel := context.WithTimeout(t.Context(), 4*time.Second)
			defer cancel()
			for {
				var state string
				if err := db.DB.QueryRowContext(ctx, `SELECT state FROM jobs WHERE id='x2k-user'`).Scan(&state); err != nil {
					t.Fatal(err)
				}
				if state == "done" {
					break
				}
				select {
				case <-ctx.Done():
					t.Fatal("recovered job did not finish")
				case <-time.After(10 * time.Millisecond):
				}
			}
			run, err := db.Run(ctx, id)
			if err != nil || run.Status != wantRun || run.Attempt != 2 ||
				len(run.Tools) == 0 || run.Tools[0].Status != "completed" {
				t.Fatalf("recovered run state: %+v %v", run, err)
			}
			if mode == "" && (run.Outcome == nil || *run.Outcome != "reply") ||
				mode != "" && (run.Error == nil || run.Error.Code != wantCode) {
				t.Fatalf("unexpected run outcome: %+v", run)
			}
			msg, err := db.Message(ctx, "reply:"+id)
			if err != nil || msg.Status != wantReply || store.Text(msg) != wantText ||
				mode != "" && (msg.Error == nil || msg.Error.Code != wantCode || msg.Error.Detail != "") {
				t.Fatalf("recovered reply: %+v %v", msg, err)
			}
			if got, ok := db.Submission(ctx, id); !ok || got != wantSubmission {
				t.Fatalf("recovered submission = %d %v", got, ok)
			}
			var active bool
			if err := db.DB.QueryRow(`SELECT json_extract(data,'$.active') FROM agents WHERE id=?`, agentID).Scan(&active); err != nil || active {
				t.Fatalf("agent left active: %v %v", active, err)
			}
			effects, err := os.ReadFile(filepath.Join(dir, "effects"))
			if err != nil || string(effects) != "effect\n" {
				t.Fatalf("saved effect was replayed: %q %v", effects, err)
			}
			if err := provider.Done(); err != nil {
				t.Fatal(err)
			}
			if replay := fetchOctetEvents(t, base, cursor, start); !slices.Equal(replay, traces[n]) {
				t.Fatalf("live SSE differs from HTTP event replay: %v", replay)
			}
			if mode != "handshake" {
				requests[n] = provider.Requests()[0]
			}
			t.Logf("%s: job done, run=%s, reply=%s, agent idle, submission=%d, %d SSE events, %d provider requests",
				name, run.Status, msg.Status, wantSubmission, len(traces[n]), len(provider.Requests()))
		})
	}
	if t.Failed() {
		return
	}
	if !slices.Equal(traces[0], traces[1]) {
		for i := range min(len(traces[0]), len(traces[1])) {
			if traces[0][i] != traces[1][i] {
				t.Fatalf("SSE event %d differs:\nGo %s\nRust %s", i, traces[0][i], traces[1][i])
			}
		}
		t.Fatalf("SSE lengths Go=%d Rust=%d", len(traces[0]), len(traces[1]))
	}
	if mode == "handshake" {
		t.Log("Go and Rust matched every SSE payload and preserved the pre-handshake submission")
		return
	}
	left, _ := json.Marshal(requests[0].Messages)
	right, _ := json.Marshal(requests[1].Messages)
	if string(left) != string(right) {
		t.Fatalf("provider transcript messages differ:\nGo %s\nRust %s", left, right)
	}
	var goTools, rustTools any
	if err := json.Unmarshal(requests[0].Tools, &goTools); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(requests[1].Tools, &rustTools); err != nil || !reflect.DeepEqual(goTools, rustTools) {
		t.Fatalf("provider tool declarations differ: %v", err)
	}
	t.Log("Go and Rust matched all resumed SSE payloads, ordered provider messages, and tool declarations")
}

func checkRecoveredRequest(req *ChatRequest) error {
	users := 0
	for _, m := range req.Messages {
		if m.Role == "user" {
			users++
		}
	}
	if users != 1 || !hasToolResult(req, "recovery-call", "effect-ok") {
		return fmt.Errorf("expected one original user turn and its saved tool result")
	}
	return nil
}

func requestProfile(t *testing.T, req *ChatRequest) []byte {
	t.Helper()
	var prompt string
	for _, m := range req.Messages {
		if m.Role == "system" {
			if err := json.Unmarshal(m.Content, &prompt); err != nil {
				t.Fatal(err)
			}
			break
		}
	}
	var tools []struct{ Function json.RawMessage }
	if err := json.Unmarshal(req.Tools, &tools); err != nil {
		t.Fatal(err)
	}
	functions := make([]json.RawMessage, 0, len(tools))
	for _, item := range tools {
		functions = append(functions, item.Function)
	}
	profile, err := json.Marshal(map[string]any{"system_prompt": prompt, "tools": functions})
	if err != nil {
		t.Fatal(err)
	}
	return profile
}

func cloneOctetCrash(t *testing.T, source string) (string, *store.Store, int64) {
	t.Helper()
	dir := t.TempDir()
	for _, file := range []string{"db", "db-wal", "effects"} {
		data, err := os.ReadFile(filepath.Join(source, file))
		if err != nil || len(data) == 0 {
			t.Fatalf("crash artifact %s: %v", file, err)
		}
		if err := os.WriteFile(filepath.Join(dir, file), data, 0600); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.CopyFS(filepath.Join(dir, "octet"), os.DirFS(filepath.Join(source, "octet"))); err != nil {
		t.Fatal(err)
	}
	db, err := store.Open(t.Context(), filepath.Join(dir, "db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	old, err := db.Session(t.Context(), agentID)
	if err != nil || !strings.HasPrefix(old, "octet:") {
		t.Fatalf("saved Octet session: %q %v", old, err)
	}
	if err := db.SaveSession(t.Context(), agentID, "octet:"+filepath.Join(dir, "octet", filepath.Base(old))); err != nil {
		t.Fatal(err)
	}
	var cursor int64
	if err := db.DB.QueryRow(`SELECT last_seq FROM threads WHERE id=?`, agentID).Scan(&cursor); err != nil {
		t.Fatal(err)
	}
	return dir, db, cursor
}

var resumeClock = regexp.MustCompile(`"(?:createdAt|updatedAt|finishedAt|startedAt)":"([^"]+)"`)

type turnTiming struct {
	deltas              []string
	first, last, failed time.Time
}

func readOctetTurn(t *testing.T, base string, cursor int64, start time.Time, status string, timing *turnTiming, release func()) []string {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 6*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, fmt.Sprintf("%s/threads/%s/stream?after=%d", base, agentID, cursor), nil)
	if err != nil {
		t.Fatal(err)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != 200 || resp.Header.Get("Content-Type") != "text/event-stream" {
		body, _ := io.ReadAll(resp.Body)
		t.Fatalf("SSE %s %s", resp.Status, body)
	}
	release()
	scanner := bufio.NewScanner(resp.Body)
	var trace []string
	var ended bool
	var frameID, frameKind string
	for scanner.Scan() {
		line := scanner.Text()
		if strings.HasPrefix(line, "id: ") {
			frameID = strings.TrimPrefix(line, "id: ")
		}
		if strings.HasPrefix(line, "event: ") {
			frameKind = strings.TrimPrefix(line, "event: ")
		}
		if !strings.HasPrefix(line, "data: ") {
			continue
		}
		body := strings.TrimPrefix(line, "data: ")
		var event contract.Event
		if err := json.Unmarshal([]byte(body), &event); err != nil || event.Seq != cursor+1 ||
			frameID != fmt.Sprint(event.Seq) || frameKind != event.Type {
			t.Fatalf("SSE event after %d: %s %v", cursor, body, err)
		}
		cursor = event.Seq
		trace = append(trace, normalizeOctetEvent(t, body, start))
		switch event.Type {
		case "message.delta":
			if event.Text == nil {
				t.Fatal("message.delta missing text")
			}
			timing.last = time.Now()
			if timing.first.IsZero() {
				timing.first = timing.last
			}
			timing.deltas = append(timing.deltas, *event.Text)
		case "message.error":
			timing.failed = time.Now()
		}
		if event.Type == "run.done" {
			ended = event.Run != nil && event.Run.Status == status
		}
		if ended && event.Type == "agent.presence" && event.Active != nil && !*event.Active {
			return trace
		}
	}
	t.Fatalf("SSE ended before %s run and idle presence: %v, events %v", status, scanner.Err(), trace)
	return nil
}

func fetchOctetEvents(t *testing.T, base string, cursor int64, start time.Time) []string {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 4*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, fmt.Sprintf("%s/threads/%s/events?after=%d", base, agentID, cursor), nil)
	if err != nil {
		t.Fatal(err)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	var raw []json.RawMessage
	if err := json.NewDecoder(resp.Body).Decode(&raw); err != nil || resp.StatusCode != 200 {
		t.Fatalf("event replay: %s %v", resp.Status, err)
	}
	events := make([]string, len(raw))
	for i, event := range raw {
		events[i] = normalizeOctetEvent(t, string(event), start)
	}
	return events
}

func normalizeOctetEvent(t *testing.T, body string, start time.Time) string {
	t.Helper()
	return resumeClock.ReplaceAllStringFunc(body, func(field string) string {
		loc := resumeClock.FindStringSubmatchIndex(field)
		stamp, err := time.Parse(time.RFC3339Nano, field[loc[2]:loc[3]])
		if err != nil {
			t.Fatalf("invalid timestamp: %s", field)
		}
		if stamp.Before(start) {
			return field
		}
		return field[:loc[2]] + "<clock>" + field[loc[3]:]
	})
}
