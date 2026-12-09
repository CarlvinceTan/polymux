//go:build unix

package evals

import (
	"fmt"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// TestRustServeApprovalResume covers the card a resumed run finds again. A run that resumes asks the gate about the
// same call under the same card id, so the model here repeats a tool call id: the store hands back the card the first
// ask made. Go returns the stored answer id of an answered card and "This approval was already closed." for one that
// expired without an answer; both servers must give the model and the plugin the same.
func TestRustServeApprovalResume(t *testing.T) {
	if _, err := exec.LookPath("python3"); err != nil {
		t.Skip("python3 is needed for the plugin service")
	}
	marketURL := guardMarketWith(t, askService)
	type scenario struct {
		name   string
		answer string
	}
	scenarios := []scenario{
		{name: "no", answer: "no"},
		{name: "expire"},
	}
	codemodeScenarioWith(t, []string{"POLYMUX_PLUGIN_INDEX=" + marketURL + "/index.json", "POLYMUX_APPROVAL_TIMEOUT_MS=1500"}, func(python, fixture, logPath string) string {
		return fmt.Sprintf(`{"name":"docs","command":%q,"args":[%q,"stdio",%q]}`, python, fixture, logPath)
	}, func(h *codemodeHandle) []Step {
		steps := []Step{}
		for _, s := range scenarios {
			s := s
			id := "c-" + s.name
			args := map[string]any{"command": "ask-" + s.name}
			steps = append(steps, Fixed(nil, ToolReply(id, "bash", args)))
			steps = append(steps, Fixed(func(req *ChatRequest) error {
				h.record("%s first sees: %s", s.name, approvalRun.ReplaceAllString(codemodeText(toolText(toolContent(req, id))), "RUN"))
				return nil
			}, ToolReply(id, "bash", args)))
			steps = append(steps, Fixed(func(req *ChatRequest) error {
				for _, m := range req.Messages {
					if m.Role == "tool" && m.ToolCallID == id {
						h.record("%s second sees: %s", s.name, approvalRun.ReplaceAllString(codemodeText(toolText(contentText(m.Content))), "RUN"))
					}
				}
				return nil
			}, TextReply("Done "+s.name)))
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
		h.call("PATCH", "/plugins/guard", fmt.Sprintf(`{"chats":[%q]}`, h.bot), 200)
		pending := func() string {
			var id string
			_ = h.db.QueryRow(`SELECT id FROM messages WHERE id LIKE 'approval:%' AND json_extract(data,'$.parts[0].approval.status')='pending'`).Scan(&id)
			return id
		}
		for _, s := range scenarios {
			job := "m-" + s.name
			h.call("POST", "/threads/"+h.bot+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, job, "Please "+s.name), 202)
			end := time.Now().Add(12 * time.Second)
			handled := false
			for time.Now().Before(end) {
				var state string
				_ = h.db.QueryRow(`SELECT state FROM jobs WHERE id=?`, job).Scan(&state)
				if state == "done" {
					break
				}
				if card := pending(); card != "" && !handled {
					handled = true
					if s.answer != "" {
						page := h.call("POST", "/threads/"+h.bot+"/messages/"+card+"/approval", fmt.Sprintf(`{"optionID":%q}`, s.answer), 200)
						h.record("%s answer: %s", s.name, maskedCard(string(page)))
					}
				}
				time.Sleep(20 * time.Millisecond)
			}
			awaitJob(h.t, h.db, job)
			rows, err := h.db.Query(`SELECT id FROM messages WHERE id LIKE 'approval:%' ORDER BY seq`)
			if err != nil {
				h.t.Fatal(err)
			}
			var cards []string
			for rows.Next() {
				var id string
				_ = rows.Scan(&id)
				cards = append(cards, id)
			}
			rows.Close()
			h.record("%s cards: %d", s.name, len(cards))
			for _, card := range cards {
				h.record("%s card: %s", s.name, maskedCard(cardJSON(h, card)))
			}
			var state, status string
			_ = h.db.QueryRow(`SELECT status,COALESCE(json_extract(data,'$.statusText'),'') FROM runs WHERE job_id=?`, job).Scan(&state, &status)
			var raw string
			_ = h.db.QueryRow(`SELECT COALESCE(json_extract(data,'$.error'),'') FROM runs WHERE job_id=?`, job).Scan(&raw)
			h.record("%s run: %s %q %s", s.name, state, status, raw)
			_, _ = h.db.Exec(`DELETE FROM messages WHERE id LIKE 'approval:%'`)
		}
		h.record("gate log:\n%s", approvalRun.ReplaceAllString(strings.ReplaceAll(codemodeLines(filepath.Join(h.home, "data", "plugins", "guard", "data", "gate.log")), h.bot, "AGENT"), "RUN"))
	})
}
