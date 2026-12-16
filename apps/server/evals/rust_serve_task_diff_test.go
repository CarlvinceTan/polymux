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
	"sort"
	"strings"
	"sync"
	"testing"
	"time"
)

// TestRustServeTaskDiffCard compares the diff card of an assigned task: a bot
// with a workspace creates a task thread, the task's own turn edits a file in
// the checkout named for that thread, and both servers publish the card on the
// task thread when the turn ends.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeTaskDiffCard$' .
func TestRustServeTaskDiffCard(t *testing.T) {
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
			var mu sync.Mutex
			created := false
			respond := func(req *ChatRequest) Response {
				text := requestText(req)
				mu.Lock()
				defer mu.Unlock()
				if len(declaredTools(t, req)) == 1 {
					return TextReply("Orchard here.")
				}
				switch {
				case answered(req, "create_task"):
					return TextReply("Ledger task started.")
				case answered(req, "update_task"):
					return TextReply("Ledger task done.")
				case answered(req, "bash"):
					return ToolReply("call-update", "update_task", map[string]any{"status": "done"})
				}
				if strings.Contains(text, "This thread is one task") {
					return ToolReply("call-bash", "bash", map[string]any{"command": "printf 'two\\n' >> notes.txt"})
				}
				if strings.Contains(text, "Start the ledger task.") && !created {
					created = true
					return ToolReply("call-create", "create_task", map[string]any{
						"name": "Seal the ledger", "description": "Seal the ledger before Friday.",
					})
				}
				return TextReply("NO_RESPONSE")
			}
			steps := make([]Step, 512)
			for i := range steps {
				steps[i] = Step{Response: respond}
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey,
				"POLYMUX_VAULT_TEST_KEYS="+filepath.Join(home, "vaultkeys"))
			repo := workspaceRepo(t, home)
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
			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			call("configure", "PATCH", "/agents/"+bot.ID+"/configuration",
				fmt.Sprintf(`{"workspace":%q,"tools":["read","write","edit","bash"]}`, repo), 200)
			call("start", "POST", "/threads/"+bot.ID+"/messages", `{"id":"c-create","text":"Start the ledger task."}`, 202)
			awaitServeTurn(t, db, "c-create", "completed", "done")
			var task string
			for end := time.Now().Add(15 * time.Second); task == ""; time.Sleep(25 * time.Millisecond) {
				_ = db.QueryRow(`SELECT thread_id FROM task_threads ORDER BY rowid DESC LIMIT 1`).Scan(&task)
				if time.Now().After(end) {
					t.Fatalf("no task thread\nseen:\n%s", strings.Join(seen, "\n"))
				}
			}
			awaitServeTurn(t, db, "assign:"+task, "completed", "done")
			// The card is published after the turn, so wait for it.
			card := ""
			for end := time.Now().Add(15 * time.Second); card == ""; time.Sleep(50 * time.Millisecond) {
				rows, err := db.Query(`SELECT thread_id,COALESCE(json_extract(data,'$.parts'),'[]') FROM messages`)
				if err != nil {
					t.Fatal(err)
				}
				for rows.Next() {
					var thread, parts string
					if err := rows.Scan(&thread, &parts); err != nil {
						t.Fatal(err)
					}
					if strings.Contains(parts, `"name":"Changes.html"`) {
						where := "other thread"
						switch thread {
						case task:
							where = "task thread"
						case bot.ID:
							where = "chat thread"
						}
						card = where + ": " + parts
					}
				}
				rows.Close()
				if card == "" && time.Now().After(end) {
					t.Fatalf("%s: no diff card after the task turn\nseen:\n%s", bin.runtime, strings.Join(seen, "\n"))
				}
			}
			seen = append(seen, "card: "+masked(strings.ReplaceAll(card, task, "TASK")))
			entries, _ := os.ReadDir(filepath.Join(data, "worktrees"))
			var checkouts []string
			for _, entry := range entries {
				checkouts = append(checkouts, strings.ReplaceAll(strings.ReplaceAll(entry.Name(), bot.ID, "AGENT"), task, "TASK"))
			}
			sort.Strings(checkouts)
			seen = append(seen, fmt.Sprintf("checkouts: %v", checkouts))
			t.Logf("%s: %s", bin.runtime, strings.Join(seen[len(seen)-2:], " | "))
			process.stop(t)
			if err := emulator.DoneAllowExtra(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			compared := normalizeWorkspaceSeen(seen, home, bot.ID, "\x00none")
			if reference == nil {
				reference = compared
			} else if !reflect.DeepEqual(compared, reference) {
				t.Fatalf("Rust:\n%s\n\nGo:\n%s", strings.Join(compared, "\n"), strings.Join(reference, "\n"))
			}
		}) {
			return
		}
	}
}
