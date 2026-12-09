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
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

// TestRustServeSessionReopen compares which changes make a conversation open a new
// session, which is visible through its checkout: Go prepares the checkout when a session
// opens, so a change that reopens the session brings back a checkout that went missing
// and a change that does not leaves it missing. The keys are Go's: the bot's revision (a
// new name, role, prompt, delegation, workspace, model, reasoning or configuration, not an
// avatar), the model, the MCP scope the bot sees, the connections devices allow, and the
// session's own health, which an external agent's child turn never reuses.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeSessionReopen$' .
func TestRustServeSessionReopen(t *testing.T) {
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
			mcpFixture := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				var request struct {
					ID     any    `json:"id"`
					Method string `json:"method"`
				}
				if json.NewDecoder(r.Body).Decode(&request) != nil || request.ID == nil {
					w.WriteHeader(http.StatusAccepted)
					return
				}
				result := map[string]any{}
				switch request.Method {
				case "initialize":
					w.Header().Set("Mcp-Session-Id", "session-1")
					result = map[string]any{"protocolVersion": "2025-06-18", "capabilities": map[string]any{"tools": map[string]any{}}, "serverInfo": map[string]any{"name": "fixture", "version": "1"}}
				case "tools/list":
					result = map[string]any{"tools": []any{}}
				}
				w.Header().Set("Content-Type", "application/json")
				_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": request.ID, "result": result})
			}))
			t.Cleanup(mcpFixture.Close)
			respond := func(req *ChatRequest) Response {
				if len(declaredTools(t, req)) == 1 {
					return TextReply("Orchard here.")
				}
				return TextReply("Done.")
			}
			steps := make([]Step, 128)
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
				page, _ := io.ReadAll(resp.Body)
				return page
			}
			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			var group struct{ ID string }
			other := struct{ ID string }{}
			if err := json.Unmarshal(call("create other", "POST", "/agents", `{"name":"Notebook"}`, 201), &other); err != nil || other.ID == "" {
				t.Fatalf("create other: %v", err)
			}
			awaitServeTurn(t, db, "created:"+other.ID, "completed", "done")
			configure := func(body string) { call("configure", "PATCH", "/agents/"+bot.ID+"/configuration", body, 200) }
			workspace := fmt.Sprintf(`"workspace":%q`, repo)
			configure("{" + workspace + `,"tools":["read","write","edit","bash"]}`)
			if err := json.Unmarshal(call("group", "POST", "/threads", fmt.Sprintf(`{"title":"Garden","agentIDs":[%q,%q]}`, bot.ID, other.ID), 201), &group); err != nil || group.ID == "" {
				t.Fatalf("group: %v", err)
			}
			checkouts := map[string]string{
				"direct": filepath.Join(data, "worktrees", bot.ID+"--"+bot.ID),
				"group":  filepath.Join(data, "worktrees", bot.ID+"--"+group.ID),
			}
			sent := 0
			// turn sends one message, after the checkout is removed, and records whether
			// the turn prepared it again.
			turn := func(chat, label string) {
				t.Helper()
				sent++
				id := fmt.Sprintf("m%d", sent)
				thread, text := bot.ID, "Look."
				if chat == "group" {
					thread, text = group.ID, "@Orchard Look."
				}
				if err := os.RemoveAll(checkouts[chat]); err != nil {
					t.Fatal(err)
				}
				if out, err := exec.Command("git", "-C", repo, "worktree", "prune").CombinedOutput(); err != nil {
					t.Fatalf("prune: %v %s", err, out)
				}
				call("message", "POST", "/threads/"+thread+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, id, text), 202)
				// A session that reopens prepares the checkout again; one that stays open
				// never looks at it.
				var status, code, message string
				for end := time.Now().Add(12 * time.Second); ; time.Sleep(40 * time.Millisecond) {
					err := db.QueryRowContext(t.Context(), `SELECT r.status,COALESCE(json_extract(r.data,'$.error.code'),''),COALESCE(json_extract(r.data,'$.error.message'),'') FROM jobs j JOIN runs r ON r.job_id=j.id WHERE j.id=? AND j.state='done'`, id).Scan(&status, &code, &message)
					if err == nil && status != "running" && status != "" {
						break
					}
					if time.Now().After(end) {
						t.Fatalf("%s %s: turn %s never settled (%v)", chat, label, id, err)
					}
				}
				_, statErr := os.Stat(checkouts[chat])
				seen = append(seen, fmt.Sprintf("%s %s: %s %s %q reopened=%t", chat, label, status, code, message, statErr == nil))
			}
			both := func(label string) {
				turn("direct", label)
				turn("group", label)
			}
			// The first turn opens the session; a turn on it changes nothing.
			both("first")
			both("repeat")

			call("avatar", "PATCH", "/agents/"+bot.ID+"/avatar", `{"shape":"galet","color":"encre","expression":"neutre","followCursor":true,"animates":true,"playSequence":false}`, 200)
			both("avatar")
			call("role", "PATCH", "/agents/"+bot.ID, `{"role":"Gardener"}`, 200)
			both("role")
			call("name", "PATCH", "/agents/"+bot.ID, `{"name":"Orchard Two"}`, 200)
			both("name")
			call("prompt", "PATCH", "/agents/"+bot.ID, `{"prompt":"Water the trees."}`, 200)
			both("prompt")
			call("role away", "PATCH", "/agents/"+bot.ID, `{"role":"Waterer"}`, 200)
			call("role back", "PATCH", "/agents/"+bot.ID, `{"role":"Gardener"}`, 200)
			both("role changed and restored")
			call("same role", "PATCH", "/agents/"+bot.ID, `{"role":"Gardener"}`, 200)
			both("same role")
			configure("{" + workspace + `,"tools":["read","write","edit","bash"]}`)
			both("same configuration")
			configure("{" + workspace + `,"tools":["read","write","edit","bash","ls"]}`)
			both("tools")

			// The MCP scope: a shared server nobody has bound, one bound, a changed
			// definition of it, one switched off, one hidden.
			call("share", "POST", "/mcp/servers", `{"name":"notes","url":"http://127.0.0.1:9/mcp"}`, 200)
			both("share")
			call("bind", "PATCH", "/agents/"+bot.ID+"/mcp/notes", `{"enabled":true}`, 200)
			both("bind")
			call("bind again", "PATCH", "/agents/"+bot.ID+"/mcp/notes", `{"enabled":true}`, 200)
			both("bind again")
			call("update shared", "POST", "/mcp/servers", `{"name":"notes","url":"http://127.0.0.1:9/mcp2"}`, 200)
			both("update shared")
			call("update shared again", "POST", "/mcp/servers", `{"name":"notes","url":"http://127.0.0.1:9/mcp2"}`, 200)
			both("update shared again")
			call("disable", "PATCH", "/agents/"+bot.ID+"/mcp/notes", `{"enabled":false}`, 200)
			both("disable")
			call("hide", "PATCH", "/agents/"+bot.ID+"/mcp/notes", `{"hidden":true}`, 200)
			both("hide")
			// A connection that answers keeps its session open; one that does not leaves a
			// degraded session the next turn reopens.
			call("reachable", "POST", "/mcp/servers", `{"name":"notes","url":"`+mcpFixture.URL+`/mcp"}`, 200)
			call("rebind", "PATCH", "/agents/"+bot.ID+"/mcp/notes", `{"hidden":false,"enabled":true}`, 200)
			both("reachable")
			both("reachable again")
			call("other bound", "PATCH", "/agents/"+other.ID+"/mcp/notes", `{"enabled":true}`, 200)
			both("another bot's binding")

			// A binding that names a connection nobody shares (a shared connection can be
			// bound only while it exists, so the row is written directly) fails the turn
			// and opens nothing, and the next turn after it is cleared opens a session.
			writer, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer writer.Close()
			if _, err := writer.Exec(`INSERT INTO mcp_bindings(agent_id,name,enabled,hidden) VALUES(?,?,1,0)`, bot.ID, "ghost"); err != nil {
				t.Fatal(err)
			}
			both("unknown binding")
			both("unknown binding again")
			if _, err := writer.Exec(`DELETE FROM mcp_bindings WHERE agent_id=? AND name=?`, bot.ID, "ghost"); err != nil {
				t.Fatal(err)
			}
			both("unknown binding cleared")

			// The connections devices allow.
			call("device", "PUT", "/client", `{"platform":"ios","timezone":"Europe/London","capabilities":["location"]}`, 200)
			both("location allowed")
			call("device again", "PUT", "/client", `{"platform":"ios","timezone":"Asia/Tokyo","capabilities":["location"]}`, 200)
			both("same allowance")
			call("device more", "PUT", "/client", `{"platform":"ios","timezone":"Asia/Tokyo","capabilities":["alarms","location"]}`, 200)
			both("alarms added")
			call("device none", "PUT", "/client", `{"platform":"ios","timezone":"Asia/Tokyo","capabilities":[]}`, 200)
			both("all withdrawn")

			process.stop(t)
			if reference == nil {
				reference = seen
			} else if !reflect.DeepEqual(seen, reference) {
				t.Fatalf("Rust:\n%s\n\nGo:\n%s", strings.Join(seen, "\n"), strings.Join(reference, "\n"))
			}
			t.Logf("%s:\n%s", bin.runtime, strings.Join(seen, "\n"))
		}) {
			return
		}
	}
}
