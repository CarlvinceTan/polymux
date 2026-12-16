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
	"regexp"
	"strings"
	"sync"
	"testing"
	"time"
)

var steerClock = regexp.MustCompile(`Current UTC time: [^(]*\(\w+\)`)

// TestRustServeSteer compares a message sent while a turn is still working: Go gives it to the
// run before the model's next request, with the note that it arrived mid-run, so the run answers
// it and carries on, in one run and one transcript. The comparison is the history each provider
// request carries and the runs left behind, for a direct chat and for a group chat (a group
// turn takes the message in the same way), and for a message that arrives while the model
// answers without a tool, which waits for its own run.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeSteer$' .
func TestRustServeSteer(t *testing.T) {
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
			var (
				mu   sync.Mutex
				seen []string
			)
			note := func(format string, args ...any) {
				mu.Lock()
				defer mu.Unlock()
				seen = append(seen, fmt.Sprintf(format, args...))
			}
			slow := fmt.Sprint(30000 + os.Getpid()%9000)
			respond := func(req *ChatRequest) Response {
				if len(declaredTools(t, req)) == 1 {
					return TextReply("Here.")
				}
				note("request:\n%s", stopHistory(req))
				last := req.Messages[len(req.Messages)-1]
				steered := last.Role == "user" && strings.Contains(stopHistory(req), "result-for=b1")
				if steered {
					note("steer: %q", steerClock.ReplaceAllString(contentText(last.Content), "<clock>"))
				}
				switch {
				case steered:
					return ToolReply("s1", "send_to_user", map[string]any{"text": "Yes."})
				case last.Role == "tool" && last.ToolCallID == "b1":
					return ToolReply("b2", "bash", map[string]any{"command": "echo two"})
				case last.Role == "tool" && last.ToolCallID == "s1":
					return ToolReply("b2", "bash", map[string]any{"command": "echo two"})
				case last.Role == "tool":
					return TextReply("NO_RESPONSE")
				}
				switch text := lastUserText(req); {
				case strings.Contains(text, "Work slowly."):
					return ToolReply("b1", "bash", map[string]any{"command": "sleep 2." + slow[len(slow)-1:] + "; echo one"})
				}
				return TextReply("NO_RESPONSE")
			}
			steps := make([]Step, 64)
			for i := range steps {
				steps[i] = Step{Response: respond}
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey,
				"POLYMUX_KEYCHAIN_BACKEND=file", "POLYMUX_VAULT_TEST_KEYS="+filepath.Join(home, "vaultkeys"))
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
				page, _ := io.ReadAll(resp.Body)
				return page
			}
			var bot, other, group struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			if err := json.Unmarshal(call("create other", "POST", "/agents", `{"name":"Notebook"}`, 201), &other); err != nil || other.ID == "" {
				t.Fatalf("create other: %v", err)
			}
			awaitServeTurn(t, db, "created:"+other.ID, "completed", "done")
			if err := json.Unmarshal(call("group", "POST", "/threads", fmt.Sprintf(`{"title":"Garden","agentIDs":[%q,%q]}`, bot.ID, other.ID), 201), &group); err != nil || group.ID == "" {
				t.Fatalf("group: %v", err)
			}
			send := func(id, thread, text string) {
				t.Helper()
				call(id, "POST", "/threads/"+thread+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, id, text), 202)
			}
			settle := func(label string) {
				t.Helper()
				for end := time.Now().Add(20 * time.Second); ; time.Sleep(50 * time.Millisecond) {
					var open, running int
					if err := db.QueryRow(`SELECT (SELECT count(*) FROM jobs WHERE state!='done'),(SELECT count(*) FROM runs WHERE status IN ('running','queued','resuming'))`).Scan(&open, &running); err == nil && open == 0 && running == 0 {
						break
					}
					if time.Now().After(end) {
						t.Fatalf("%s: work never settled", label)
					}
				}
				var runs int
				_ = db.QueryRow(`SELECT count(*) FROM runs WHERE job_id NOT LIKE 'created:%'`).Scan(&runs)
				note("%s: runs=%d", label, runs)
				rows, err := db.Query(`SELECT j.id,r.status FROM jobs j LEFT JOIN runs r ON r.job_id=j.id WHERE j.id NOT LIKE 'created:%' ORDER BY j.enqueued_seq,j.rowid`)
				if err != nil {
					t.Fatal(err)
				}
				defer rows.Close()
				for rows.Next() {
					var id string
					var status sql.NullString
					_ = rows.Scan(&id, &status)
					note("  job %s: %s", id, status.String)
				}
			}
			wait := func() { time.Sleep(900 * time.Millisecond) }

			// A message while a command runs.
			send("m1", bot.ID, "Work slowly.")
			wait()
			send("m2", bot.ID, "Are you there?")
			settle("direct")
			// The same in a group chat, where the message goes to the member that is working.
			send("m3", group.ID, "@Orchard Work slowly.")
			wait()
			send("m4", group.ID, "@Orchard Are you there?")
			settle("group")

			process.stop(t)
			mu.Lock()
			got := append([]string(nil), seen...)
			mu.Unlock()
			if reference == nil {
				reference = got
			} else if !reflect.DeepEqual(got, reference) {
				t.Fatalf("Rust =\n%s\n\nGo =\n%s", strings.Join(got, "\n"), strings.Join(reference, "\n"))
			}
			t.Logf("%s:\n%s", bin.runtime, strings.Join(got, "\n"))
		}) {
			return
		}
	}
}
