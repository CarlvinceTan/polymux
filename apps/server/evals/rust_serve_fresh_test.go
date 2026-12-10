//go:build unix

package evals

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"strings"
	"testing"
	"time"
)

const updatePending = "A server update is pending. Finish the current work normally; do not wait for the update or start the installer synchronously. New independent jobs are queued until after the update."

var (
	freshClock = regexp.MustCompile(`UTC: \S+ \(\w+\)`)
	freshID    = regexp.MustCompile(`"ID":"[0-9a-f]{32}"`)
)

// TestRustServeFreshContext compares what each server puts before the latest
// user message on every model request of one direct-chat turn: the durable
// memory as it stands for that request, the "server update is pending" notice
// once maintenance has begun, and the voicing reminder. Go builds all of it for
// each request and never stores it, so no earlier message of a later turn may
// carry any of it. Rust asks its worker for the same text before each request.
//
//	POLYMUX_GO_SERVER=... POLYMUX_RUST_SERVER=... POLYMUX_OCTET_HOST=... \
//	  go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeFreshContext$' .
func TestRustServeFreshContext(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	const first, second = "Prefers evening calls.", "Prefers short briefs."
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			var drain func() error
			note := func(label string, req *ChatRequest) {
				text := freshID.ReplaceAllString(freshClock.ReplaceAllString(latestText(req), "UTC: CLOCK"), `"ID":"BOT"`)
				seen = append(seen, label+": "+text)
			}
			earlier := func(req *ChatRequest) string {
				last, _ := latestUser(req)
				for i, m := range req.Messages[:max(last, 0)] {
					text := contentText(m.Content)
					if m.Role == "user" && (strings.Contains(text, voiceReminder) || strings.Contains(text, updatePending) ||
						strings.Contains(text, privateMemory)) {
						return fmt.Sprintf("message %d keeps turn context", i)
					}
				}
				return "history clean"
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				Fixed(nil, TextReply("Orchard here.")),
				// An earlier turn, so the last request has history that could keep turn context.
				Fixed(nil, TextReply("Hello.")),
				// Request 1 of the turn: nothing saved, no notice.
				{Expect: func(req *ChatRequest) error { note("request 1", req); return nil },
					Response: func(*ChatRequest) Response {
						return ToolReply("f1", "save_memory", map[string]any{"name": "calls", "text": first, "revision": ""})
					}},
				// Request 2 sees the fact just saved; maintenance begins during it.
				{Expect: func(req *ChatRequest) error { note("request 2", req); return nil },
					Response: func(*ChatRequest) Response {
						if err := drain(); err != nil {
							return TextReply("drain failed: " + err.Error())
						}
						return ToolReply("f2", "save_memory", map[string]any{"name": "briefs", "text": second, "revision": ""})
					}},
				// Request 3 carries both facts and the pending notice.
				{Expect: func(req *ChatRequest) error {
					note("request 3", req)
					seen = append(seen, "history: "+earlier(req))
					return nil
				}, Response: func(*ChatRequest) Response { return TextReply("Noted.") }},
			}}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			drain = func() error {
				req, err := http.NewRequest("POST", process.url+"/maintenance", strings.NewReader(`{"id":"fresh-context-update-1","action":"begin"}`))
				if err != nil {
					return err
				}
				req.Header.Set("Authorization", "Bearer "+owner)
				resp, err := client.Do(req)
				if err != nil {
					return err
				}
				defer resp.Body.Close()
				if resp.StatusCode != 200 {
					return fmt.Errorf("maintenance begin answered %d", resp.StatusCode)
				}
				return nil
			}
			var bot struct{ ID string }
			resp := serveRequest(t, client, "POST", process.url+"/agents", owner, `{"name":"Orchard","role":"Keeper"}`, 201)
			if err := json.NewDecoder(resp.Body).Decode(&bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			resp.Body.Close()
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			serveRequest(t, client, "POST", process.url+"/threads/"+bot.ID+"/messages", owner, `{"id":"hello","text":"Hello there."}`, 202).Body.Close()
			awaitServeTurn(t, db, "hello", "completed", "done")
			serveRequest(t, client, "POST", process.url+"/threads/"+bot.ID+"/messages", owner, `{"id":"fresh","text":"Remember my call time and my brief length."}`, 202).Body.Close()
			awaitServeTurn(t, db, "fresh", "completed", "done")
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("emulator: %s", strings.Join(fails, " | "))
			}
			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			// Go never stores the reminder, so no row of the store may hold it. The user's
			// own text must be readable there, or the scan proves nothing.
			var stored []byte
			for _, name := range []string{"polymux.db", "polymux.db-wal"} {
				raw, _ := os.ReadFile(filepath.Join(data, name))
				stored = append(stored, raw...)
			}
			if !bytes.Contains(stored, []byte("Remember my call time")) {
				t.Errorf("the store does not hold the user's message, so the reminder scan is blind")
			}
			if bytes.Contains(stored, []byte(voiceReminder)) {
				t.Errorf("the store holds the voicing reminder")
			}
			joined := strings.Join(seen, "\n")
			for i, want := range [][]string{
				{voiceReminder},
				{voiceReminder, first},
				{voiceReminder, first, second, updatePending, "history: history clean"},
			} {
				for _, part := range want {
					if !strings.Contains(strings.Join(seen[i:i+1], ""), part) && !strings.Contains(joined, part) {
						t.Errorf("request %d lacks %q\n%s", i+1, part, joined)
					}
				}
			}
			if strings.Contains(seen[0], updatePending) || strings.Contains(seen[1], updatePending) || !strings.Contains(seen[2], updatePending) {
				t.Errorf("the update notice is not confined to the request after maintenance began\n%s", joined)
			}
			if strings.Contains(seen[0], first) || !strings.Contains(seen[1], first) || strings.Contains(seen[1], second) {
				t.Errorf("memory is not read for each request\n%s", joined)
			}
			if reference == nil {
				reference = seen
			} else if !reflect.DeepEqual(seen, reference) {
				for i := range min(len(seen), len(reference)) {
					if seen[i] != reference[i] {
						t.Errorf("Rust = %q\nGo = %q", seen[i], reference[i])
					}
				}
				t.Fatalf("recorded %d vs %d", len(seen), len(reference))
			}
		}) {
			return
		}
	}
}
