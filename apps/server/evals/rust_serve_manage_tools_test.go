//go:build unix

package evals

import (
	"fmt"
	"testing"
)

// TestRustServeManageTools drives create_agent, delete_agent, create_group_chat, update_group_chat and
// organize_chats, the tools Go defers behind tool_search, through the same scripted calls on both servers:
// what the model reads back and what the server stored must match, for successes, refused arguments and
// the limits on who may do what.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeManageTools$' .
func TestRustServeManageTools(t *testing.T) {
	learn := func(name, key string) func(e *deferredEnv) { return func(e *deferredEnv) { e.learn(name, key) } }
	var sections []deferredCall
	for i := 0; i < 32; i++ {
		sections = append(sections, plain("organize_chats", map[string]any{"action": "create_section", "name": fmt.Sprintf("Rate %d", i)}))
	}
	scenarios := []deferredScenario{
		{label: "load", chat: "direct", calls: []deferredCall{
			plain("tool_search", map[string]any{"query": "create_agent delete_agent create_group_chat update_group_chat organize_chats", "limit": 5}),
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
