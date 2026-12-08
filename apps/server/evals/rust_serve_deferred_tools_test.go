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
	"sync"
	"testing"
	"time"
)

// TestRustServeDeferredTools compares the tool list a turn declares as tool_search
// loads tools into it: Go keeps the rarely used tools out of every request until a search
// finds them, and a loaded tool stays on the conversation's list across turns and across
// a reopened session, while another conversation starts without it. A deferred tool the
// model calls without loading it runs all the same.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeDeferredTools$' .
// notPorted are the tools Go defers that the Rust server does not offer yet: each belongs to a
// port of its own (agents and groups, the chat list, integrations and plugins, media, saved
// secrets and the vault), so a comparison of what both offer leaves them out.
var notPorted = map[string]bool{
	"create_group_chat": true, "create_agent": true, "update_group_chat": true, "delete_agent": true,
	"organize_chats": true, "manage_integrations": true, "install_plugin": true, "generate_image": true,
	"generate_video": true, "list_secrets": true, "forget_secret": true, "write_secret": true,
	"vault_list": true, "vault_manage": true, "vault_import": true, "vault_reveal": true,
	"vault_request": true, "vault_write": true, "vault_fill": true, "vault_passkey": true,
}

// ported drops the tools that only Go offers.
func ported(names []string) []string {
	var kept []string
	for _, name := range names {
		if !notPorted[name] {
			kept = append(kept, name)
		}
	}
	return kept
}

// loadedLines are the tools a tool_search result lists, by name; the count and the descriptions
// of tools only Go has are not compared.
func loadedLines(text string) []string {
	var names []string
	for _, line := range strings.Split(text, "\n") {
		if name, _, ok := strings.Cut(strings.TrimPrefix(line, "- "), ": "); ok && strings.HasPrefix(line, "- ") {
			names = append(names, name)
		}
	}
	if len(names) == 0 {
		return []string{text}
	}
	return names
}

func TestRustServeDeferredTools(t *testing.T) {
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
			// last is the call ID of the newest tool result in the request, or "" when the newest
			// message is the user's.
			last := func(req *ChatRequest) string {
				if n := len(req.Messages); n > 0 && req.Messages[n-1].Role == "tool" {
					return req.Messages[n-1].ToolCallID
				}
				return ""
			}
			respond := func(req *ChatRequest) Response {
				names := declaredTools(t, req)
				if len(names) == 1 {
					return TextReply("Orchard here.")
				}
				id, text := last(req), lastUserText(req)
				names = ported(names)
				if id != "" {
					note("%s result: %s", id, strings.Join(ported(loadedLines(toolText(toolContent(req, id)))), " | "))
				}
				step := id
				if step == "" {
					for _, marker := range []string{"One.", "Two.", "Group.", "Three.", "Four."} {
						if strings.HasSuffix(strings.TrimSpace(text), marker) {
							step = marker
						}
					}
				}
				note("%s declares: %s", step, strings.Join(names, ","))
				switch step {
				case "One.":
					return ToolReply("ts1", "tool_search", map[string]any{"query": "external watcher source binding"})
				case "ts1":
					return ToolReply("ts2", "tool_search", map[string]any{"query": "project slug join leave shared memory"})
				case "ts2":
					return ToolReply("ts3", "tool_search", map[string]any{"query": "zzzzqqqq"})
				case "ts3":
					return ToolReply("d1", "manage_triggers", map[string]any{"action": "list"})
				case "Four.":
					return ToolReply("ts4", "tool_search", map[string]any{"query": "external watcher source binding"})
				case "ts4":
					return ToolReply("ts5", "tool_search", map[string]any{"query": "project slug join leave shared memory"})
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
			var bot, other struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			if err := json.Unmarshal(call("create other", "POST", "/agents", `{"name":"Notebook"}`, 201), &other); err != nil || other.ID == "" {
				t.Fatalf("create other: %v", err)
			}
			awaitServeTurn(t, db, "created:"+other.ID, "completed", "done")
			var group struct{ ID string }
			if err := json.Unmarshal(call("group", "POST", "/threads", fmt.Sprintf(`{"title":"Garden","agentIDs":[%q,%q]}`, bot.ID, other.ID), 201), &group); err != nil || group.ID == "" {
				t.Fatalf("group: %v", err)
			}
			send := func(id, thread, text string) {
				t.Helper()
				note("-- %s", id)
				call(id, "POST", "/threads/"+thread+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, id, text), 202)
				awaitServeTurn(t, db, id, "completed", "done")
			}
			send("m1", bot.ID, "One.")
			send("m2", bot.ID, "Two.")
			send("m3", group.ID, "@Orchard Group.")
			// A reopened session keeps what the conversation loaded.
			call("role", "PATCH", "/agents/"+bot.ID, `{"role":"Gardener"}`, 200)
			send("m4", bot.ID, "Three.")
			send("m5", bot.ID, "Four.")
			send("m6", bot.ID, "Three.")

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
