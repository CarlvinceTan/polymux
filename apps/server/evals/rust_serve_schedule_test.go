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

// TestRustServeSchedule compares live execution of routines, proactivity
// reviews (with finish_review and notice dedup), routine failure notices,
// and trigger events between Go and Rust.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeSchedule$' .
func TestRustServeSchedule(t *testing.T) {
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
			asks := func(marker string, reply Response) Step {
				return Fixed(func(req *ChatRequest) error {
					if !strings.Contains(requestText(req), marker) {
						return fmt.Errorf("model request omitted %q\nbody: %s", marker, requestText(req))
					}
					return nil
				}, reply)
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				// 1. Bot intro + one direct message so autoContext has history.
				asks("You were just created.", TextReply("Orchard here.")),
				asks("Track the orchard.", TextReply("Tracking it.")),
				// 2. Due one-shot routine fires on startup tick.
				asks("Morning orchard check.", TextReply("All trees look healthy.")),
				// 3. Failing routine produces routine_failed system notice.
				asks("Failing check.", ErrorReply(400, "bad request")),
				// 4. Due review calls finish_review(notify=true) and terminates without a second model call.
				asks("Review this conversation", ToolReply("call-rev-1", "finish_review", map[string]any{"notify": true, "text": "Water the south row."})),
				// 5. Trigger event runs isolated turn with event payload + history.
				asks("Gate sensor opened", TextReply("Noted the open gate.")),
			}}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()

			process := startServe(t, bin, home, data)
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
			awaitRunByTrigger := func(label, trigger, wantStatus string) (string, string, string) {
				t.Helper()
				deadline := time.Now().Add(10 * time.Second)
				for time.Now().Before(deadline) {
					var id, status, outcome, summary string
					err := db.QueryRow(`SELECT id, status, COALESCE(json_extract(data,'$.outcome'),''), COALESCE(json_extract(data,'$.summary'),'')
						FROM runs WHERE json_extract(data,'$.trigger')=? ORDER BY rowid DESC LIMIT 1`, trigger).
						Scan(&id, &status, &outcome, &summary)
					if err == nil && status == wantStatus {
						return id, outcome, summary
					}
					time.Sleep(25 * time.Millisecond)
				}
				var dbg string
				rows, _ := db.Query(`SELECT id, status, json_extract(data,'$.trigger'), COALESCE(json_extract(data,'$.error.detail'),'') FROM runs ORDER BY rowid`)
				if rows != nil {
					for rows.Next() {
						var a, b, c, d string
						_ = rows.Scan(&a, &b, &c, &d)
						dbg += fmt.Sprintf("\n  run %s status=%s trigger=%s err=%q", a, b, c, d)
					}
					rows.Close()
				}
				t.Fatalf("%s: trigger=%s did not reach status=%s%s", label, trigger, wantStatus, dbg)
				return "", "", ""
			}

			// Create bot and send one message.
			var bot struct{ ID string }
			if err := json.Unmarshal(call("create bot", "POST", "/agents", `{"name":"Orchard"}`, 201), &bot); err != nil {
				t.Fatal(err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			call("seed msg", "POST", "/threads/"+bot.ID+"/messages", `{"id":"seed-1","text":"Track the orchard."}`, 202)
			awaitServeTurn(t, db, "seed-1", "completed", "done")
			process.stop(t)

			// Seed a due one-shot routine and restart so the startup tick schedules it.
			past := time.Now().UTC().Add(-time.Minute).Format(time.RFC3339)
			dueUnix := time.Now().Unix() - 60
			if _, err := db.Exec(`INSERT INTO routines(id,agent_id,next_at,data) VALUES('r-ok',?,?,?)`,
				bot.ID, dueUnix,
				fmt.Sprintf(`{"at":%q,"nextAt":%q,"intervalSeconds":0,"status":"active","createdAt":%q,"id":"r-ok","agentID":%q,"trigger":"once","prompt":"Morning orchard check."}`, past, past, past, bot.ID)); err != nil {
				t.Fatal(err)
			}
			process = startServe(t, bin, home, data)
			_, okOutcome, okSummary := awaitRunByTrigger("routine ok", "routine", "completed")
			var rStatus string
			if err := db.QueryRow(`SELECT json_extract(data,'$.status') FROM routines WHERE id='r-ok'`).Scan(&rStatus); err != nil {
				t.Fatal(err)
			}
			seen = append(seen, fmt.Sprintf("routine ok: %s %q status=%s", okOutcome, okSummary, rStatus))
			process.stop(t)

			// Seed a failing routine and verify routine_failed system notice + failure streak.
			if _, err := db.Exec(`INSERT INTO routines(id,agent_id,next_at,data) VALUES('r-fail',?,?,?)`,
				bot.ID, dueUnix-10,
				fmt.Sprintf(`{"at":%q,"nextAt":%q,"intervalSeconds":300,"status":"active","createdAt":%q,"id":"r-fail","agentID":%q,"trigger":"interval","prompt":"Failing check."}`, past, past, past, bot.ID)); err != nil {
				t.Fatal(err)
			}
			process = startServe(t, bin, home, data)
			failRunID, _, failSummary := awaitRunByTrigger("routine fail", "routine", "failed")
			var streak int
			if err := db.QueryRow(`SELECT count FROM routine_failures WHERE routine_id='r-fail'`).Scan(&streak); err != nil {
				t.Fatal(err)
			}
			var noticeKind string
			if err := db.QueryRow(`SELECT COALESCE(json_extract(data,'$.parts[0].kind'),'') FROM messages WHERE id=?`, "routine-failed:"+failRunID).Scan(&noticeKind); err != nil {
				t.Fatal(err)
			}
			seen = append(seen, fmt.Sprintf("routine fail: %q streak=%d notice=%s", failSummary, streak, noticeKind))
			process.stop(t)

			// Seed a due proactivity review and verify finish_review(notify=true).
			if _, err := db.Exec(`UPDATE proactivity SET next_at=?, data=? WHERE agent_id=?`,
				dueUnix-20,
				fmt.Sprintf(`{"enabled":true,"intervalSeconds":14400,"nextAt":%q}`, past),
				bot.ID); err != nil {
				t.Fatal(err)
			}
			process = startServe(t, bin, home, data)
			revRunID, revOutcome, revSummary := awaitRunByTrigger("review notice", "review", "completed")
			var revText string
			if err := db.QueryRow(`SELECT COALESCE(json_extract(data,'$.parts[0].text'),'') FROM messages WHERE id=?`, "reply:"+revRunID).Scan(&revText); err != nil {
				t.Fatal(err)
			}
			seen = append(seen, fmt.Sprintf("review: %s %q %q", revOutcome, revSummary, revText))

			// Seed a trigger binding and POST /triggers/{id}/events live.
			if _, err := db.Exec(`INSERT INTO triggers(id,agent_id,data) VALUES('trig-1',?,?)`,
				bot.ID,
				fmt.Sprintf(`{"id":"trig-1","agentID":%q,"source":"sensor","prompt":"Handle gate sensor.","enabled":true}`, bot.ID)); err != nil {
				t.Fatal(err)
			}
			var ingested struct {
				JobID string `json:"jobID"`
			}
			if err := json.Unmarshal(call("ingest trigger", "POST", "/triggers/trig-1/events",
				`{"id":"evt-1","source":"sensor","text":"Gate sensor opened"}`, 200), &ingested); err != nil {
				t.Fatal(err)
			}
			gotTrig := awaitServeTurn(t, db, ingested.JobID, "completed", "done")
			seen = append(seen, fmt.Sprintf("trigger: %s %s %q", gotTrig.run, gotTrig.reply, gotTrig.text))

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
