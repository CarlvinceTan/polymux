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
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestPiGServeStopHistory(t *testing.T) {
	goBin := os.Getenv("POLYMUX_GO_SERVER")
	if goBin == "" {
		t.Skip("set POLYMUX_GO_SERVER to the native Go server")
	}
	const (
		firstPrompt   = "First prompt."
		firstReply    = "First completed reply."
		stopPrompt    = "Prompt to stop."
		partial       = "Partial reply to stop."
		nextPrompt    = "Next prompt."
		nextReply     = "Next completed reply."
		restartPrompt = "Prompt after restart."
		restartReply  = "Reply after restart."
	)
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	closed := make(chan struct{})
	flushed := make(chan struct{})
	hold := HoldReply("Partial ", nil, nil, func() { close(closed) })
	hold.Chunks = []string{"reply ", "to stop."}
	hold.ChunkInterval = 300 * time.Millisecond
	hold.OnFlushed = func() { close(flushed) }
	provider := StartEmulator([]Step{
		Fixed(nil, TextReply(firstReply)),
		Fixed(nil, hold),
		Fixed(nil, TextReply(nextReply)),
		Fixed(nil, TextReply(restartReply)),
	})
	t.Cleanup(provider.Close)
	bin := serveBinary{
		file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
		env: []string{
			"POLYMUX_AGENTS=" + filepath.Join(data, "agents.json"),
			"POLYMUX_MODEL_URL=" + provider.URL,
			"POLYMUX_MODEL=" + evalModel,
			"POLYMUX_MODEL_KEY=" + evalKey,
		},
	}
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	process := startServe(t, bin, home, data)
	owner := serveOwner(t, data)
	db := stopOracleDB(t, "sqlite3", filepath.Join(data, "polymux.db"), "mode=ro&_busy_timeout=500")
	durable := stopOracleDB(t, "sqlite", filepath.Join(data, "durable.db"), "mode=ro&_pragma=busy_timeout(500)")
	send := func(id, text string) {
		t.Helper()
		body, err := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		if err != nil {
			t.Fatal(err)
		}
		serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", owner, string(body), 202).Body.Close()
	}
	checkReply := func(id, text string) {
		t.Helper()
		turn := awaitServeTurn(t, db, id, "completed", "done")
		if turn.reply != "done" || turn.text != text {
			t.Fatalf("turn %s persisted the wrong reply: %+v", id, turn)
		}
	}
	send("stop-first", firstPrompt)
	checkReply("stop-first", firstReply)
	var cursor string
	if err := db.QueryRowContext(t.Context(), `SELECT last_seq FROM threads WHERE id=?`, agentID).Scan(&cursor); err != nil {
		t.Fatal(err)
	}
	stream := serveRequest(t, client, "GET", process.url+"/threads/"+agentID+"/stream?after="+cursor, owner, "", 200)
	scan := bufio.NewScanner(stream.Body)
	send("stop-target", stopPrompt)
	waitServeSignal(t, flushed, "provider did not stream the partial reply")
	running := awaitServeTurn(t, db, "stop-target", "running", "running")
	// Stop only once PiG has checkpointed the tail of the held provider stream.
	for deadline := time.Now().Add(4 * time.Second); ; time.Sleep(20 * time.Millisecond) {
		var saved bool
		err := durable.QueryRowContext(t.Context(), `SELECT EXISTS(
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
	response := serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/stop", owner, `{}`, 200)
	var stopped struct{ Stopped bool }
	if err := json.NewDecoder(response.Body).Decode(&stopped); err != nil || !stopped.Stopped {
		t.Fatalf("stop response = %+v (%v)", stopped, err)
	}
	response.Body.Close()
	waitServeSignal(t, closed, "stop did not close the provider stream")
	settled := awaitServeTurn(t, db, "stop-target", "cancelled", "done")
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
	checkServeEvents(t, client, process, owner, settled)
	var prompt string
	if err := db.QueryRowContext(t.Context(), `SELECT json_extract(data,'$.parts[0].text')
		FROM messages WHERE id='stop-target' AND role='user' AND status='done'`).Scan(&prompt); err != nil || prompt != stopPrompt {
		t.Fatalf("stopped prompt row = %q (%v)", prompt, err)
	}
	t.Logf("stop: HTTP 200; SSE %d message.error then %d run.done (stopped); DB user=done, reply=error/empty, run=cancelled, job=done",
		message.Seq, run.Seq)
	send("stop-next", nextPrompt)
	checkReply("stop-next", nextReply)
	process.stop(t)

	process = startServe(t, bin, home, data)
	if got := awaitServeTurn(t, db, "stop-target", "cancelled", "done"); got != settled {
		t.Fatalf("restart changed the stopped turn: %+v → %+v", settled, got)
	}
	send("stop-restart", restartPrompt)
	checkReply("stop-restart", restartReply)
	process.stop(t)
	if err := provider.Done(); err != nil {
		t.Fatal(err)
	}
	var aborted int
	err := durable.QueryRowContext(t.Context(), `SELECT count(*) FROM entries
		WHERE json_extract(record,'$.kind')='pi.assistant'
		AND json_extract(record,'$.model[0].stopReason')='aborted'
		AND json_extract(record,'$.model[0].content[0].text')=?`, partial).Scan(&aborted)
	if err != nil || aborted != 1 {
		t.Fatalf("PiG durable assistant record count for %q (aborted) = %d (%v)", partial, aborted, err)
	}
	t.Logf("durable.db retained %q as an aborted assistant entry", partial)

	requests := provider.Requests()
	if len(requests) != 4 {
		t.Fatalf("expected exactly four provider requests, got %d", len(requests))
	}
	first := "user:" + firstPrompt
	completed := "assistant:" + firstReply
	stoppedUser := "user:" + stopPrompt
	checkStopProvider(t, requests[2], partial, first, completed, stoppedUser, "user:"+nextPrompt)
	checkStopProvider(t, requests[3], partial, first, completed, stoppedUser, "user:"+nextPrompt, "assistant:"+nextReply, "user:"+restartPrompt)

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

func checkStopProvider(t *testing.T, request *ChatRequest, partial string, want ...string) {
	t.Helper()
	if strings.Contains(requestText(request), partial) {
		t.Fatalf("provider saw aborted assistant text %q", partial)
	}
	if len(request.Messages) != len(want)+1 || request.Messages[0].Role != "system" {
		t.Fatalf("provider messages have wrong length or lack leading system prompt, want %v", want)
	}
	for i, message := range request.Messages[1:] {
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
	t.Logf("provider after leading system prompt: %v", want)
}
