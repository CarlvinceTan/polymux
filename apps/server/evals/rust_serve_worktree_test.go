//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strings"
	"testing"
	"time"
)

// TestRustServeWorktree compares how a bot's workspace is checked out between
// Go and Rust: its tools run in a detached worktree of origin/dev under the
// data directory, a folder that is not a repository ends the turn with
// "Can't open repo", and deleting the bot removes a clean checkout but keeps one
// with commits that were never integrated.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeWorktree$' .
func TestRustServeWorktree(t *testing.T) {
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
			intro := Fixed(func(req *ChatRequest) error { return nil }, TextReply("Here."))
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				// Clean: its tools work in a checkout of origin/dev.
				intro,
				Fixed(func(req *ChatRequest) error { return nil },
					ToolReply("c1", "bash", map[string]any{"command": "pwd; git rev-parse --abbrev-ref HEAD; git log --format=%s; ls; git remote"})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, "clean bash: "+toolContent(req, "c1"))
					return nil
				}, TextReply("Clean done.")),
				// Local: a commit that was never integrated.
				intro,
				Fixed(func(req *ChatRequest) error { return nil },
					ToolReply("l1", "bash", map[string]any{"command": "echo local > local.txt && git add local.txt && git -c user.email=a@example.com -c user.name=a commit -qm local && git log --format=%s"})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, "local bash: "+toolContent(req, "l1"))
					return nil
				}, TextReply("Local done.")),
				// Dirty: an uncommitted file.
				intro,
				Fixed(func(req *ChatRequest) error { return nil },
					ToolReply("d1", "bash", map[string]any{"command": "echo dirty > made.txt"})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, "dirty bash: "+toolContent(req, "d1"))
					return nil
				}, TextReply("Dirty done.")),
				// Broken: the workspace is not a repository, so no model request is made.
				intro,
				// Group: a member with a workspace works in a checkout named for the group.
				intro,
				intro,
				Fixed(func(req *ChatRequest) error { return nil },
					ToolReply("g1", "bash", map[string]any{"command": "pwd; git rev-parse --abbrev-ref HEAD"})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, "group bash: "+toolContent(req, "g1"))
					return nil
				}, TextReply("Group done.")),
			}}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey, "POLYMUX_VAULT_TEST_KEYS="+filepath.Join(t.TempDir(), "keys"))
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			repo := workspaceRepo(t, home)
			plain := filepath.Join(home, "plain")
			if err := os.MkdirAll(plain, 0o755); err != nil {
				t.Fatal(err)
			}
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 20 * time.Second}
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
				seen = append(seen, fmt.Sprintf("%s: %d", label, resp.StatusCode))
				var page strings.Builder
				buf := make([]byte, 4096)
				for {
					n, err := resp.Body.Read(buf)
					page.Write(buf[:n])
					if err != nil {
						break
					}
				}
				return []byte(page.String())
			}
			create := func(name string) string {
				var bot struct{ ID string }
				if err := json.Unmarshal(call("create "+name, "POST", "/agents", fmt.Sprintf(`{"name":%q,"role":"Keeper"}`, name), 201), &bot); err != nil || bot.ID == "" {
					t.Fatalf("create: %v", err)
				}
				awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
				return bot.ID
			}
			agents := map[string]string{}
			checkouts := func() []string {
				entries, _ := os.ReadDir(filepath.Join(data, "worktrees"))
				var names []string
				for _, e := range entries {
					name := e.Name()
					for label, id := range agents {
						name = strings.ReplaceAll(name, id, label)
					}
					names = append(names, name)
				}
				sort.Strings(names)
				return names
			}
			run := func(name, workspace, id, text string, status, job string) {
				bot := agents[name]
				call("configure "+name, "PATCH", "/agents/"+bot+"/configuration",
					fmt.Sprintf(`{"workspace":%q,"tools":["read","write","edit","bash"]}`, workspace), 200)
				call("send "+name, "POST", "/threads/"+bot+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, id, text), 202)
				awaitServeTurn(t, db, id, status, job)
			}
			agents["clean"] = create("Clean")
			run("clean", repo, "clean-turn", "Look around.", "completed", "done")
			seen = append(seen, fmt.Sprintf("checkouts: %v", checkouts()))
			call("delete clean", "DELETE", "/agents/"+agents["clean"], "", 200)
			seen = append(seen, fmt.Sprintf("after deleting clean: %v", checkouts()))
			agents["local"] = create("Local")
			run("local", repo, "local-turn", "Commit something.", "completed", "done")
			call("delete local", "DELETE", "/agents/"+agents["local"], "", 200)
			seen = append(seen, fmt.Sprintf("after deleting local: %v", checkouts()))
			agents["dirty"] = create("Dirty")
			run("dirty", repo, "dirty-turn", "Leave a file.", "completed", "done")
			call("delete dirty", "DELETE", "/agents/"+agents["dirty"], "", 200)
			seen = append(seen, fmt.Sprintf("after deleting dirty: %v", checkouts()))
			agents["broken"] = create("Broken")
			run("broken", plain, "broken-turn", "Open the folder.", "failed", "done")
			var code, message, summary, status string
			if err := db.QueryRow(`SELECT json_extract(r.data,'$.error.code'),json_extract(r.data,'$.error.message'),json_extract(r.data,'$.summary'),
				COALESCE((SELECT json_extract(m.data,'$.status') FROM messages m WHERE m.id='reply:'||r.id),'') FROM runs r WHERE r.job_id='broken-turn'`).Scan(&code, &message, &summary, &status); err != nil {
				t.Fatal(err)
			}
			seen = append(seen, fmt.Sprintf("broken: %s | %s | %s | %s", code, message, summary, status))
			// A group member's checkout is named for the group and goes with it.
			agents["groupA"] = create("Gardener")
			agents["groupB"] = create("Planter")
			call("configure group member", "PATCH", "/agents/"+agents["groupA"]+"/configuration",
				fmt.Sprintf(`{"workspace":%q,"tools":["read","write","edit","bash"]}`, repo), 200)
			var group struct{ ID string }
			if err := json.Unmarshal(call("create group", "POST", "/threads",
				fmt.Sprintf(`{"title":"Garden","agentIDs":[%q,%q]}`, agents["groupA"], agents["groupB"]), 201), &group); err != nil || group.ID == "" {
				t.Fatalf("group: %v", err)
			}
			agents["group"] = group.ID
			call("group send", "POST", "/threads/"+group.ID+"/messages", `{"id":"group-turn","text":"@Gardener Look around."}`, 202)
			for end := time.Now().Add(20 * time.Second); ; time.Sleep(25 * time.Millisecond) {
				var state string
				if err := db.QueryRow(`SELECT state FROM jobs WHERE id='group-turn'`).Scan(&state); err == nil && state == "done" {
					break
				}
				if time.Now().After(end) {
					t.Fatal("the group turn did not finish")
				}
			}
			seen = append(seen, fmt.Sprintf("group checkouts: %v", checkouts()))
			call("delete group", "DELETE", "/threads/"+group.ID, "", 200)
			seen = append(seen, fmt.Sprintf("after deleting group: %v", checkouts()))
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("emulator: %s", strings.Join(fails, " | "))
			}
			process.stop(t)
			compared := normalizeWorkspaceSeen(seen, home, "\x00", "\x00")
			for id, name := range agents {
				for i := range compared {
					compared[i] = strings.ReplaceAll(compared[i], name, "AGENT-"+id)
				}
			}
			if reference == nil {
				reference = compared
			} else if !reflect.DeepEqual(compared, reference) {
				for i := range min(len(compared), len(reference)) {
					if compared[i] != reference[i] {
						t.Errorf("Rust = %q\nGo = %q", compared[i], reference[i])
					}
				}
				t.Fatalf("recorded %d vs %d", len(compared), len(reference))
			}
			t.Logf("seen:\n%s", strings.Join(compared, "\n"))
		}) {
			return
		}
	}
}
