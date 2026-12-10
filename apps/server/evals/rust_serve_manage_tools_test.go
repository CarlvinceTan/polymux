//go:build unix

package evals

import (
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"testing"
)

// TestRustServeManageTools drives create_agent, delete_agent, create_group_chat, update_group_chat and
// organize_chats, the tools Go defers behind tool_search, through the same scripted calls on both servers:
// what the model reads back and what the server stored must match, for successes, refused arguments and
// the limits on who may do what.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeManageTools$' .
//
// dismissCard dismisses a question card.
func dismissCard(e *deferredEnv, thread, id string) string {
	return string(e.call("POST", "/threads/"+thread+"/messages/"+url.PathEscape(id)+"/answer", `{"optionID":"_dismissed"}`, 200))
}

func TestRustServeManageTools(t *testing.T) {
	learn := func(name, key string) func(e *deferredEnv) { return func(e *deferredEnv) { e.learn(name, key) } }
	skillDir := filepath.Join(t.TempDir(), "plan-trip")
	if err := os.MkdirAll(skillDir, 0o755); err != nil {
		t.Fatal(err)
	}
	skill := filepath.Join(skillDir, "SKILL.md")
	if err := os.WriteFile(skill, []byte("# Plan trips\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	pluginDir := filepath.Join(t.TempDir(), "hello")
	if err := os.MkdirAll(pluginDir, 0o755); err != nil {
		t.Fatal(err)
	}
	manifest := `{"name":"hello","title":"Hello","description":"Says hello.","symbol":"star","version":"1.0.0","kind":"scoped"}`
	if err := os.WriteFile(filepath.Join(pluginDir, "plugin.json"), []byte(manifest), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, "notes.txt"), []byte("hi"), 0o644); err != nil {
		t.Fatal(err)
	}
	unversioned := filepath.Join(t.TempDir(), "bare")
	if err := os.MkdirAll(unversioned, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(unversioned, "plugin.json"), []byte(`{"name":"bare","title":"Bare","description":"No version.","symbol":"star","kind":"scoped"}`), 0o644); err != nil {
		t.Fatal(err)
	}
	var sections []deferredCall
	for i := 0; i < 32; i++ {
		sections = append(sections, plain("organize_chats", map[string]any{"action": "create_section", "name": fmt.Sprintf("Rate %d", i)}))
	}
	scenarios := []deferredScenario{
		{label: "load", chat: "direct", calls: []deferredCall{
			plain("tool_search", map[string]any{"query": "create_agent delete_agent create_group_chat update_group_chat organize_chats", "limit": 5}),
			plain("tool_search", map[string]any{"query": "manage_integrations install_plugin", "limit": 5}),
		}},
		{label: "plugin", chat: "direct", calls: []deferredCall{
			plain("install_plugin", map[string]any{"path": "relative/folder"}),
			plain("install_plugin", map[string]any{"path": "/nowhere/plugin"}),
			plain("install_plugin", map[string]any{"path": unversioned}),
			plain("install_plugin", map[string]any{"path": pluginDir}),
			plain("install_plugin", map[string]any{"path": pluginDir}),
		}, after: func(e *deferredEnv) []string {
			var id string
			if err := e.db.QueryRow(`SELECT id FROM messages WHERE id LIKE 'install_plugin:%' ORDER BY rowid LIMIT 1`).Scan(&id); err != nil {
				return []string{"no card: " + err.Error()}
			}
			thread := e.ids["orchard"]
			answer := func(body string, want int) string {
				return string(e.call("POST", "/threads/"+thread+"/messages/"+url.PathEscape(id)+"/answer", body, want))
			}
			lines := []string{"install: " + answer(`{"optionID":"_install"}`, 200)}
			// The answer queues the turn that follows it, which streams run and tool events on its own clock; the cards
			// are dismissed only once it is over, or the dismissal's message.done and the run's updates interleave in
			// whatever order the two threads reach the database (on both servers).
			e.settle()
			lines = append(lines, "again: "+answer(`{"optionID":"_skip"}`, 409))
			lines = append(lines, "plugins: "+string(e.call("GET", "/plugins", "", 200)))
			_, err := os.Stat(filepath.Join(e.data, "plugins", "hello", "package", "plugin.json"))
			lines = append(lines, fmt.Sprintf("installed file: %v", err == nil))
			_, err = os.Stat(filepath.Join(e.data, "plugins", ".pending", "hello"))
			lines = append(lines, fmt.Sprintf("pending kept: %v", err == nil))
			// A card still waiting is dismissed by the next message, a race with the next turn's start on both servers.
			rows, err := e.db.Query(`SELECT id FROM messages WHERE id LIKE 'install_plugin:%' AND id != ? ORDER BY rowid`, id)
			if err != nil {
				return append(lines, "cards: "+err.Error())
			}
			var rest []string
			for rows.Next() {
				var other string
				if err := rows.Scan(&other); err == nil {
					rest = append(rest, other)
				}
			}
			rows.Close()
			for _, other := range rest {
				lines = append(lines, "dismiss: "+dismissCard(e, thread, other))
			}
			e.settle()
			return lines
		}},
		{label: "integrations", chat: "direct", calls: []deferredCall{
			plain("manage_integrations", map[string]any{"action": "list"}),
			plain("manage_integrations", map[string]any{"action": "mcp", "name": "docs", "url": "https://example.com/mcp"}),
			plain("manage_integrations", map[string]any{"action": "list"}),
			plain("manage_integrations", map[string]any{"action": "mcp", "name": "docs", "url": "https://example.com/mcp", "native_only": true}),
			plain("manage_integrations", map[string]any{"action": "mcp", "name": "bad_name", "url": "https://example.com/mcp"}),
			plain("manage_integrations", map[string]any{"action": "mcp", "name": "both", "url": "https://example.com/mcp", "command": "echo"}),
			plain("manage_integrations", map[string]any{"action": "mcp", "name": "query", "url": "https://example.com/mcp?token=1"}),
			plain("manage_integrations", map[string]any{"action": "mcp", "name": "local", "command": "echo", "args": []any{"hi"}, "env": map[string]any{"MODE": "x"}}),
			plain("manage_integrations", map[string]any{"action": "device", "name": "box", "host": "me@box.local"}),
			plain("manage_integrations", map[string]any{"action": "device", "name": "box", "host": "me@box.local"}),
			plain("manage_integrations", map[string]any{"action": "device", "name": "bad", "host": "has space"}),
			plain("manage_integrations", map[string]any{"action": "enable_cli"}),
			plain("manage_integrations", map[string]any{"action": "enable_cli"}),
			plain("manage_integrations", map[string]any{"action": "skill", "path": skill}),
			plain("manage_integrations", map[string]any{"action": "skill", "path": skill}),
			plain("manage_integrations", map[string]any{"action": "skill", "path": "relative.md"}),
			plain("manage_integrations", map[string]any{"action": "skill", "path": "/nowhere/missing.md"}),
			plain("manage_integrations", map[string]any{"action": "detach", "name": "docs"}),
			plain("manage_integrations", map[string]any{"action": "attach", "name": "docs"}),
			plain("manage_integrations", map[string]any{"action": "attach", "name": "nope"}),
			with("manage_integrations", map[string]any{"action": "skill", "path": skill, "agent_id": ref("notebook")}),
			with("manage_integrations", map[string]any{"action": "device", "name": "box", "host": "me@box.local", "agent_id": ref("notebook")}),
			plain("manage_integrations", map[string]any{"action": "skill", "path": skill, "agent_id": "nobody"}),
			plain("manage_integrations", map[string]any{"action": "list"}),
			plain("manage_integrations", map[string]any{"action": "remove", "name": "docs"}),
			plain("manage_integrations", map[string]any{"action": "remove", "name": "box"}),
			plain("manage_integrations", map[string]any{"action": "remove", "path": skill}),
			plain("manage_integrations", map[string]any{"action": "list"}),
		}},
		{label: "create", chat: "direct", calls: []deferredCall{
			plain("create_agent", map[string]any{"name": "Fern", "role": "travel planner", "prompt": "Plan trips."}),
			plain("create_agent", map[string]any{"role": "scribe"}),
			plain("create_agent", map[string]any{"name": "Cedar", "initial_task": "Say hi."}),
			plain("create_agent", map[string]any{"name": "   "}),
			plain("create_agent", map[string]any{"name": "Orchard"}),
			plain("create_agent", map[string]any{}),
		}, after: func(e *deferredEnv) []string { return nil }},
		{label: "delete", chat: "direct", prepare: learn("Fern", "fern"), calls: []deferredCall{
			plain("delete_agent", map[string]any{"agent_id": "nobody"}),
			with("delete_agent", map[string]any{"agent_id": ref("fern")}),
			with("delete_agent", map[string]any{"agent_id": ref("fern")}),
		}},
		{label: "group-create", chat: "direct", calls: []deferredCall{
			with("create_group_chat", map[string]any{"agent_ids": []any{ref("notebook")}}),
			with("create_group_chat", map[string]any{"agent_ids": []any{ref("notebook")}, "title": "Picnic"}),
			with("create_group_chat", map[string]any{"agent_ids": []any{ref("orchard")}}),
			plain("create_group_chat", map[string]any{"agent_ids": []any{"nobody"}}),
			with("create_group_chat", map[string]any{"agent_ids": []any{ref("notebook"), ref("notebook")}}),
		}},
		{label: "group-update", chat: "direct", calls: []deferredCall{
			with("update_group_chat", map[string]any{"chat_id": ref("garden"), "title": "Orchard Club"}),
			with("update_group_chat", map[string]any{"chat_id": ref("garden"), "agent_ids": []any{ref("orchard")}}),
			with("update_group_chat", map[string]any{"chat_id": ref("garden"), "agent_ids": []any{ref("orchard"), ref("notebook")}}),
			plain("update_group_chat", map[string]any{}),
			with("update_group_chat", map[string]any{"chat_id": ref("orchard"), "title": "Direct"}),
			plain("update_group_chat", map[string]any{"chat_id": "nope", "title": "Nope"}),
			with("update_group_chat", map[string]any{"chat_id": ref("garden"), "agent_ids": []any{"nobody"}}),
			plain("update_group_chat", map[string]any{"title": "Current"}),
		}},
		{label: "organize", chat: "direct", calls: append([]deferredCall{
			plain("organize_chats", map[string]any{"action": "list_sections"}),
			plain("organize_chats", map[string]any{"action": "create_section", "name": "Work"}),
			plain("organize_chats", map[string]any{"action": "create_section", "name": "Work"}),
			plain("organize_chats", map[string]any{"action": "create_section"}),
			with("organize_chats", map[string]any{"action": "pin_chat", "chat_id": ref("orchard")}),
			with("organize_chats", map[string]any{"action": "pin_chat", "chat_id": ref("orchard")}),
			with("organize_chats", map[string]any{"action": "unpin_chat", "chat_id": ref("orchard")}),
			with("organize_chats", map[string]any{"action": "move_chat", "chat_id": ref("orchard"), "section_id": nil}),
			plain("organize_chats", map[string]any{"action": "pin_chat", "chat_id": "nope"}),
			plain("organize_chats", map[string]any{"action": "rename_section", "section_id": "nope", "name": "x"}),
			plain("organize_chats", map[string]any{"action": "delete_section", "section_id": "nope"}),
			plain("organize_chats", map[string]any{"action": "reorder", "kind": "sections", "id": "a"}),
			plain("organize_chats", map[string]any{"action": "list_sections"}),
		}, sections...)},
		{label: "group-turn", chat: "group", calls: []deferredCall{
			with("create_group_chat", map[string]any{"agent_ids": []any{ref("notebook")}, "title": "From group"}),
			plain("create_agent", map[string]any{"name": "Birch", "role": "gardener"}),
			plain("update_group_chat", map[string]any{"title": "Garden Two"}),
			plain("organize_chats", map[string]any{"action": "list_sections"}),
		}},
		{label: "delete-peer", chat: "group", erases: "notebook", calls: []deferredCall{
			with("delete_agent", map[string]any{"agent_id": ref("notebook")}),
		}},
		{label: "delete-self", chat: "direct", erases: "orchard", calls: []deferredCall{
			with("delete_agent", map[string]any{"agent_id": ref("orchard")}),
		}},
	}
	runDeferredScenarios(t, scenarios, deferredOptions{})
}
