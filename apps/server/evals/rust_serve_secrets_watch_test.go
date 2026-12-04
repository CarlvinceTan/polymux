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

// TestRustServeSecretsWatch compares the saved-secret card flow, the origin-bound
// http_request tool and the content-watch worker between Go and Rust.
//
// The bot asks for a secret; the app answers the card; the resumed turn uses the
// secret at its bound origin, is refused off-origin, and both results redact the
// value. A content watch then establishes a quiet baseline, ignores an unwatched
// field, and wakes once when the watched price changes.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeSecretsWatch$' .
func TestRustServeSecretsWatch(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	const secret = "isolated-eval-secret-value"
	// One endpoint echoes the bound secret it received.
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer "+secret {
			http.Error(w, "missing credential", http.StatusUnauthorized)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprintf(w, `{"connected":true,"seen":%q}`, r.Header.Get("Authorization"))
	}))
	t.Cleanup(provider.Close)
	// The content watch serves one unbiased volatile field and one watched price.
	content := ""
	watcher := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(content))
	}))
	t.Cleanup(watcher.Close)

	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			steps := []Step{
				// The introduction.
				Fixed(nil, TextReply("Orchard here.")),
				// The user asks for the service. The bot posts a masked card and ends.
				Fixed(nil, ToolReply("secret-card", "request_secret", map[string]any{"name": "service", "label": "Service API key", "origin": provider.URL})),
				Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, "secret-card", "awaiting_user") {
						return fmt.Errorf("secret card missing: %q", toolContent(req, "secret-card"))
					}
					return nil
				}, TextReply("Add the service key in the card.")),
				// The card's save starts a fresh turn that uses the secret.
				Fixed(nil, ToolReply("secret-http", "http_request", map[string]any{"url": provider.URL, "credential": "service"})),
				Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, "secret-http", `"status":200`) || !hasToolResult(req, "secret-http", "connected") {
						return fmt.Errorf("bound request failed: %q", toolContent(req, "secret-http"))
					}
					if strings.Contains(requestText(req), secret) || strings.Contains(toolContent(req, "secret-http"), secret) {
						return fmt.Errorf("secret leaked into the request or the tool result")
					}
					return nil
				}, ToolReply("secret-off", "http_request", map[string]any{"url": "https://api.github.com/", "credential": "service"})),
				// The same reference at an unbound origin is refused.
				Fixed(func(req *ChatRequest) error {
					if !hasToolError(req, "secret-off", "bound to another origin") {
						return fmt.Errorf("off-origin request was not refused: %q", toolContent(req, "secret-off"))
					}
					return nil
				}, TextReply("Connected. The key is bound to one origin.")),
				// A later user message creates the content watch.
				Fixed(nil, ToolReply("watch-create", "manage_routines", map[string]any{
					"action": "create", "prompt": "Tell me when the price changes", "interval_seconds": 60,
					"watch": map[string]any{"url": watcher.URL, "jsonPointers": []string{"/price"}},
				})),
				Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, "watch-create", `"trigger":"watch"`) {
						return fmt.Errorf("watch creation failed: %q", toolContent(req, "watch-create"))
					}
					return nil
				}, TextReply("Watching the price.")),
				// The changed price wakes the routine with the wrapped watch diff.
				Fixed(func(req *ChatRequest) error {
					body := requestText(req)
					if !strings.Contains(body, "A content watch detected a change at") ||
						!strings.Contains(body, "Previously:") || !strings.Contains(body, "Now:") {
						return fmt.Errorf("watch wake omitted the diff: %q", body)
					}
					return nil
				}, TextReply("The price dropped from 100 to 80.")),
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
			providerServer := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(providerServer.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+providerServer.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			content = `{"price":100,"fetchedAt":"first"}`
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

			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			call("ask", "POST", "/threads/"+bot.ID+"/messages", `{"id":"connect","text":"Ask me for the service key."}`, 202)
			awaitServeTurn(t, db, "connect", "completed", "done")

			// Answer the posted card through the app's route; its save resumes the turn.
			var cardID string
			rows, err := db.Query(`SELECT id FROM messages WHERE thread_id=? AND json_extract(data,'$.parts[0].kind')='credential' ORDER BY seq DESC`, bot.ID)
			if err != nil {
				t.Fatal(err)
			}
			for rows.Next() {
				if err := rows.Scan(&cardID); err != nil {
					t.Fatal(err)
				}
			}
			rows.Close()
			if cardID == "" {
				t.Fatal("credential card missing")
			}
			seen = append(seen, "credential card posted")
			call("answer", "POST", "/threads/"+bot.ID+"/messages/"+cardID+"/credential", fmt.Sprintf(`{"value":%q,"skip":false}`, secret), 200)
			awaitServeTurn(t, db, "credential-answer:"+cardID, "completed", "done")

			// The credential is sealed and never leaves chat.
			var sealed int
			if err := db.QueryRow(`SELECT count(*) FROM credentials WHERE owner=? AND name='service'`, bot.ID).Scan(&sealed); err != nil {
				t.Fatal(err)
			}
			if sealed != 1 {
				t.Fatalf("credential was not saved: %d", sealed)
			}
			var leaked int
			if err := db.QueryRow(`SELECT count(*) FROM messages WHERE thread_id=? AND data LIKE ?`, bot.ID, "%"+secret+"%").Scan(&leaked); err != nil {
				t.Fatal(err)
			}
			if leaked != 0 {
				t.Fatal("credential leaked into chat")
			}
			seen = append(seen, "credential saved privately")

			// Create the watch in its own turn.
			call("watch", "POST", "/threads/"+bot.ID+"/messages", `{"id":"watch","text":"Watch the price and tell me when it changes."}`, 202)
			awaitServeTurn(t, db, "watch", "completed", "done")
			var routineID string
			if err := db.QueryRow(`SELECT id FROM routines WHERE agent_id=?`, bot.ID).Scan(&routineID); err != nil || routineID == "" {
				t.Fatalf("watch routine missing: %v", err)
			}
			// Seed the next poll in the past; the worker checks on its own tick.
			last := ""
			poll := func() {
				t.Helper()
				due := time.Now().UTC().Add(-time.Second)
				date := due.Format(time.RFC3339)
				if _, err := db.Exec(`UPDATE routines SET next_at=?,data=json_set(data,'$.nextAt',?) WHERE id=?`, due.Unix(), date, routineID); err != nil {
					t.Fatal(err)
				}
				for end := time.Now().Add(35 * time.Second); time.Now().Before(end); {
					var next, checked string
					var status string
					_ = db.QueryRow(`SELECT COALESCE(w.checked_at,''),COALESCE(json_extract(r.data,'$.nextAt'),''),COALESCE(json_extract(r.data,'$.status'),'') FROM routine_watches w JOIN routines r ON r.id=w.routine_id WHERE r.id=?`, routineID).Scan(&checked, &next, &status)
					if at, err := time.Parse(time.RFC3339, next); err == nil && at.After(due) {
						return
					}
					last = fmt.Sprintf("next=%q checked=%q status=%q", next, checked, status)
					time.Sleep(200 * time.Millisecond)
				}
				t.Fatalf("native watch worker did not poll (%s)", last)
			}
			record := func(label string) int {
				t.Helper()
				var pending, checked string
				var runs int
				if err := db.QueryRow(`SELECT COALESCE(w.pending,''),COALESCE(w.checked_at,'') FROM routines r JOIN routine_watches w ON w.routine_id=r.id WHERE r.agent_id=?`, bot.ID).Scan(&pending, &checked); err != nil {
					t.Fatal(err)
				}
				if err := db.QueryRow(`SELECT count(*) FROM runs WHERE agent_id=? AND json_extract(data,'$.trigger')='routine'`, bot.ID).Scan(&runs); err != nil {
					t.Fatal(err)
				}
				seen = append(seen, fmt.Sprintf("%s: pending=%t checked=%t runs=%d", label, pending != "", checked != "", runs))
				return runs
			}
			// The first reading is the quiet baseline.
			poll()
			if runs := record("baseline"); runs != 0 {
				t.Fatal("baseline woke the routine")
			}
			// An unwatched field changing stays quiet.
			content = `{"fetchedAt":"later","price":100}`
			poll()
			if runs := record("volatile"); runs != 0 {
				t.Fatal("a volatile change woke the routine")
			}
			// The watched price changing queues a diff and wakes the routine.
			content = `{"price":80,"fetchedAt":"changed"}`
			poll()
			for end := time.Now().Add(35 * time.Second); time.Now().Before(end); {
				var runs int
				if err := db.QueryRow(`SELECT count(*) FROM runs WHERE agent_id=? AND json_extract(data,'$.trigger')='routine'`, bot.ID).Scan(&runs); err == nil && runs > 0 {
					break
				}
				time.Sleep(100 * time.Millisecond)
			}
			// The woken routine's own run settles; name it by the diff it reports.
			var routineText string
			for end := time.Now().Add(20 * time.Second); time.Now().Before(end); {
				var status string
				if err := db.QueryRow(`SELECT COALESCE(json_extract(data,'$.outcome'),''),status FROM runs WHERE agent_id=? AND json_extract(data,'$.trigger')='routine' ORDER BY rowid DESC LIMIT 1`, bot.ID).Scan(&routineText, &status); err == nil && status == "completed" {
					break
				}
				time.Sleep(100 * time.Millisecond)
			}
			seen = append(seen, "routine outcome: "+masked(routineText))
			record("changed")

			if err := emulator.Done(); err != nil {
				t.Fatal(err)
			}
			process.stop(t)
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
