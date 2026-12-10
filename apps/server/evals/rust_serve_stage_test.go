//go:build unix

package evals

import (
	"encoding/json"
	"testing"
)

// TestRustServeStageEnded has the model call a checkpoint and then two more tools in one step: the checkpoint ends the
// stage, so Go's beforeTool refuses the rest with no tool row and no effect, and the turn ends there.
func TestRustServeStageEnded(t *testing.T) {
	batch := func(calls ...ScriptedTool) Response {
		return Response{Kind: "tool", ToolBatch: calls}
	}
	arguments := func(value map[string]any) string {
		encoded, _ := json.Marshal(value)
		return string(encoded)
	}
	codemodeScenario(t, nil, func(h *codemodeHandle) []Step {
		return []Step{Fixed(nil, batch(
			ScriptedTool{"stage-1", "manage_tasks", arguments(map[string]any{"action": "checkpoint", "goal": "Watch the orchard", "next": "Check the south row", "evidence": "Trees looked healthy", "after_seconds": 3600})},
			ScriptedTool{"stage-2", "bash", arguments(map[string]any{"command": "echo late"})},
			ScriptedTool{"stage-3", "send_to_user", arguments(map[string]any{"text": "Too late."})},
		))}
	}, func(h *codemodeHandle) {
		h.send("go", "Checkpoint the watch.")
		h.outcome("go")
	})
}
