//go:build unix

package evals

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"
	"time"
)

// TestRustServeCodemodeGroupRemoval gives two bots the same MCP server, runs a group turn that calls it for each, then
// takes one bot out of the group with PATCH /threads/{id}. Go closes a removed member's session when the group's next
// turn starts, not when the member list changes, so the removed member's server ends then and the other keeps running.
// The wrapper around the server records which bot's folder each process started in and when it ended.
func TestRustServeCodemodeGroupRemoval(t *testing.T) {
	var orchard, notebook, group string
	name := func(text string) string {
		return strings.NewReplacer(orchard, "ORCHARD", notebook, "NOTEBOOK", group, "GROUP").Replace(text)
	}
	codemodeScenario(t, func(python, fixture, logPath string) string {
		script := fmt.Sprintf("%s %s stdio %s; echo \"closed $(basename \"$PWD\")\" >> %s", python, fixture, logPath, logPath+".exit")
		return fmt.Sprintf(`{"name":"docs","command":"sh","args":["-c",%q]}`, script)
	}, func(h *codemodeHandle) []Step {
		turn := func(label, id, text string) []Step {
			return []Step{
				Fixed(nil, ToolReply(id, "codemode", map[string]any{"code": "return (await tools.docs__echo({text: '" + text + "'})).content[0].text;"})),
				Fixed(func(req *ChatRequest) error {
					h.record("%s: %s", label, codemodeText(toolText(toolContent(req, id))))
					return nil
				}, TextReply(label+" done.")),
			}
		}
		steps := []Step{Fixed(nil, TextReply("Notebook here."))}
		steps = append(steps, turn("orchard", "a1", "from orchard")...)
		steps = append(steps, turn("notebook", "b1", "from notebook")...)
		return append(steps, Fixed(nil, TextReply("Only orchard.")))
	}, func(h *codemodeHandle) {
		exits := func() string { return name(strings.TrimSpace(codemodeLines(h.logPath + ".exit"))) }
		orchard = h.bot
		var bot struct{ ID string }
		if err := json.Unmarshal(h.call("POST", "/agents", `{"name":"Notebook","role":"Writer"}`, 201), &bot); err != nil || bot.ID == "" {
			t.Fatalf("create: %v", err)
		}
		notebook = bot.ID
		awaitServeTurn(t, h.db, "created:"+notebook, "completed", "done")
		h.call("PATCH", "/agents/"+notebook+"/mcp/docs", `{"enabled":true}`, 200)
		var made struct{ ID string }
		if err := json.Unmarshal(h.call("POST", "/threads", fmt.Sprintf(`{"title":"Garden","agentIDs":[%q,%q]}`, orchard, notebook), 201), &made); err != nil || made.ID == "" {
			t.Fatalf("group: %v", err)
		}
		group = made.ID
		h.call("POST", "/threads/"+group+"/messages", `{"id":"all","text":"@everyone Use the tools."}`, 202)
		awaitJob(h.t, h.db, "all")
		h.record("after the first turn: %q", exits())
		h.call("PATCH", "/threads/"+group, fmt.Sprintf(`{"agentIDs":[%q]}`, orchard), 200)
		time.Sleep(500 * time.Millisecond)
		h.record("after the member change: %q", exits())
		h.call("POST", "/threads/"+group+"/messages", `{"id":"again","text":"@Orchard Again."}`, 202)
		awaitJob(h.t, h.db, "again")
		for end := time.Now().Add(10 * time.Second); !strings.Contains(exits(), "NOTEBOOK") && time.Now().Before(end); time.Sleep(50 * time.Millisecond) {
		}
		time.Sleep(300 * time.Millisecond)
		h.record("after the next turn: %q", exits())
	})
}
