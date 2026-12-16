//go:build unix

package evals

import (
	"encoding/json"
	"fmt"
	"sort"
	"strings"
	"testing"
)

// TestRustServeToolValidation sends every tool calls whose arguments its schema refuses (a field missing, of the
// wrong type, too long, out of range, unknown) and a few that only need coercing, to both servers: the model must
// read the same refusal, and what a coerced call did must match.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeToolValidation$' .
func TestRustServeToolValidation(t *testing.T) {
	scenarios := []deferredScenario{
		{label: "load", chat: "direct", quiet: true, calls: []deferredCall{
			plain("tool_search", map[string]any{"query": "vault secret credential", "limit": 30}),
			plain("tool_search", map[string]any{"query": "create_agent delete_agent create_group_chat update_group_chat organize_chats", "limit": 30}),
			plain("tool_search", map[string]any{"query": "manage_integrations install_plugin generate_image generate_video manage_projects manage_triggers", "limit": 30}),
		}},
	}
	// One scenario per tool, in name order: the tools are only known once the first turn has loaded them.
	const slots = 60
	for slot := 0; slot < slots; slot++ {
		slot := slot
		scenarios = append(scenarios, deferredScenario{label: fmt.Sprintf("refuse %d", slot), chat: "direct", quiet: true, bot: fmt.Sprintf("Slot%02d", slot),
			build: func(e *deferredEnv) []deferredCall {
				e.schemaMu.Lock()
				var names []string
				for name := range e.schemas {
					names = append(names, name)
				}
				schemas := e.schemas
				e.schemaMu.Unlock()
				sort.Strings(names)
				if slot >= len(names) {
					return nil
				}
				name := names[slot]
				var schema map[string]any
				if err := json.Unmarshal(schemas[name], &schema); err != nil {
					t.Fatal(err)
				}
				// The bot is new, so a deferred tool is loaded before it is called.
				calls := []deferredCall{plain("tool_search", map[string]any{"query": name, "limit": 1})}
				for _, args := range badCalls(schema) {
					if len(calls) >= 24 {
						break
					}
					calls = append(calls, plain(name, args))
				}
				return calls
			}})
	}
	// handoff_agent is declared only in a group chat.
	scenarios = append(scenarios,
		deferredScenario{label: "group probe", chat: "group", quiet: true},
		deferredScenario{label: "refuse handoff", chat: "group", quiet: true, build: func(e *deferredEnv) []deferredCall {
			e.schemaMu.Lock()
			raw, ok := e.schemas["handoff_agent"]
			e.schemaMu.Unlock()
			if !ok {
				t.Error("a group turn did not declare handoff_agent")
				return nil
			}
			var schema map[string]any
			if err := json.Unmarshal(raw, &schema); err != nil {
				t.Fatal(err)
			}
			var calls []deferredCall
			for _, args := range badCalls(schema) {
				calls = append(calls, plain("handoff_agent", args))
			}
			return calls
		}},
	)
	scenarios = append(scenarios,
		// A new bot has loaded nothing yet, so a search shows its limit was coerced.
		deferredScenario{label: "coerce", chat: "direct", bot: "Coercer", calls: []deferredCall{
			plain("tool_search", map[string]any{"query": "vault", "limit": "2"}),
			plain("tool_search", map[string]any{"query": "vault", "limit": " 0x2 "}),
			plain("tool_search", map[string]any{"query": "vault", "limit": 2.0}),
			plain("tool_search", map[string]any{"query": 7}),
			plain("tool_search", map[string]any{"query": true, "limit": nil}),
			plain("tool_search", map[string]any{"query": "vault", "limit": "two"}),
			plain("tool_search", map[string]any{"query": "vault", "limit": []any{2}}),
			plain("tool_search", map[string]any{"query": "organize_chats create_agent create_group_chat", "limit": "5"}),
			plain("organize_chats", map[string]any{"action": "create_section", "name": 7}),
			plain("organize_chats", map[string]any{"action": "create_section", "name": "Seven", "after_section_id": nil}),
			plain("create_agent", map[string]any{"name": 8, "role": true, "prompt": 3.5}),
			plain("create_group_chat", map[string]any{"title": 9, "agent_ids": "missing-id"}),
		}},
	)
	runDeferredScenarios(t, scenarios, deferredOptions{})
}

// badCalls builds calls a schema refuses whatever else the call holds, so none of them can run the tool: each
// property wrong in a way no coercion repairs, each limit crossed, two properties wrong at once, the unknown field
// and the missing ones.
func badCalls(schema map[string]any) []map[string]any {
	properties, _ := schema["properties"].(map[string]any)
	var names []string
	for name := range properties {
		names = append(names, name)
	}
	sort.Strings(names)
	var required []string
	if list, ok := schema["required"].([]any); ok {
		for _, item := range list {
			required = append(required, item.(string))
		}
	}
	var out []map[string]any
	if len(required) > 0 {
		out = append(out, map[string]any{})
		out = append(out, map[string]any{"zz_unknown": map[string]any{"k": 1}, "aa_unknown": []any{1, "two", nil, 3.5}})
	}
	var bad []string
	for _, name := range names {
		property, _ := properties[name].(map[string]any)
		for _, value := range wrongValues(property) {
			out = append(out, map[string]any{name: value})
			if len(bad) == 0 || bad[len(bad)-1] != name {
				bad = append(bad, name)
			}
		}
	}
	if len(bad) >= 2 {
		first, second := properties[bad[0]].(map[string]any), properties[bad[1]].(map[string]any)
		out = append(out, map[string]any{bad[1]: wrongValues(second)[0], bad[0]: wrongValues(first)[0]})
	}
	if len(bad) >= 1 {
		property := properties[bad[0]].(map[string]any)
		out = append(out, map[string]any{"zz_unknown": 1, bad[0]: wrongValues(property)[0], "aa_unknown": "x"})
	}
	return out
}

// wrongValues are values the property's schema refuses even after coercion.
func wrongValues(property map[string]any) []any {
	var out []any
	kind, _ := property["type"].(string)
	if list, ok := property["type"].([]any); ok && len(list) > 0 {
		kind, _ = list[0].(string)
		out = append(out, map[string]any{"k": 1})
	}
	switch kind {
	case "string", "number", "integer", "boolean":
		out = append(out, map[string]any{"k": 1, "j": []any{true}})
	case "object":
		out = append(out, "text", []any{1})
	}
	if limit, ok := property["maxLength"].(float64); ok && limit <= 1000 {
		out = append(out, strings.Repeat("x", int(limit)+1))
	}
	if limit, ok := property["minLength"].(float64); ok && limit > 0 {
		out = append(out, "")
	}
	if limit, ok := property["minimum"].(float64); ok {
		out = append(out, limit-1)
	}
	if limit, ok := property["maximum"].(float64); ok {
		out = append(out, limit+1)
	}
	if list, ok := property["enum"].([]any); ok && len(list) > 0 {
		out = append(out, "zz_not_listed")
	}
	if kind == "array" {
		if limit, ok := property["maxItems"].(float64); ok {
			items := make([]any, int(limit)+1)
			for i := range items {
				items[i] = "x"
			}
			out = append(out, items)
		}
		if limit, ok := property["minItems"].(float64); ok && limit > 0 {
			out = append(out, []any{})
		}
		if item, ok := property["items"].(map[string]any); ok && item["type"] == "string" {
			out = append(out, []any{map[string]any{"k": 1}})
		}
	}
	return out
}
