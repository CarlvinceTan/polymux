package server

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
	osexec "os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustStartupHTTPParity(t *testing.T) {
	binary := os.Getenv("POLYMUX_RUST_SERVER")
	if binary == "" {
		t.Skip("set POLYMUX_RUST_SERVER to polymux-server-fixture")
	}
	goFile, rustFile := killedHTTPImages(t)
	ctx := t.Context()
	db, err := store.Open(ctx, goFile)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if err := db.Recover(ctx); err != nil {
		t.Fatal(err)
	}
	// Claim immediately, just as an actor starting after Go recovery must do.
	goJob, err := db.Job(ctx, "a")
	if err != nil || goJob != "interrupted-job" {
		t.Fatalf("Go startup claim: %q %v", goJob, err)
	}
	api := &Server{Store: db, ctx: ctx, mux: http.NewServeMux(), config: Config{Log: slog.Default()}}
	api.mux.HandleFunc("GET /threads/{id}/events", api.events)
	api.mux.HandleFunc("GET /threads/{id}/stream", api.stream)
	web := httptest.NewServer(api)
	defer web.Close()

	cmd, pipe, output := startHTTPProcess(t, binary, "--fixture", rustFile, "a")
	defer stopHTTPProcess(cmd)
	var ready struct{ Address, Job string }
	line := readHTTPProcess(t, output)
	if err := json.Unmarshal([]byte(line), &ready); err != nil || ready.Job != goJob || !strings.HasPrefix(ready.Address, "127.0.0.1:") {
		t.Fatalf("Rust startup claim: %s %v", line, err)
	}
	goTrace := traceHTTPRestart(t, web.URL, func(stage string) int64 {
		item := contract.Attachment{ID: "fixture:" + goJob + ":" + stage, Kind: "file", Name: "Fixture <&>"}
		event, err := db.PublishAttachment(ctx, item, "fixture-only", contract.Event{ConversationID: "a", Type: "message.attachment"}, nil)
		if err != nil {
			t.Fatal(err)
		}
		return event.Seq
	})
	rustTrace := traceHTTPRestart(t, "http://"+ready.Address, func(stage string) int64 {
		if _, err := fmt.Fprintln(pipe, stage); err != nil {
			t.Fatal(err)
		}
		var seq int64
		if _, err := fmt.Sscan(readHTTPProcess(t, output), &seq); err != nil {
			t.Fatal(err)
		}
		return seq
	})
	for i := range goTrace {
		if !slices.Equal(goTrace[i], rustTrace[i]) {
			t.Fatalf("HTTP phase %d differs; Go %v Rust %v", i, goTrace[i], rustTrace[i])
		}
	}
	stopHTTPProcess(cmd)
	rust, err := store.Open(ctx, rustFile)
	if err != nil {
		t.Fatal(err)
	}
	defer rust.Close()
	for _, s := range []*store.Store{db, rust} {
		var job, run, reply string
		if err := s.DB.QueryRow(`SELECT
			(SELECT state FROM jobs WHERE id='interrupted-job'),
			(SELECT status FROM runs WHERE id='interrupted-run'),
			(SELECT status FROM messages WHERE id='interrupted-reply')`).Scan(&job, &run, &reply); err != nil {
			t.Fatal(err)
		}
		if job != "running" || run != "resuming" || reply != "streaming" {
			t.Fatalf("startup state job=%s run=%s reply=%s", job, run, reply)
		}
	}
	for _, query := range []string{
		`SELECT json_group_array(json_array(id,state,enqueued_seq,input)) FROM (SELECT * FROM jobs ORDER BY id)`,
		`SELECT json_group_array(json_array(id,status,json(data))) FROM (SELECT * FROM runs ORDER BY id)`,
		`SELECT json_group_array(json_array(id,status,seq,json(data))) FROM (SELECT * FROM messages ORDER BY id)`,
		`SELECT json_group_array(json_array(id,path,json(data))) FROM (SELECT * FROM attachments ORDER BY id)`,
	} {
		var left, right string
		if err := db.DB.QueryRow(query).Scan(&left); err != nil {
			t.Fatal(err)
		}
		if err := rust.DB.QueryRow(query).Scan(&right); err != nil {
			t.Fatal(err)
		}
		if normalizeHTTPEvent(t, []byte(left)) != normalizeHTTPEvent(t, []byte(right)) {
			t.Fatalf("persisted rows differ:\nGo %s\nRust %s", left, right)
		}
	}
	t.Log("both restarted from the same killed database and WAL, claimed interrupted-job, replayed 502 frames, delivered a live wake, and resumed the offline frame without duplicates")
}

// traceHTTPRestart returns normalized frames and HTTP response bodies for a
// single real client that connects, waits for a live frame, and reconnects.
func traceHTTPRestart(t *testing.T, base string, emit func(string) int64) [6][]string {
	t.Helper()
	open := func(path, last string) (*http.Response, context.CancelFunc) {
		ctx, cancel := context.WithTimeout(t.Context(), 4*time.Second)
		t.Cleanup(cancel)
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, base+path, nil)
		if err != nil {
			t.Fatal(err)
		}
		if last != "" {
			req.Header.Set("Last-Event-ID", last)
		}
		response, err := http.DefaultClient.Do(req)
		if err != nil {
			cancel()
			t.Fatalf("%s: %v", path, err)
		}
		return response, cancel
	}
	stream := func(path, last string) (*bufio.Reader, func()) {
		response, cancel := open(path, last)
		if response.StatusCode != http.StatusOK || response.Header.Get("Content-Type") != "text/event-stream" ||
			response.Header.Get("Cache-Control") != "no-cache" || response.Header.Get("X-Accel-Buffering") != "no" {
			response.Body.Close()
			cancel()
			t.Fatalf("invalid SSE response: %s %v", response.Status, response.Header)
		}
		return bufio.NewReader(response.Body), func() { cancel(); response.Body.Close() }
	}
	var trace [6][]string
	reader, close := stream("/threads/a/stream", "")
	defer close()
	for i := int64(1); i <= 502; i++ {
		trace[0] = append(trace[0], readHTTPEvent(t, reader, i))
	}
	close()

	// A caught-up stream must flush its headers before the first write, and
	// its four-second deadline is well inside the heartbeat interval.
	reader, close = stream("/threads/a/stream?after=502", "501")
	defer close()
	if seq := emit("live"); seq != 503 {
		t.Fatalf("live seq: %d", seq)
	}
	trace[1] = append(trace[1], readHTTPEvent(t, reader, 503))
	close()
	if seq := emit("offline"); seq != 504 {
		t.Fatalf("offline seq: %d", seq)
	}
	reader, close = stream("/threads/a/stream?after=502", "503")
	trace[2] = append(trace[2], readHTTPEvent(t, reader, 504))
	close()
	response, cancel := open("/threads/a/events?after=502&limit=2", "999")
	defer cancel()
	defer response.Body.Close()
	var events []json.RawMessage
	if err := json.NewDecoder(response.Body).Decode(&events); err != nil || response.StatusCode != http.StatusOK || len(events) != 2 {
		t.Fatalf("events suffix: %d %d %v", response.StatusCode, len(events), err)
	}
	for _, event := range events {
		trace[3] = append(trace[3], normalizeHTTPEvent(t, event))
	}
	if !slices.Equal(trace[3], []string{trace[1][0], trace[2][0]}) {
		t.Fatal("SSE live and reconnect suffix differs from /events")
	}
	for _, bad := range []struct {
		path, last, message string
		status              int
	}{
		{"/threads/a/events?after=-1", "", "Invalid cursor.", 400},
		{"/threads/a/stream?after=1", "invalid", "Invalid Last-Event-ID.", 400},
		{"/threads/missing/stream?after=-1", "", "Conversation not found.", 404},
	} {
		response, cancel := open(bad.path, bad.last)
		body, err := io.ReadAll(response.Body)
		response.Body.Close()
		cancel()
		if err != nil || response.StatusCode != bad.status || !strings.Contains(string(body), bad.message) {
			t.Fatalf("%s = %d %q %v", bad.path, response.StatusCode, body, err)
		}
		trace[4] = append(trace[4], string(body))
	}
	for _, page := range []struct {
		limit string
		size  int
	}{
		{"9223372036854775808", 504},
		{"184467440737095516160x", 504},
		{"9223372036854775808x", 100},
		{"-9223372036854775809", 100},
	} {
		response, cancel := open("/threads/a/events?limit="+page.limit, "")
		var events []json.RawMessage
		err := json.NewDecoder(response.Body).Decode(&events)
		response.Body.Close()
		cancel()
		if err != nil || response.StatusCode != http.StatusOK || len(events) != page.size {
			t.Fatalf("limit %s: want %d events, got %d, status %d: %v", page.limit, page.size, len(events), response.StatusCode, err)
		}
		for _, event := range events {
			trace[5] = append(trace[5], normalizeHTTPEvent(t, event))
		}
	}
	return trace
}

func readHTTPEvent(t *testing.T, reader *bufio.Reader, seq int64) string {
	t.Helper()
	read := func() string {
		line, err := reader.ReadString('\n')
		if err != nil {
			t.Fatalf("SSE frame %d: %v", seq, err)
		}
		return strings.TrimSuffix(line, "\n")
	}
	if id := read(); id != fmt.Sprintf("id: %d", seq) {
		t.Fatalf("SSE cursor: got %q want %d", id, seq)
	}
	kind, data := read(), read()
	var event contract.Event
	if err := json.Unmarshal([]byte(strings.TrimPrefix(data, "data: ")), &event); err != nil ||
		event.Seq != seq || kind != "event: "+event.Type || !strings.HasPrefix(data, "data: ") || read() != "" {
		t.Fatalf("invalid SSE frame %d: %s %s %v", seq, kind, data, err)
	}
	return normalizeHTTPEvent(t, []byte(strings.TrimPrefix(data, "data: ")))
}

var httpClock = regexp.MustCompile(`"(?:(?:created|updated)At)":"([^"]+)"`)

func normalizeHTTPEvent(t *testing.T, data []byte) string {
	t.Helper()
	return httpClock.ReplaceAllStringFunc(string(data), func(field string) string {
		loc := httpClock.FindStringSubmatchIndex(field)
		stamp := field[loc[2]:loc[3]]
		if stamp == "2026-01-02T03:04:05Z" {
			return field
		}
		parsed, err := time.Parse(time.RFC3339Nano, stamp)
		if err != nil || parsed.Before(time.Now().Add(-time.Minute)) || parsed.After(time.Now()) || !strings.HasSuffix(stamp, "Z") {
			t.Fatalf("bad HTTP fixture clock: %q", stamp)
		}
		return field[:loc[2]] + "<clock>" + field[loc[3]:]
	})
}

func startHTTPProcess(t *testing.T, binary string, args ...string) (*osexec.Cmd, io.WriteCloser, *bufio.Reader) {
	t.Helper()
	cmd := osexec.CommandContext(t.Context(), binary, args...)
	out, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	in, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	cmd.Stderr = os.Stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { stopHTTPProcess(cmd) })
	return cmd, in, bufio.NewReader(out)
}

func stopHTTPProcess(cmd *osexec.Cmd) {
	if cmd.ProcessState == nil {
		_ = cmd.Process.Kill()
		_ = cmd.Wait()
	}
}

func readHTTPProcess(t *testing.T, output *bufio.Reader) string {
	t.Helper()
	result := make(chan struct {
		line string
		err  error
	}, 1)
	go func() {
		line, err := output.ReadString('\n')
		result <- struct {
			line string
			err  error
		}{line, err}
	}()
	select {
	case got := <-result:
		if got.err != nil {
			t.Fatalf("fixture stdout: %v %q", got.err, got.line)
		}
		return strings.TrimSuffix(got.line, "\n")
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for fixture stdout")
		return ""
	}
}

func killedHTTPImages(t *testing.T) (string, string) {
	t.Helper()
	source := filepath.Join(t.TempDir(), "crash.db")
	cmd, _, out := startHTTPProcess(t, os.Args[0], "-test.run=^TestRustHTTPWriter$", "--", source)
	if line := readHTTPProcess(t, out); line != "crash-ready" {
		t.Fatalf("fixture writer failed: %q", line)
	}
	stopHTTPProcess(cmd)
	copy := func() string {
		file := filepath.Join(t.TempDir(), "polymux.db")
		for _, suffix := range []string{"", "-wal"} {
			data, err := os.ReadFile(source + suffix)
			if err != nil || len(data) == 0 {
				t.Fatalf("killed fixture %s: %v", suffix, err)
			}
			if err := os.WriteFile(file+suffix, data, 0600); err != nil {
				t.Fatal(err)
			}
		}
		return file
	}
	return copy(), copy()
}

func TestRustHTTPWriter(t *testing.T) {
	if n := len(os.Args); n < 3 || os.Args[n-2] != "--" {
		t.Skip("HTTP crash fixture writer only")
	}
	file := os.Args[len(os.Args)-1]
	saved := filepath.Join(filepath.Dir(file), "saved.jsonl")
	if err := os.WriteFile(saved, []byte("{}\n"), 0600); err != nil {
		t.Fatal(err)
	}
	s, err := store.Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.Register(t.Context(), []contract.Agent{{ID: "a", Name: "Fixture"}}); err != nil {
		t.Fatal(err)
	}
	if err := s.SaveSession(t.Context(), "a", "octet:"+saved); err != nil {
		t.Fatal(err)
	}
	if _, err := s.DB.Exec(`PRAGMA wal_autocheckpoint=0;
WITH RECURSIVE n(seq) AS (SELECT 1 UNION ALL SELECT seq+1 FROM n WHERE seq<501)
INSERT INTO events(thread_id,seq,data) SELECT 'a',seq,json_object('seq',seq,'conversationID','a','type','message.delta','createdAt','2026-01-02T03:04:05Z') FROM n;
UPDATE threads SET last_seq=501 WHERE id='a';
INSERT INTO jobs(id,thread_id,request,state,input,enqueued_seq) VALUES('interrupted-job','a','{}','running','{}',1);
INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES('interrupted-run','interrupted-job','a','a','running',
 '{"jobID":"interrupted-job","id":"interrupted-run","conversationID":"a","trigger":"message","attempt":1,"agentID":"a","status":"running"}');
INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('interrupted-reply','a',501,'assistant','streaming',
 '{"runID":"interrupted-run","id":"interrupted-reply","threadID":"a","role":"assistant","parts":[],"status":"streaming","seq":501}');`); err != nil {
		t.Fatal(err)
	}
	fmt.Println("crash-ready")
	var hold [1]byte
	_, _ = os.Stdin.Read(hold[:])
	t.Fatal("HTTP fixture writer was not killed")
}
