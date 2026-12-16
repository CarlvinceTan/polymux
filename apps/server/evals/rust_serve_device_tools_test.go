//go:build unix

package evals

import (
	"bufio"
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

// TestRustServeDeviceTools drives one paired device's connection end to end:
// the device reports what it allows on PUT /client, listens on
// GET /client/requests, and the model's device tool call arrives there as Go's
// `event: request` frame. Its POST /client/answer reaches the waiting call, so
// the model sees the device's result (and, for a refused call, its error), and
// an answer that arrives after the call returned finds nothing waiting.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeDeviceTools$' .
func TestRustServeDeviceTools(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	deviceTools := map[string]bool{
		"get_location": true, "control_home": true,
		"manage_alarms": true, "control_computer": true,
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			var declared, schemas, answered, refused, alarms string
			var bad []string
			steps := []Step{
				// The introduction, before the device reports itself.
				Fixed(nil, TextReply("Orchard here.")),
				// The message turn asks the device for its location.
				Fixed(func(req *ChatRequest) error {
					declared = strings.Join(filter(declaredTools(t, req), deviceTools), ",")
					schemas = chatSchemaJSON(t, req, deviceTools)
					return nil
				}, ToolReply("call-0", "get_location", map[string]any{})),
				// The second asks again, and the device refuses this one.
				Fixed(func(req *ChatRequest) error {
					answered = toolContent(req, "call-0")
					return nil
				}, ToolReply("call-1", "get_location", map[string]any{})),
				// The third manages alarms, which Go records as an external effect.
				Fixed(func(req *ChatRequest) error {
					refused = toolContent(req, "call-1")
					return nil
				}, ToolReply("call-2", "manage_alarms", map[string]any{"action": "list"})),
				Fixed(func(req *ChatRequest) error {
					alarms = toolContent(req, "call-2")
					return nil
				}, ToolReply("bad-0", "manage_alarms", map[string]any{})),
				// Arguments a device tool's schema refuses never reach the device.
				Fixed(func(req *ChatRequest) error {
					bad = append(bad, toolContent(req, "bad-0"))
					return nil
				}, ToolReply("bad-1", "manage_alarms", map[string]any{"zz_unknown": 1, "action": map[string]any{"k": 1}})),
				Fixed(func(req *ChatRequest) error {
					bad = append(bad, toolContent(req, "bad-1"))
					return nil
				}, ToolReply("bad-2", "control_home", map[string]any{})),
				Fixed(func(req *ChatRequest) error {
					bad = append(bad, toolContent(req, "bad-2"))
					return nil
				}, ToolReply("bad-3", "get_location", map[string]any{"zz_unknown": "x"})),
				Fixed(func(req *ChatRequest) error {
					bad = append(bad, toolContent(req, "bad-3"))
					return nil
				}, TextReply("You are at the pier.")),
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()

			call := func(label, method, path, body string, want int) []byte {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, want)
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				seen = append(seen, fmt.Sprintf("%s: %d", label, resp.StatusCode))
				return page
			}

			// The bot exists and introduced itself before any device reports, so
			// only the message turn offers the device tools.
			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("intro: %s", strings.Join(fails, " | "))
			}

			// The device reports the connections it allows, then listens for calls.
			call("report", "PUT", "/client", `{"platform":"ios","timezone":"Europe/London","capabilities":["location","alarms","home"]}`, 200)
			stream := openDeviceStream(t, client, process.url, owner)
			defer stream.close()
			seen = append(seen, "stream: "+stream.opening)

			call("message", "POST", "/threads/"+bot.ID+"/messages", `{"id":"where","text":"Where am I?"}`, 202)

			// The first call reaches the listening device with Go's expiry stamp,
			// and its answer unblocks the waiting tool.
			first := stream.next(t, func() string { return runFailure(db, "where") })
			seen = append(seen, fmt.Sprintf("call 1: %s %s expiry=%s", first.Capability, first.Input, first.expiry()))
			call("answer 1", "POST", "/client/requests/"+first.ID, `{"output":"Pier 9, 51.5 N"}`, 200)
			second := stream.next(t, func() string { return runFailure(db, "where") })
			seen = append(seen, fmt.Sprintf("call 2: %s %s expiry=%s", second.Capability, second.Input, second.expiry()))
			call("answer 2", "POST", "/client/requests/"+second.ID, `{"error":"no fix from the phone"}`, 200)
			third := stream.next(t, func() string { return runFailure(db, "where") })
			seen = append(seen, fmt.Sprintf("call 3: %s %s expiry=%s", third.Capability, third.Input, third.expiry()))
			call("answer 3", "POST", "/client/requests/"+third.ID, `{"output":"two alarms"}`, 200)

			awaitJob(t, db, "where")
			turn := awaitServeTurn(t, db, "where", "completed", "done")
			seen = append(seen, "turn: "+replyParts(t, db, turn.replyID))
			seen = append(seen, "declared: "+declared)
			seen = append(seen, "schemas: "+schemas)
			seen = append(seen, "answer: "+answered)
			seen = append(seen, "refused: "+refused)
			seen = append(seen, "alarms: "+alarms)
			seen = append(seen, "refused calls: "+strings.Join(bad, " | "))
			seen = append(seen, "effects: "+effects(t, db, turn.id))

			// The call is gone once its tool returned, so a late answer is refused.
			for _, callID := range []string{first.ID, second.ID, third.ID} {
				call("late", "POST", "/client/requests/"+callID, `{"output":"too late"}`, 404)
			}

			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			if reference == nil {
				reference = seen
				return
			}
			if !reflect.DeepEqual(seen, reference) {
				for i := range min(len(seen), len(reference)) {
					if seen[i] != reference[i] {
						t.Errorf("Rust = %q\nGo = %q", seen[i], reference[i])
					}
				}
				t.Fatalf("recorded %d steps vs %d", len(seen), len(reference))
			}
			t.Logf("%d device steps matched the Go server", len(seen))
		}) {
			return
		}
	}
}

// deviceCall is one `event: request` frame, contract.ClientRequest.
type deviceCall struct {
	ID         string `json:"id"`
	Capability string `json:"capability"`
	Input      string `json:"input"`
	ExpiresAt  *int64 `json:"expiresAt"`
}

// expiry reports how far ahead the frame's expiry is, to the nearest second,
// so the two servers' millisecond stamps compare equal.
func (c deviceCall) expiry() string {
	if c.ExpiresAt == nil {
		return "none"
	}
	ahead := time.Until(time.UnixMilli(*c.ExpiresAt))
	return fmt.Sprintf("%ds", int(math.Round(ahead.Seconds())))
}

// deviceStream reads one open call stream a frame at a time. A background
// reader feeds frames, so a call that never arrives fails the test rather than
// blocking until the client's own deadline.
type deviceStream struct {
	body    io.ReadCloser
	calls   chan deviceCall
	err     chan error
	opening string
}

func openDeviceStream(t *testing.T, client *http.Client, url, token string) *deviceStream {
	t.Helper()
	request, err := http.NewRequestWithContext(t.Context(), "GET", url+"/client/requests", nil)
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Authorization", "Bearer "+token)
	resp, err := client.Do(request)
	if err != nil {
		t.Fatal(err)
	}
	if resp.StatusCode != 200 {
		t.Fatalf("device stream replied HTTP %d", resp.StatusCode)
	}
	if got := resp.Header.Get("Content-Type"); got != "text/event-stream" {
		t.Fatalf("device stream replied content type %q", got)
	}
	lines := bufio.NewReader(resp.Body)
	// Go greets a listener with its ready comment before any request.
	line, err := lines.ReadString('\n')
	if err != nil {
		t.Fatalf("device stream: %v", err)
	}
	stream := &deviceStream{
		body:    resp.Body,
		calls:   make(chan deviceCall),
		err:     make(chan error, 1),
		opening: strings.TrimRight(line, "\n"),
	}
	go stream.read(lines)
	return stream
}

// read collects the request frames the server relays.
func (s *deviceStream) read(lines *bufio.Reader) {
	defer close(s.calls)
	for {
		call, err := nextCall(lines)
		if err != nil {
			s.err <- err
			return
		}
		s.calls <- call
	}
}

// nextCall reads one `event: request` frame.
func nextCall(lines *bufio.Reader) (deviceCall, error) {
	for {
		line, err := lines.ReadString('\n')
		if err != nil {
			return deviceCall{}, err
		}
		line = strings.TrimRight(line, "\n")
		switch {
		case line == "" || strings.HasPrefix(line, ":"):
			continue
		case line == "event: request":
			data, err := lines.ReadString('\n')
			if err != nil {
				return deviceCall{}, err
			}
			payload, ok := strings.CutPrefix(strings.TrimRight(data, "\n"), "data: ")
			if !ok {
				return deviceCall{}, fmt.Errorf("frame carried %q", data)
			}
			var call deviceCall
			if err := json.Unmarshal([]byte(payload), &call); err != nil {
				return deviceCall{}, fmt.Errorf("frame %s: %w", payload, err)
			}
			if call.ID == "" || call.Capability == "" {
				return deviceCall{}, fmt.Errorf("frame omitted the call: %s", payload)
			}
			// A blank line closes the frame.
			if _, err := lines.ReadString('\n'); err != nil {
				return deviceCall{}, err
			}
			return call, nil
		default:
			return deviceCall{}, fmt.Errorf("unexpected stream line %q", line)
		}
	}
}

// next waits for the next call the server relays, failing with the turn's own
// error when none arrives.
func (s *deviceStream) next(t *testing.T, detail func() string) deviceCall {
	t.Helper()
	select {
	case call, ok := <-s.calls:
		if !ok {
			t.Fatalf("device stream ended before the call: %s", detail())
		}
		return call
	case <-time.After(5 * time.Second):
		t.Fatalf("no device call reached the stream: %s", detail())
	}
	return deviceCall{}
}

func (s *deviceStream) close() {
	_ = s.body.Close()
}

// runFailure reports why a turn failed, for the test's own diagnostics.
func runFailure(db *sql.DB, job string) string {
	var status, code, message string
	err := db.QueryRow(`SELECT COALESCE(r.status,''), COALESCE(json_extract(r.data,'$.error.code'),''),
		COALESCE(json_extract(r.data,'$.error.message'),'')
		FROM jobs j JOIN runs r ON r.job_id=j.id WHERE j.id=?`, job).Scan(&status, &code, &message)
	if err != nil {
		return fmt.Sprintf("job %s: %v", job, err)
	}
	return fmt.Sprintf("job %s run=%s error=%s %s", job, status, code, message)
}

// replyParts lists the reply's text and the tool chips it shows.
func replyParts(t *testing.T, db *sql.DB, id string) string {
	t.Helper()
	var data string
	if err := db.QueryRow(`SELECT data FROM messages WHERE id=?`, id).Scan(&data); err != nil {
		t.Fatalf("reply %s: %v", id, err)
	}
	var message struct {
		Parts []struct {
			Kind string `json:"kind"`
			Name string `json:"name"`
			Text string `json:"text"`
		} `json:"parts"`
	}
	if err := json.Unmarshal([]byte(data), &message); err != nil {
		t.Fatal(err)
	}
	parts := make([]string, 0, len(message.Parts))
	for _, part := range message.Parts {
		switch part.Kind {
		case "text":
			parts = append(parts, part.Text)
		case "tool":
			parts = append(parts, "tool:"+part.Name)
		default:
			parts = append(parts, part.Kind)
		}
	}
	return strings.Join(parts, " | ")
}

// effects lists the run's recorded effects, which Go reserves before an
// external tool runs.
func effects(t *testing.T, db *sql.DB, run string) string {
	t.Helper()
	rows, err := db.Query(`SELECT COALESCE(name,''), COALESCE(digest,''), COALESCE(status,'')
		FROM effects WHERE run_id=? ORDER BY rowid`, run)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var listed []string
	for rows.Next() {
		var name, digest, status string
		if err := rows.Scan(&name, &digest, &status); err != nil {
			t.Fatal(err)
		}
		listed = append(listed, fmt.Sprintf("%s %s %s", name, digest, status))
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return strings.Join(listed, ", ")
}
