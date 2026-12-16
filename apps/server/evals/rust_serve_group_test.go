//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

// TestRustServeGroup compares live group chats between Go and Rust:
// creation, mention refusals, auto-routing, @everyone + NO_RESPONSE,
// @Name handoff relay, group Stop with ?queued=1, and restart.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeGroup$' .
func TestRustServeGroup(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			var orchard, notebook, duplicate string
			asks := func(marker string, reply Response) Step {
				return Fixed(func(req *ChatRequest) error {
					if !strings.Contains(requestText(req), marker) {
						return fmt.Errorf("model request omitted %q\nbody: %s", marker, requestText(req))
					}
					return nil
				}, reply)
			}
			routeToNotebook := Step{
				Expect: func(req *ChatRequest) error {
					text := requestText(req)
					if !strings.Contains(text, `source="group routing"`) {
						return fmt.Errorf("expected group routing prompt, got: %s", text)
					}
					return nil
				},
				Response: func(*ChatRequest) Response {
					return TextReply(notebook)
				},
			}
			opened := make(chan struct{})
			held := HoldReply("", make(chan struct{}), func() { close(opened) }, nil)
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				// Three bot introductions.
				asks("You were just created.", TextReply("Orchard here.")),
				asks("You were just created.", TextReply("Notebook here.")),
				asks("You were just created.", TextReply("Second Orchard here.")),
				// 1. Auto-routed message: router picks Notebook, only Notebook answers.
				routeToNotebook,
				asks("your role fits this message best", TextReply("Notebook took it.")),
				// 2. @everyone: Orchard replies, Notebook stays silent (NO_RESPONSE).
				asks("Check in now.", TextReply("Orchard checking in.")),
				asks("Check in now.", TextReply("NO_RESPONSE")),
				// 3. @Orchard replies with @Notebook, triggering a group handoff relay.
				asks("Pass to Notebook.", TextReply("Over to you @Notebook.")),
				asks("Invited by a group member", TextReply("Notebook received the handoff.")),
				// 4. Held turn on Orchard, stopped with ?queued=1 while a second message waits.
				asks("Hold this group turn.", held),
				// 5. After stop, a direct mention works cleanly.
				asks("Confirm clear.", TextReply("All clear.")),
				// 6. After restart, group worker still serves.
				asks("After restart.", TextReply("Still here after restart.")),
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
			awaitJob := func(label, job string) {
				t.Helper()
				deadline := time.Now().Add(10 * time.Second)
				for time.Now().Before(deadline) {
					var state string
					if err := db.QueryRow(`SELECT state FROM jobs WHERE id=?`, job).Scan(&state); err == nil && state == "done" {
						return
					}
					time.Sleep(20 * time.Millisecond)
				}
				t.Fatalf("%s: job %s did not finish", label, job)
			}
			recordRuns := func(label, job string) {
				t.Helper()
				awaitJob(label, job)
				rows, err := db.Query(`SELECT r.agent_id, r.status, COALESCE(json_extract(r.data,'$.trigger'),''), COALESCE(json_extract(r.data,'$.summary'),''), COALESCE(m.status,''), COALESCE(json_extract(m.data,'$.parts[0].text'),'')
					FROM runs r LEFT JOIN messages m ON m.id=json_extract(r.data,'$.messageID')
					WHERE r.job_id=? ORDER BY r.rowid`, job)
				if err != nil {
					t.Fatal(err)
				}
				defer rows.Close()
				nameOf := func(id string) string {
					switch id {
					case orchard:
						return "orchard"
					case notebook:
						return "notebook"
					case duplicate:
						return "duplicate"
					default:
						return id
					}
				}
				for rows.Next() {
					var aid, status, trigger, summary, mstatus, text string
					if err := rows.Scan(&aid, &status, &trigger, &summary, &mstatus, &text); err != nil {
						t.Fatal(err)
					}
					seen = append(seen, fmt.Sprintf("%s run: %s %s %s %q %s %q", label, nameOf(aid), trigger, status, summary, mstatus, text))
				}
			}
			createBot := func(label, name string) string {
				t.Helper()
				var bot struct{ ID string }
				if err := json.Unmarshal(call(label, "POST", "/agents", `{"name":"`+name+`"}`, 201), &bot); err != nil || bot.ID == "" {
					t.Fatalf("%s: %v", label, err)
				}
				awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
				return bot.ID
			}

			orchard = createBot("orchard", "Orchard")
			notebook = createBot("notebook", "Notebook")
			duplicate = createBot("duplicate", "Orchard")

			// Create a group with duplicate names first to test mention validation.
			var dupGroup struct{ ID string }
			if err := json.Unmarshal(call("dup group", "POST", "/threads",
				fmt.Sprintf(`{"title":"Dupes","agentIDs":[%q,%q]}`, orchard, duplicate), 201), &dupGroup); err != nil {
				t.Fatal(err)
			}
			call("ambiguous mention", "POST", "/threads/"+dupGroup.ID+"/messages",
				`{"id":"ambig","text":"@Orchard help"}`, 400)
			call("non-member mention", "POST", "/threads/"+dupGroup.ID+"/messages",
				fmt.Sprintf(`{"id":"nonmem","text":"hi","mentions":[%q]}`, notebook), 400)

			// Create the main two-member group.
			var group struct{ ID string }
			if err := json.Unmarshal(call("create group", "POST", "/threads",
				fmt.Sprintf(`{"title":"Garden","agentIDs":[%q,%q]}`, orchard, notebook), 201), &group); err != nil {
				t.Fatal(err)
			}

			// 1. Auto-routed message.
			call("auto send", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-auto","text":"Write this down."}`, 202)
			recordRuns("auto", "g-auto")

			// 2. @everyone with one NO_RESPONSE.
			call("all send", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-all","text":"@everyone Check in now."}`, 202)
			recordRuns("all", "g-all")

			// 3. @Name handoff relay.
			call("relay send", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-relay","text":"@Orchard Pass to Notebook."}`, 202)
			recordRuns("relay", "g-relay")
			var handoffs int
			if err := db.QueryRow(`SELECT count(*) FROM events WHERE thread_id=? AND json_extract(data,'$.type')='group.handoff'`, group.ID).Scan(&handoffs); err != nil {
				t.Fatal(err)
			}
			var deliveryStatus string
			if err := db.QueryRow(`SELECT json_extract(data,'$.status') FROM deliveries WHERE thread_id=? LIMIT 1`, group.ID).Scan(&deliveryStatus); err != nil {
				t.Fatal(err)
			}
			seen = append(seen, fmt.Sprintf("relay delivery: events=%d status=%s", handoffs, deliveryStatus))

			// 4. Group Stop with ?queued=1.
			call("slow group send", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-slow","text":"@everyone Hold this group turn."}`, 202)
			waitServeSignal(t, opened, "group slow turn never reached the model")
			call("queued group send", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-queued","text":"@Notebook Should be withdrawn."}`, 202)
			call("group stop", "POST", "/threads/"+group.ID+"/stop?queued=1", "", 200)
			recordRuns("stopped", "g-slow")
			recordRuns("withdrawn", "g-queued")

			// 5. Follow-up after stop.
			call("after stop", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-clear","text":"@Notebook Confirm clear."}`, 202)
			recordRuns("after stop", "g-clear")

			// 6. Restart persistence.
			process.stop(t)
			process = startServe(t, bin, home, data)
			call("after restart", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-restart","text":"@Orchard After restart."}`, 202)
			recordRuns("after restart", "g-restart")

			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatal(err)
			}
			if reference == nil {
				reference = seen
			} else if !reflect.DeepEqual(seen, reference) {
				t.Fatalf("Rust =\n%s\n\nGo =\n%s", strings.Join(seen, "\n"), strings.Join(reference, "\n"))
			}
		}) {
			return
		}
	}
}
