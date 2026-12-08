//go:build unix

package evals

import (
	"encoding/json"
	"fmt"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"
)

// installedHint is the task tool's list of the external agents found on this machine. It follows a registry download
// that finishes at a different moment in each server, so it is masked.
var installedHint = regexp.MustCompile(`(None are installed on this server\.|Installed on this server: [^|]*)\|`)

var rosterLine = regexp.MustCompile(`(?m)^\[\{"ID":.*\}\]$`)

// turnShape is everything the model is sent for one turn: the declared tools in order with their schemas, the system
// prompt and the whole history. The two servers draw their bots' ids at random and list the roster by id, so the roster
// is sorted by name and the ids are masked; the <instructions> wrapper Go's PiG runtime adds around the host's policy
// is the one difference left out.
func turnShape(label string, req *ChatRequest, agents map[string]string) string {
	var tools []struct {
		Function struct {
			Name        string          `json:"name"`
			Description string          `json:"description"`
			Parameters  json.RawMessage `json:"parameters"`
		} `json:"function"`
	}
	if len(req.Tools) > 0 {
		_ = json.Unmarshal(req.Tools, &tools)
	}
	var declared []string
	for _, tool := range tools {
		var params any
		_ = json.Unmarshal(tool.Function.Parameters, &params)
		canonical, _ := json.Marshal(params)
		description := installedHint.ReplaceAllString(tool.Function.Description+"|", "EXTERNAL AGENTS|")
		declared = append(declared, fmt.Sprintf("%s|%s%s", tool.Function.Name, description, canonical))
	}
	clean := func(text string) string {
		for id, name := range agents {
			text = strings.ReplaceAll(text, id, name)
		}
		text = rosterLine.ReplaceAllStringFunc(text, func(line string) string {
			var roster []struct{ ID, Name, Role string }
			if json.Unmarshal([]byte(line), &roster) != nil {
				return line
			}
			sort.Slice(roster, func(i, j int) bool { return roster[i].Name < roster[j].Name })
			out, _ := json.Marshal(roster)
			return string(out)
		})
		return masked(text)
	}
	prompt := strings.TrimSuffix(strings.TrimPrefix(systemPrompt(req), "\n\n<instructions>\n"), "\n</instructions>")
	return fmt.Sprintf("%s\ntools: %d\n%s\nsystem:\n%s\nhistory:\n  %s", label, len(declared), strings.Join(declared, "\n"), clean(prompt), clean(history(req)))
}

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
	shapes := map[string]string{}
	reset := func() {
		mu.Lock()
		defer mu.Unlock()
		sent, notebook, shapes = map[string]bool{}, "", map[string]string{}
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
				label := "peer"
				if child {
					label = "child"
				}
				step := " 1"
				if answered(req, "bash") {
					step = " 2"
				}
				shapes[label+step] = turnShape(label+step, req, map[string]string{h.bot: "ORCHARD", notebook: "NOTEBOOK"})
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
			if latest == "Private parent context" {
				shapes["parent"] = turnShape("parent", req, map[string]string{h.bot: "ORCHARD", notebook: "NOTEBOOK"})
			}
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
		mu.Lock()
		defer mu.Unlock()
		for _, label := range []string{"parent", "child 1", "child 2", "peer 1", "peer 2"} {
			h.record("%s", shapes[label])
		}
	})
}
