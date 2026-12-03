//go:build unix

package evals

import (
	"bufio"
	"database/sql"
	"encoding/json"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

const (
	firstStopPrompt = "First prompt."
	firstStopReply  = "First completed reply."
	stopPrompt      = "Prompt to stop."
	stopPartial     = "Partial reply to stop."
	nextStopPrompt  = "Next prompt."
	nextStopReply   = "Next completed reply."
)

func TestPiGServeStopHistory(t *testing.T) {
	goBin := os.Getenv("POLYMUX_GO_SERVER")
	if goBin == "" {
		t.Skip("set POLYMUX_GO_SERVER to the native Go server")
	}
	const (
		restartPrompt = "Prompt after restart."
		restartReply  = "Reply after restart."
	)
	fixture := startStopFixture(t, goBin, TextReply(nextStopReply), TextReply(restartReply))
	settled := fixture.stopReply(t)
	fixture.complete(t, "stop-next", nextStopPrompt, nextStopReply)
	fixture.process.stop(t)

	fixture.process = startServe(t, fixture.bin, fixture.home, fixture.data)
	fixture.checkStopped(t, settled)
	fixture.complete(t, "stop-restart", restartPrompt, restartReply)
	fixture.process.stop(t)
	fixture.checkAborted(t)
	requests := fixture.requests(t, 4)

	first := "user:" + firstStopPrompt
	completed := "assistant:" + firstStopReply
	stoppedUser := "user:" + stopPrompt
	checkPiGStopProvider(t, requests[2], stopPartial, first, completed, stoppedUser, "user:"+nextStopPrompt)
	checkPiGStopProvider(t, requests[3], stopPartial, first, completed, stoppedUser,
		"user:"+nextStopPrompt, "assistant:"+nextStopReply, "user:"+restartPrompt)

	// Keep the exact wire requests when rerun with go test -artifacts.
	raw := make([]json.RawMessage, 0, len(requests))
	for _, request := range requests {
		raw = append(raw, request.raw)
	}
	body, err := json.MarshalIndent(raw, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(t.ArtifactDir(), "provider-requests.json"), body, 0600); err != nil {
		t.Fatal(err)
	}
}

func TestRustServeImportStoppedPiG(t *testing.T) {
	if os.Getenv("POLYMUX_PIG_STOP_IMPORT") != "1" {
		t.Skip("set POLYMUX_PIG_STOP_IMPORT=1 to test forward import of stopped PiG replies")
	}
	goBin := os.Getenv("POLYMUX_GO_SERVER")
	rustBin := os.Getenv("POLYMUX_RUST_SERVER")
	worker := os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Fatal("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST to native binaries")
	}
	const (
		cutoverPrompt = "Prompt after cutover."
		cutoverReply  = "Reply from Octet."
		reopenPrompt  = "Prompt after Octet restart."
		reopenReply   = "Reply after Octet restart."
	)
	rust := serveBinary{
		file: absoluteOctetPath(t, rustBin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--import-pig"},
	}
	for _, scenario := range []struct {
		name          string
		laterComplete bool
	}{
		{name: "stopped_at_cutover"},
		{name: "completed_after_stop", laterComplete: true},
	} {
		t.Run(scenario.name, func(t *testing.T) {
			followups := []Response{TextReply(cutoverReply), TextReply(reopenReply)}
			if scenario.laterComplete {
				followups = append([]Response{TextReply(nextStopReply)}, followups...)
			}
			fixture := startStopFixture(t, goBin, followups...)
			settled := fixture.stopReply(t)
			want := []string{"user:" + firstStopPrompt, "assistant:" + firstStopReply, "user:" + stopPrompt}
			if scenario.laterComplete {
				fixture.complete(t, "stop-next", nextStopPrompt, nextStopReply)
				want = append(want, "user:"+nextStopPrompt, "assistant:"+nextStopReply)
			}
			fixture.process.stop(t)
			fixture.checkAborted(t)
			t.Cleanup(func() {
				if t.Failed() {
					for i, request := range fixture.provider.Requests() {
						t.Logf("provider submission %d: model=%s stream=%t", i+1, request.Model, request.Stream)
						for _, message := range stopConversation(request) {
							t.Logf("  %s: %s", message.Role, message.Content)
						}
					}
				}
			})

			importer := rust
			importer.env = fixture.modelEnv()
			fixture.process = startServe(t, importer, fixture.home, fixture.data)
			fixture.checkStopped(t, settled)
			fixture.complete(t, "stop-import-next", cutoverPrompt, cutoverReply)
			fixture.process.stop(t)
			fixture.process = startServe(t, importer, fixture.home, fixture.data)
			fixture.checkStopped(t, settled)
			fixture.complete(t, "stop-import-restart", reopenPrompt, reopenReply)
			fixture.process.stop(t)

			requests := fixture.requests(t, 2+len(followups))
			cutover, reopened := requests[len(requests)-2], requests[len(requests)-1]
			checkStopProvider(t, cutover, stopPartial, append(want, "user:"+cutoverPrompt)...)
			checkImportedFirstTurn(t, requests[1], cutover)
			checkStopProvider(t, reopened, stopPartial, append(want,
				"user:"+cutoverPrompt, "assistant:"+cutoverReply, "user:"+reopenPrompt)...)
			if !reflect.DeepEqual(stopConversation(cutover)[:len(want)], stopConversation(reopened)[:len(want)]) {
				t.Fatal("Rust restart changed the imported provider context")
			}
		})
	}
}

type stopFixture struct {
	home, data, owner string
	bin               serveBinary
	process           serveProcess
	client            *http.Client
	db, durable       *sql.DB
	provider          *Emulator
	flushed, closed   <-chan struct{}
}

func startStopFixture(t *testing.T, goBin string, followups ...Response) *stopFixture {
	t.Helper()
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	closed := make(chan struct{})
	flushed := make(chan struct{})
	hold := HoldReply("Partial ", nil, nil, func() { close(closed) })
	hold.Chunks = []string{"reply ", "to stop."}
	hold.ChunkInterval = 300 * time.Millisecond
	hold.OnFlushed = func() { close(flushed) }
	steps := []Step{Fixed(nil, TextReply(firstStopReply)), Fixed(nil, hold)}
	for _, reply := range followups {
		steps = append(steps, Fixed(nil, reply))
	}
	f := &stopFixture{
		home: home, data: data, flushed: flushed, closed: closed,
		provider: StartEmulator(steps),
		client:   &http.Client{Timeout: 8 * time.Second},
	}
	t.Cleanup(f.provider.Close)
	t.Cleanup(f.client.CloseIdleConnections)
	f.bin = serveBinary{
		file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
		env:   append(f.modelEnv(), "POLYMUX_AGENTS="+filepath.Join(data, "agents.json")),
	}
	f.process = startServe(t, f.bin, home, data)
	f.owner = serveOwner(t, data)
	f.db = stopOracleDB(t, "sqlite3", filepath.Join(data, "polymux.db"), "mode=ro&_busy_timeout=500")
	f.durable = stopOracleDB(t, "sqlite", filepath.Join(data, "durable.db"), "mode=ro&_pragma=busy_timeout(500)")
	f.complete(t, "stop-first", firstStopPrompt, firstStopReply)
	return f
}

func (f *stopFixture) modelEnv() []string {
	return []string{
		"POLYMUX_MODEL_URL=" + f.provider.URL,
		"POLYMUX_MODEL=" + evalModel,
		"POLYMUX_MODEL_KEY=" + evalKey,
	}
}

func (f *stopFixture) send(t *testing.T, id, text string) {
	t.Helper()
	body, err := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
	if err != nil {
		t.Fatal(err)
	}
	serveRequest(t, f.client, "POST", f.process.url+"/threads/"+agentID+"/messages", f.owner, string(body), 202).Body.Close()
}

func (f *stopFixture) complete(t *testing.T, id, prompt, reply string) {
	t.Helper()
	f.send(t, id, prompt)
	turn := awaitServeTurn(t, f.db, id, "completed", "done")
	if turn.reply != "done" || turn.text != reply {
		t.Fatalf("turn %s persisted the wrong reply: %+v", id, turn)
	}
}

func (f *stopFixture) stopReply(t *testing.T) serveTurn {
	t.Helper()
	var cursor string
	if err := f.db.QueryRowContext(t.Context(), `SELECT last_seq FROM threads WHERE id=?`, agentID).Scan(&cursor); err != nil {
		t.Fatal(err)
	}
	thread := f.process.url + "/threads/" + agentID
	stream := serveRequest(t, f.client, "GET", thread+"/stream?after="+cursor, f.owner, "", 200)
	defer stream.Body.Close()
	scan := bufio.NewScanner(stream.Body)
	f.send(t, "stop-target", stopPrompt)
	waitServeSignal(t, f.flushed, "provider did not stream the partial reply")
	running := awaitServeTurn(t, f.db, "stop-target", "running", "running")
	// Stop only once PiG has checkpointed the tail of the held provider stream.
	for deadline := time.Now().Add(4 * time.Second); ; time.Sleep(20 * time.Millisecond) {
		var saved bool
		err := f.durable.QueryRowContext(t.Context(), `SELECT EXISTS(
			SELECT 1 FROM document_revisions WHERE instr(content,'to stop.')>0
		)`).Scan(&saved)
		if err != nil {
			t.Fatal(err)
		}
		if saved {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("PiG did not checkpoint the provider's partial reply before stop")
		}
	}
	response := serveRequest(t, f.client, "POST", thread+"/stop", f.owner, `{}`, 200)
	var stopped struct{ Stopped bool }
	if err := json.NewDecoder(response.Body).Decode(&stopped); err != nil || !stopped.Stopped {
		t.Fatalf("stop response = %+v (%v)", stopped, err)
	}
	response.Body.Close()
	waitServeSignal(t, f.closed, "stop did not close the provider stream")
	settled := awaitServeTurn(t, f.db, "stop-target", "cancelled", "done")
	if settled.id != running.id || settled.replyID != running.replyID || settled.attempt != running.attempt ||
		settled.reply != "error" || settled.code != "stopped" || settled.text != "" {
		t.Fatalf("stop settled the wrong state: before=%+v after=%+v", running, settled)
	}
	message := readProviderEvent(t, scan, "message.delta", "message.error", "message.done", "run.done")
	if message.Type != "message.error" || message.Message == nil || message.Message.ID != settled.replyID ||
		message.Message.Status != "error" || len(message.Message.Parts) != 0 || message.Error == nil ||
		message.Error.Code != "stopped" || message.Error.Message != "Reply stopped." {
		t.Fatalf("unexpected stop message event: %+v", message)
	}
	run := readProviderEvent(t, scan, "message.delta", "message.error", "message.done", "run.done")
	if run.Type != "run.done" || run.Seq <= message.Seq || run.Run == nil || run.Run.ID != settled.id ||
		run.Run.Status != "cancelled" || run.Run.Summary != "Reply stopped" || run.Run.Error == nil ||
		*run.Run.Error != *message.Error {
		t.Fatalf("unexpected stop run event: %+v", run)
	}
	stream.Body.Close()
	checkServeEvents(t, f.client, f.process, f.owner, settled)
	var prompt string
	if err := f.db.QueryRowContext(t.Context(), `SELECT json_extract(data,'$.parts[0].text')
		FROM messages WHERE id='stop-target' AND role='user' AND status='done'`).Scan(&prompt); err != nil || prompt != stopPrompt {
		t.Fatalf("stopped prompt row = %q (%v)", prompt, err)
	}
	t.Logf("stop: HTTP 200; SSE %d message.error then %d run.done (stopped); DB user=done, reply=error/empty, run=cancelled, job=done",
		message.Seq, run.Seq)
	return settled
}

func (f *stopFixture) checkStopped(t *testing.T, settled serveTurn) {
	t.Helper()
	if got := awaitServeTurn(t, f.db, "stop-target", "cancelled", "done"); got != settled {
		t.Fatalf("starting the server changed the stopped turn: %+v → %+v", settled, got)
	}
}

func (f *stopFixture) checkAborted(t *testing.T) {
	t.Helper()
	var aborted int
	err := f.durable.QueryRowContext(t.Context(), `SELECT count(*) FROM entries
		WHERE json_extract(record,'$.kind')='pi.assistant'
		AND json_extract(record,'$.model[0].stopReason')='aborted'
		AND json_extract(record,'$.model[0].content[0].text')=?`, stopPartial).Scan(&aborted)
	if err != nil || aborted != 1 {
		t.Fatalf("PiG durable assistant record count for %q (aborted) = %d (%v)", stopPartial, aborted, err)
	}
	t.Logf("durable.db retained %q as an aborted assistant entry", stopPartial)
}

func (f *stopFixture) requests(t *testing.T, want int) []*ChatRequest {
	t.Helper()
	if err := f.provider.Done(); err != nil {
		t.Fatal(err)
	}
	requests := f.provider.Requests()
	if len(requests) != want {
		t.Fatalf("expected %d provider requests, got %d", want, len(requests))
	}
	return requests
}

func stopOracleDB(t *testing.T, driver, file, query string) *sql.DB {
	t.Helper()
	location := url.URL{Scheme: "file", Path: file, RawQuery: query}
	db, err := sql.Open(driver, location.String())
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	return db
}

func checkPiGStopProvider(t *testing.T, request *ChatRequest, partial string, want ...string) {
	t.Helper()
	if len(request.Messages) == 0 || request.Messages[0].Role != "system" {
		t.Fatal("PiG provider request lacks its leading system prompt")
	}
	checkStopProvider(t, request, partial, want...)
}

func checkStopProvider(t *testing.T, request *ChatRequest, partial string, want ...string) {
	t.Helper()
	if strings.Contains(requestText(request), partial) {
		t.Fatalf("provider saw aborted assistant text %q", partial)
	}
	messages := stopConversation(request)
	if len(messages) != len(want) {
		t.Fatalf("provider got %d conversation messages, want %d: %q", len(messages), len(want), want)
	}
	for i, message := range messages {
		text := contentText(message.Content)
		if message.Role == "user" {
			var blocks []struct{ Type, Text string }
			if err := json.Unmarshal(message.Content, &blocks); err != nil || len(blocks) == 0 || blocks[len(blocks)-1].Type != "text" {
				t.Fatalf("provider user message %d has no final text block: %s (%v)", i+1, message.Content, err)
			}
			text = blocks[len(blocks)-1].Text
		}
		if got := message.Role + ":" + text; got != want[i] {
			t.Fatalf("provider message %d = %q, want %q", i+1, got, want[i])
		}
	}
	t.Logf("provider conversation: %q", want)
}

func checkImportedFirstTurn(t *testing.T, pig, octet *ChatRequest) {
	t.Helper()
	want, got := stopConversation(pig), stopConversation(octet)
	if len(want) < 2 || len(got) < 2 {
		t.Fatal("provider request lacks the completed first turn")
	}
	for i, before := range want[:2] {
		var original, imported any
		if err := json.Unmarshal(before.Content, &original); err != nil {
			t.Fatalf("decode PiG message %d: %v", i+1, err)
		}
		if err := json.Unmarshal(got[i].Content, &imported); err != nil {
			t.Fatalf("decode Octet message %d: %v", i+1, err)
		}
		if !reflect.DeepEqual(original, imported) {
			t.Fatalf("import changed provider blocks at message %d:\nPiG: %s\nOctet: %s", i+1, before.Content, got[i].Content)
		}
	}
}

func stopConversation(request *ChatRequest) []ChatMessage {
	messages := request.Messages
	if len(messages) > 0 && messages[0].Role == "system" {
		return messages[1:]
	}
	return messages
}
