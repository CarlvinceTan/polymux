//go:build unix

package evals

import (
	"encoding/json"
	"fmt"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"
)

// TestRustServeGateDelegation binds a gate plugin to one bot's chat and has that bot delegate with the task tool and
// message another bot: the plugin is asked about the child's tool call and about the peer's, and the test compares which
// chat and which bot each question names.
func TestRustServeGateDelegation(t *testing.T) {
	marketURL := guardMarket(t)
	if _, err := exec.LookPath("python3"); err != nil {
		t.Skip("python3 is needed for the plugin service")
	}
	var notebook string
	var mu sync.Mutex
	sent := map[string]bool{}
	reset := func() {
		mu.Lock()
		defer mu.Unlock()
		sent, notebook = map[string]bool{}, ""
	}
	respond := func(h *codemodeHandle) func(req *ChatRequest) Response {
		return func(req *ChatRequest) Response {
			text := requestText(req)
			mu.Lock()
			defer mu.Unlock()
			if len(declaredTools(t, req)) == 1 {
				if strings.Contains(systemPrompt(req), `"Name":"Orchard"`) {
					return TextReply("Orchard here.")
				}
				return TextReply("Notebook here.")
			}
			child := strings.Contains(text, "Count the ripe plums.") && !strings.Contains(text, "Private parent context")
			peer := strings.Contains(systemPrompt(req), `"Name":"Notebook"`) && strings.Contains(text, "Is the ledger settled?")
			if child || peer {
				if answered(req, "bash") {
					if child {
						return TextReply("Child found three ripe plums.")
					}
					return TextReply("Peer answered.")
				}
				return ToolReply("call-bash", "bash", map[string]any{"command": "echo hi"})
			}
			if !strings.Contains(systemPrompt(req), `"Name":"Orchard"`) {
				return TextReply("NO_RESPONSE")
			}
			switch {
			case answered(req, "message_agent"):
				return TextReply("Asked Notebook about the ledger.")
			case answered(req, "task"):
				return TextReply("Parent continued.")
			}
			latest, at := "", -1
			for _, marker := range []string{"Private parent context", "Send a message to Notebook."} {
				if index := strings.LastIndex(text, marker); index > at {
					latest, at = marker, index
				}
			}
			if latest != "" && sent[latest] {
				return TextReply("NO_RESPONSE")
			}
			sent[latest] = true
			switch latest {
			case "Private parent context":
				return ToolReply("call-task", "task", map[string]any{"action": "run", "prompt": "Count the ripe plums."})
			case "Send a message to Notebook.":
				return ToolReply("call-peer", "message_agent", map[string]any{"agent_id": notebook, "intent": "question", "message": "Is the ledger settled?"})
			}
			return TextReply("NO_RESPONSE")
		}
	}
	codemodeScenarioWith(t, []string{"POLYMUX_PLUGIN_INDEX=" + marketURL + "/index.json"}, nil, func(h *codemodeHandle) []Step {
		reset()
		steps := make([]Step, 10)
		for i := range steps {
			steps[i] = Step{Response: respond(h)}
		}
		return steps
	}, func(h *codemodeHandle) {
		if code := h.status("POST", "/plugins", `{"name":"guard"}`); code != 202 {
			h.t.Fatalf("install: HTTP %d", code)
		}
		for end := time.Now().Add(15 * time.Second); ; time.Sleep(50 * time.Millisecond) {
			if h.status("GET", "/plugins/guard/api/ping", "") == 200 {
				break
			}
			if time.Now().After(end) {
				h.t.Fatal("the plugin service never answered")
			}
		}
		var other struct{ ID string }
		if err := json.Unmarshal(h.call("POST", "/agents", `{"name":"Notebook"}`, 201), &other); err != nil || other.ID == "" {
			h.t.Fatalf("create: %v", err)
		}
		mu.Lock()
		notebook = other.ID
		mu.Unlock()
		awaitServeTurn(h.t, h.db, "created:"+other.ID, "completed", "done")
		h.call("PATCH", "/plugins/guard", fmt.Sprintf(`{"chats":[%q]}`, h.bot), 200)
		h.send("c-task", "Private parent context")
		for end := time.Now().Add(10 * time.Second); ; time.Sleep(25 * time.Millisecond) {
			var running int
			if err := h.db.QueryRow(`SELECT count(*) FROM runs WHERE json_extract(data,'$.trigger')='child'
				AND status NOT IN('completed','failed','cancelled','interrupted')`).Scan(&running); err == nil && running == 0 {
				break
			}
			if time.Now().After(end) {
				h.t.Fatal("the child did not finish")
			}
		}
		h.call("POST", "/threads/"+h.bot+"/messages", `{"id":"c-peer","text":"Send a message to Notebook."}`, 202)
		for end := time.Now().Add(20 * time.Second); ; time.Sleep(25 * time.Millisecond) {
			var pending, followUps int
			_ = h.db.QueryRow(`SELECT count(*) FROM jobs WHERE state IN('queued','running')`).Scan(&pending)
			_ = h.db.QueryRow(`SELECT count(*) FROM jobs WHERE id LIKE 'followup:%'`).Scan(&followUps)
			if pending == 0 && followUps > 0 {
				break
			}
			if time.Now().After(end) {
				rows, _ := h.db.Query(`SELECT id,state FROM jobs`)
				for rows.Next() {
					var id, state string
					_ = rows.Scan(&id, &state)
					h.t.Logf("job %s %s", masked(id), state)
				}
				h.t.Logf("gate: %s", codemodeLines(filepath.Join(h.home, "data", "plugins", "guard", "data", "gate.log")))
				h.t.Fatal("the peer follow-up never started")
			}
		}
		lines := strings.Split(strings.TrimSpace(codemodeLines(filepath.Join(h.home, "data", "plugins", "guard", "data", "gate.log"))), "\n")
		for i, line := range lines {
			line = strings.ReplaceAll(strings.ReplaceAll(line, h.bot, "ORCHARD"), other.ID, "NOTEBOOK")
			lines[i] = masked(line)
		}
		sort.Strings(lines)
		runs, err := h.db.Query(`SELECT COALESCE(json_extract(data,'$.trigger'),''),status,agent_id FROM runs ORDER BY rowid`)
		if err != nil {
			h.t.Fatal(err)
		}
		for runs.Next() {
			var trigger, status, conv string
			_ = runs.Scan(&trigger, &status, &conv)
			h.record("run %s %s %s", trigger, status, strings.NewReplacer(h.bot, "ORCHARD", other.ID, "NOTEBOOK").Replace(conv))
		}
		h.record("gate log:\n%s", strings.Join(lines, "\n"))
	})
}
