//go:build darwin

package evals

import (
	"bufio"
	"bytes"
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
	testRustServerOctetTurn(t, "", nil)
}

func TestRustServerOctetFresh(t *testing.T) {
	testRustServerOctetTurn(t, "fresh", nil)
}

type octetHistory struct {
	dirs      [2]string
	clocks    [2]string
	firstUser [2]json.RawMessage
	profile   []byte
}

func TestRustServerOctetSecond(t *testing.T) {
	if os.Getenv("POLYMUX_RUST_SERVER") == "" || os.Getenv("POLYMUX_OCTET_HOST") == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	history := &octetHistory{dirs: [2]string{t.TempDir(), t.TempDir()}}
	if t.Run("first", func(t *testing.T) { testRustServerOctetTurn(t, "fresh", history) }) {
		t.Run("second", func(t *testing.T) { testRustServerOctetTurn(t, "second", history) })
	}
}

func TestRustServerOctetFailures(t *testing.T) {
	for _, mode := range []string{"handshake", "timeout"} {
		t.Run(mode, func(t *testing.T) { testRustServerOctetTurn(t, mode, nil) })
	}
}

func testRustServerOctetTurn(t *testing.T, mode string, history *octetHistory) {
	t.Helper()
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	job := "x2k-user"
	source := t.TempDir()
	var profile []byte
	ordinary := mode == "fresh" || mode == "second"
	switch mode {
	case "fresh":
		job = firstJob
		seedFreshOctet(t, source, job)
	case "second":
		job, profile = "second-user", history.profile
	default:
		profile = seedCrashedOctet(t, source)
	}
	const silence = 1200 * time.Millisecond
	chunks := []string{"First", " then second", " then third", " then silence"}
	wantRun, wantReply, wantText, wantCode, wantSubmission := "completed", "done", "Recovered reply <&>", "", int64(1)
	wantAttempt, success := int64(2), mode == "" || ordinary
	switch mode {
	case "fresh":
		wantText, wantAttempt, wantSubmission = firstReply, 1, 2
	case "second":
		wantText, wantAttempt, wantSubmission = secondReply, 1, 1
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
			dir := ""
			if history != nil {
				dir = history.dirs[n]
			}
			var db *store.Store
			var cursor int64
			var before []byte
			var traceStart time.Time
			if mode == "second" {
				var err error
				dir, err = filepath.EvalSymlinks(dir)
				if err != nil {
					t.Fatal(err)
				}
				db, err = store.Open(t.Context(), filepath.Join(dir, "db"))
				if err != nil {
					t.Fatal(err)
				}
				t.Cleanup(func() { _ = db.Close() })
				before = checkOctetTranscript(t, db, dir, 1, freshInput, freshTail)
				traceStart = time.Now() // The two second admissions have independent clocks.
				queueOctetText(t, db, job, secondInput)
				cursor = octetCursor(t, db)
			} else {
				dir, db, cursor = cloneOctetFixture(t, source, dir, mode == "fresh")
			}
			defer db.Close()
			id := RunID(job, agentID)
			if !ordinary {
				if err := db.SaveSubmission(t.Context(), id, 73); err != nil {
					t.Fatal(err)
				}
			}
			asked, emit := make(chan struct{}), make(chan struct{})
			lastFlush, providerClosed := make(chan time.Time, 1), make(chan time.Time, 1)
			steps := []Step{{
				Expect: checkRecoveredRequest,
				Response: func(*ChatRequest) Response {
					close(asked)
					<-emit
					return TextReply(wantText)
				},
			}}
			if ordinary {
				steps[0].Expect = nil // Verify and normalize the captured request after settlement.
			}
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
			if traceStart.IsZero() {
				traceStart = start
			}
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
					if err := json.Unmarshal([]byte(line), &startup); err != nil || startup.Job != job {
						t.Fatalf("Rust startup: %q %v", line, err)
					}
				case <-time.After(5 * time.Second):
					t.Fatal("Rust did not claim the fixture job")
				}
				base = "http://" + startup.Address
			}
			if mode != "handshake" {
				select {
				case <-asked:
				case <-time.After(6 * time.Second):
					t.Fatalf("%s did not issue the provider request: %v", name, provider.Failures())
				}
			}
			var stream turnTiming
			traces[n] = readOctetTurn(t, base, cursor, traceStart, wantRun, &stream, func() {
				if success {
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
				if err := db.DB.QueryRowContext(ctx, `SELECT state FROM jobs WHERE id=?`, job).Scan(&state); err != nil {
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
			if err != nil || run.Status != wantRun || run.Attempt != wantAttempt ||
				!ordinary && (len(run.Tools) == 0 || run.Tools[0].Status != "completed") ||
				ordinary && len(run.Tools) != 0 {
				t.Fatalf("recovered run state: %+v %v", run, err)
			}
			if success && (run.Outcome == nil || *run.Outcome != "reply") ||
				!success && (run.Error == nil || run.Error.Code != wantCode) {
				t.Fatalf("unexpected run outcome: %+v", run)
			}
			msg, err := db.Message(ctx, "reply:"+id)
			if err != nil || msg.Status != wantReply || store.Text(msg) != wantText ||
				!success && (msg.Error == nil || msg.Error.Code != wantCode || msg.Error.Detail != "") {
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
			if ordinary && !os.IsNotExist(err) {
				t.Fatalf("ordinary text turn ran a tool: %q %v", effects, err)
			}
			if !ordinary && (err != nil || string(effects) != "effect\n") {
				t.Fatalf("saved effect was replayed: %q %v", effects, err)
			}
			if err := provider.Done(); err != nil {
				t.Fatal(err)
			}
			if replay := fetchOctetEvents(t, base, cursor, traceStart); !slices.Equal(replay, traces[n]) {
				t.Fatalf("live SSE differs from HTTP event replay: %v", replay)
			}
			if mode != "handshake" {
				requests[n] = provider.Requests()[0]
			}
			if mode == "fresh" {
				checkOctetTranscript(t, db, dir, 1, freshInput, freshTail)
				if n == 0 {
					profile = requestProfile(t, requests[n])
					if history != nil {
						history.profile = profile
					}
				}
				clock := normalizeDirectRequest(t, requests[n], start, "", freshInput, freshTail)
				if history != nil {
					history.clocks[n] = clock
					history.firstUser[n] = requests[n].Messages[1].Content
				}
			} else if mode == "second" {
				after := checkOctetTranscript(t, db, dir, 2, freshInput, freshTail)
				if !bytes.HasPrefix(after, before) {
					t.Fatal("original session records changed while appending the second turn")
				}
				normalizeDirectRequest(t, requests[n], start, history.clocks[n], freshInput, freshTail)
				if !bytes.Equal(requests[n].Messages[1].Content, history.firstUser[n]) {
					t.Fatal("the first user message changed in provider history")
				}
				oldID := RunID(firstJob, agentID)
				old, err := db.Message(ctx, "reply:"+oldID)
				if err != nil || old.Status != "done" || store.Text(old) != firstReply {
					t.Fatalf("first reply changed: %+v %v", old, err)
				}
				if got, ok := db.Submission(ctx, oldID); !ok || got != 2 {
					t.Fatalf("first submission changed: %d %v", got, ok)
				}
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
	// A resumed request carries Go's per-request reminder in Rust too (TestRustServeFreshContext
	// compares it with the real Go runtime); this Go fixture runtime ignores WithFresh.
	right = stripVoiceReminder(right)
	if string(left) != string(right) {
		t.Fatalf("provider transcript messages differ:\nGo %s\nRust %s", left, right)
	}
	if requests[0].Model != evalModel || requests[1].Model != evalModel || !requests[0].Stream || !requests[1].Stream {
		t.Fatal("expected both provider requests to stream the configured model")
	}
	var goTools, rustTools any
	if err := json.Unmarshal(requests[0].Tools, &goTools); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(requests[1].Tools, &rustTools); err != nil || !reflect.DeepEqual(goTools, rustTools) {
		t.Fatalf("provider tool declarations differ: %v", err)
	}
	if ordinary && string(requests[0].raw) != string(requests[1].raw) {
		t.Fatal("provider request bodies differ after normalizing the clocks")
	}
	t.Log("Go and Rust matched all SSE payloads, ordered provider messages, and tool declarations")
}

func seedCrashedOctet(t *testing.T, dir string) []byte {
	t.Helper()
	holding, release := make(chan struct{}), make(chan struct{})
	seed := StartEmulator([]Step{
		Fixed(nil, ToolReply("recovery-call", "side_effect", map[string]any{})),
		Fixed(checkRecoveredRequest, HoldReply("", release, func() { close(holding) }, nil)),
	})
	defer seed.Close()
	defer close(release)
	child := startOctetChild(t, dir, seed.URL, "start", "")
	defer func() {
		if child.ProcessState == nil {
			_ = child.Process.Kill()
			_ = child.Wait()
		}
	}()
	select {
	case <-holding:
	case <-time.After(15 * time.Second):
		log, _ := os.ReadFile(filepath.Join(dir, "child-start.log"))
		t.Fatalf("did not reach saved tool before kill: %s", log)
	}
	pid := waitPID(t, filepath.Join(dir, "worker.pid"))
	killGroup(t, child.Process.Pid)
	killGroup(t, pid)
	if err := child.Wait(); err == nil {
		t.Fatal("fixture server did not crash")
	}
	if err := seed.Done(); err != nil {
		t.Fatal(err)
	}
	return requestProfile(t, seed.Requests()[1])
}

const (
	firstJob    = "fresh-user"
	freshInput  = "Fresh user text"
	freshTail   = "Another input part"
	firstReply  = "Fresh reply <&>"
	secondInput = "Second user text"
	secondReply = "Second reply <&>"
)

func seedFreshOctet(t *testing.T, dir, id string) {
	t.Helper()
	ctx := t.Context()
	db, err := store.Open(ctx, filepath.Join(dir, "db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if err := db.Register(ctx, []contract.Agent{{ID: agentID, Name: "Polly", Model: evalModel}}); err != nil {
		t.Fatal(err)
	}
	queueOctetText(t, db, id, freshInput, freshTail)
}

func queueOctetText(t *testing.T, db *store.Store, id string, text ...string) {
	t.Helper()
	parts := make([]contract.Part, 0, len(text))
	for _, part := range text {
		parts = append(parts, contract.Part{Kind: contract.PartKindText, Text: &part})
	}
	_, created, err := db.Send(t.Context(), agentID, contract.SendRequest{ID: id, Text: strings.Join(text, "\n"), AttachmentIDs: []string{}}, parts, agentID)
	if err != nil || !created {
		t.Fatalf("queue fixture message: created=%v %v", created, err)
	}
}

// voiceReminder is Go's memory.go voiceReminder. Go adds it to each model request through
// WithFresh and never stores it; Rust sends it as the worker's per-request fresh text and
// never stores it either. The Go fixture runtime ignores WithFresh, so the comparison drops
// the part from Rust's request, and the stored transcript must never hold it.
const voiceReminder = "Reminder: the user sees only what you send with send_to_user, never plain text. Call it now for your reply, once per short message. End the turn with NO_RESPONSE only once the work is done."

// The part is a text object whose keys appear in either order: Go's marshalled form sorts them, Octet writes the type first.
var voiceReminderPart = regexp.MustCompile(`(?:\{"text":"` + regexp.QuoteMeta(voiceReminder) + `","type":"text"\}|\{"type":"text","text":"` + regexp.QuoteMeta(voiceReminder) + `"\}),|,(?:\{"text":"` + regexp.QuoteMeta(voiceReminder) + `","type":"text"\}|\{"type":"text","text":"` + regexp.QuoteMeta(voiceReminder) + `"\})`)

func stripVoiceReminder(raw json.RawMessage) json.RawMessage {
	return json.RawMessage(voiceReminderPart.ReplaceAllString(string(raw), ""))
}

var octetClock = regexp.MustCompile(`Current UTC time: (\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ) \(([A-Za-z]+)\)`)

func normalizeDirectRequest(t *testing.T, req *ChatRequest, start time.Time, previousClock string, firstParts ...string) string {
	t.Helper()
	wantRoles := []string{"system", "user"}
	if previousClock != "" {
		wantRoles = append(wantRoles, "assistant", "user")
	}
	roles := make([]string, len(req.Messages))
	for i, m := range req.Messages {
		roles[i] = m.Role
	}
	if !slices.Equal(roles, wantRoles) {
		t.Fatalf("provider history roles %v, want %v", roles, wantRoles)
	}
	clock := normalizeUserClock(t, req, 1, firstParts)
	if previousClock != "" {
		if clock != previousClock {
			t.Fatalf("first input clock changed: %q want %q", clock, previousClock)
		}
		var v string
		if err := json.Unmarshal(req.Messages[2].Content, &v); err != nil || v != firstReply {
			t.Fatalf("provider lost previous reply: %s (%v)", req.Messages[2].Content, err)
		}
		clock = normalizeUserClock(t, req, 3, []string{secondInput})
	}
	match := octetClock.FindStringSubmatch(clock)
	stamp, err := time.Parse(time.RFC3339, match[1])
	if err != nil || stamp.Before(start.Truncate(time.Second)) || stamp.After(time.Now()) ||
		stamp.Weekday().String() != match[2] {
		t.Fatalf("invalid current request clock: %q", clock)
	}
	return clock
}

func normalizeUserClock(t *testing.T, req *ChatRequest, index int, text []string) string {
	t.Helper()
	m := &req.Messages[index]
	// Only the latest user message carries the reminder; earlier turns never stored it.
	if n := bytes.Count(req.raw, []byte(voiceReminder)); n > 1 {
		t.Fatalf("request repeats the voicing reminder %d times: %s", n, req.raw)
	}
	m.Content = stripVoiceReminder(m.Content)
	req.raw = stripVoiceReminder(req.raw)
	var parts []struct{ Type, Text string }
	if err := json.Unmarshal(m.Content, &parts); err != nil || len(parts) != 3+len(text) || parts[0].Type != "text" {
		t.Fatalf("unexpected user input parts: %s (%v)", m.Content, err)
	}
	for i, want := range text {
		if parts[i+3].Type != "text" || parts[i+3].Text != want {
			t.Fatalf("input part %d: %+v, want %q", i, parts[i+3], want)
		}
	}
	clock := parts[0].Text
	if octetClock.FindString(clock) != clock || clock == "" {
		t.Fatalf("expected UTC clock in the first part: %s", m.Content)
	}
	m.Content = json.RawMessage(strings.Replace(string(m.Content), clock, "<clock>", 1))
	req.raw = json.RawMessage(strings.Replace(string(req.raw), clock, "<clock>", 1))
	return clock
}

func checkOctetTranscript(t *testing.T, db *store.Store, dir string, turns int, firstParts ...string) []byte {
	t.Helper()
	want := filepath.Join(dir, "octet", "sess-1.jsonl")
	path, err := db.Session(t.Context(), agentID)
	if err != nil || path != "octet:"+want {
		t.Fatalf("saved session: %q %v", path, err)
	}
	data, err := os.ReadFile(want)
	if err != nil {
		t.Fatal(err)
	}
	type turn struct {
		Content []map[string]string
	}
	type entry struct {
		Type, ID, Parent string
		Value            struct {
			Type            string
			User, Assistant *turn
		}
	}
	var messages []entry
	scanner := bufio.NewScanner(bytes.NewReader(data))
	for scanner.Scan() {
		var record entry
		if err := json.Unmarshal(scanner.Bytes(), &record); err != nil {
			t.Fatalf("invalid Octet transcript record: %v", err)
		}
		if record.Type == "entry" && record.Value.Type == "message" {
			messages = append(messages, record)
		}
	}
	if err := scanner.Err(); err != nil {
		t.Fatal(err)
	}
	if len(messages) != 2*turns {
		t.Fatalf("transcript has %d messages, want %d", len(messages), 2*turns)
	}
	inputs := [][]string{firstParts, {secondInput}}
	replies := []string{firstReply, secondReply}
	for i := range turns {
		user, assistant := messages[2*i], messages[2*i+1]
		if user.Value.User == nil || assistant.Value.Assistant == nil || user.ID == "" || assistant.ID == "" ||
			assistant.Parent != user.ID || i > 0 && user.Parent != messages[2*i-1].ID {
			t.Fatalf("transcript turn %d is not linked: %+v %+v", i+1, user, assistant)
		}
		parts, response := user.Value.User.Content, assistant.Value.Assistant.Content
		if len(parts) != 3+len(inputs[i]) || len(response) != 1 || response[0]["Text"] != replies[i] {
			t.Fatalf("unexpected stored turn content: user=%v assistant=%v", parts, response)
		}
		for p, text := range inputs[i] {
			if parts[p+3]["Text"] != text {
				t.Fatalf("transcript turn %d part %d: %v, want %q", i+1, p, parts[p+3], text)
			}
		}
	}
	return data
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

func cloneOctetFixture(t *testing.T, source, dir string, fresh bool) (string, *store.Store, int64) {
	t.Helper()
	if dir == "" {
		dir = t.TempDir()
	}
	dir, err := filepath.EvalSymlinks(dir)
	if err != nil {
		t.Fatal(err)
	}
	files := []string{"db"}
	if !fresh {
		files = append(files, "db-wal", "effects")
	}
	for _, file := range files {
		data, err := os.ReadFile(filepath.Join(source, file))
		if err != nil || len(data) == 0 {
			t.Fatalf("crash artifact %s: %v", file, err)
		}
		if err := os.WriteFile(filepath.Join(dir, file), data, 0600); err != nil {
			t.Fatal(err)
		}
	}
	if !fresh {
		if err := os.CopyFS(filepath.Join(dir, "octet"), os.DirFS(filepath.Join(source, "octet"))); err != nil {
			t.Fatal(err)
		}
	}
	db, err := store.Open(t.Context(), filepath.Join(dir, "db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	if !fresh {
		old, err := db.Session(t.Context(), agentID)
		if err != nil || !strings.HasPrefix(old, "octet:") {
			t.Fatalf("saved Octet session: %q %v", old, err)
		}
		if err := db.SaveSession(t.Context(), agentID, "octet:"+filepath.Join(dir, "octet", filepath.Base(old))); err != nil {
			t.Fatal(err)
		}
	}
	return dir, db, octetCursor(t, db)
}

func octetCursor(t *testing.T, db *store.Store) int64 {
	t.Helper()
	var cursor int64
	if err := db.DB.QueryRow(`SELECT last_seq FROM threads WHERE id=?`, agentID).Scan(&cursor); err != nil {
		t.Fatal(err)
	}
	return cursor
}

var resumeClock = regexp.MustCompile(`"(?:createdAt|updatedAt|finishedAt|startedAt)":"([^"]+)"`)

type turnTiming struct {
	deltas              []string
	first, last, failed time.Time
}

func readOctetTurn(t *testing.T, base string, cursor int64, start time.Time, status string, timing *turnTiming, release func(), token ...string) []string {
	t.Helper()
	return readOctetTurnWith(t, http.DefaultClient, base, cursor, start, status, timing, release, token...)
}

func readOctetTurnWith(t *testing.T, client *http.Client, base string, cursor int64, start time.Time, status string, timing *turnTiming, release func(), token ...string) []string {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 6*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, fmt.Sprintf("%s/threads/%s/stream?after=%d", base, agentID, cursor), nil)
	if err != nil {
		t.Fatal(err)
	}
	octetBearer(req, token)
	resp, err := client.Do(req)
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
		if ended && (status == "interrupted" || event.Type == "agent.presence" && event.Active != nil && !*event.Active) {
			return trace
		}
	}
	t.Fatalf("SSE ended before %s run and idle presence: %v, events %v", status, scanner.Err(), trace)
	return nil
}

func fetchOctetEvents(t *testing.T, base string, cursor int64, start time.Time, token ...string) []string {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 4*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, fmt.Sprintf("%s/threads/%s/events?after=%d", base, agentID, cursor), nil)
	if err != nil {
		t.Fatal(err)
	}
	octetBearer(req, token)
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

func octetBearer(req *http.Request, token []string) {
	if len(token) > 0 {
		req.Header.Set("Authorization", "Bearer "+token[0])
	}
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
