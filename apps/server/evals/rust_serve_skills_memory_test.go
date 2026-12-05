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
	"regexp"
	"strings"
	"testing"
	"time"
)

// TestRustServeSkillsMemory compares the bundled skills, the card reference,
// `read_skill`, the turn's saved memory and `tool_search` between Go and Rust:
// the prompt lists the three loadable skills and the card reference, an agent
// without file access loads and rejects skills by name, a saved profile fact and
// a regular fact reach the next turn's request, and `tool_search` finds
// `manage_projects`, which the turn then runs.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeSkillsMemory$' .
func TestRustServeSkillsMemory(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	const profile = "Prefers morning meetings."
	const log = "Prefers a one-page brief."
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			var readPrompt, askPrompt string
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				// The introduction lists no skills, as Go skips them on intro turns.
				Fixed(func(req *ChatRequest) error {
					if strings.Contains(systemPrompt(req), "<skill ") {
						return fmt.Errorf("the introduction listed skills")
					}
					return nil
				}, TextReply("Orchard here.")),
				// With file access the card reference is a path and skills carry one.
				Fixed(func(req *ChatRequest) error {
					readPrompt = systemPrompt(req)
					return nil
				}, TextReply("Ready.")),
				// Without file access the skills load through read_skill.
				Fixed(func(req *ChatRequest) error {
					askPrompt = systemPrompt(req)
					return nil
				}, ToolReply("r1", "read_skill", map[string]any{"name": "polymux"})),
				Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, "r1", "# Polymux") {
						return fmt.Errorf("read_skill did not return the polymux skill: %q", toolContent(req, "r1"))
					}
					return nil
				}, ToolReply("r2", "read_skill", map[string]any{"name": "missing"})),
				Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, "r2", `no skill named "missing"`) {
						return fmt.Errorf("read_skill accepted an unknown name: %q", toolContent(req, "r2"))
					}
					return nil
				}, TextReply("Skills loaded.")),
				// Two memories: one profile fact and one regular fact.
				Fixed(nil, ToolReply("m1", "save_memory", map[string]any{"name": "meeting-time", "text": profile, "revision": "", "tier": "profile"})),
				Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, "m1", profile) {
						return fmt.Errorf("the profile fact did not save: %q", toolContent(req, "m1"))
					}
					return nil
				}, ToolReply("m2", "save_memory", map[string]any{"name": "report-format", "text": log, "revision": ""})),
				Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, "m2", log) {
						return fmt.Errorf("the regular fact did not save: %q", toolContent(req, "m2"))
					}
					return nil
				}, TextReply("Noted.")),
				// The next turn's request carries both saved facts.
				Fixed(func(req *ChatRequest) error {
					text := latestText(req)
					for _, want := range []string{profile, log, "Durable memory for this agent and conversation only"} {
						if !strings.Contains(text, want) {
							return fmt.Errorf("the turn's request omitted %q\nrequest: %s", want, text)
						}
					}
					if strings.Index(text, profile) > strings.Index(text, log) {
						return fmt.Errorf("profile memory was not ordered first")
					}
					return nil
				}, ToolReply("ts1", "tool_search", map[string]any{"query": "manage_projects"})),
				// tool_search loaded manage_projects, which this request declares.
				Step{
					Expect: func(req *ChatRequest) error {
						if !hasToolResult(req, "ts1", "manage_projects") {
							return fmt.Errorf("tool_search did not report manage_projects: %q", toolContent(req, "ts1"))
						}
						if !declares(req, "manage_projects") {
							return fmt.Errorf("the request after tool_search did not declare manage_projects")
						}
						return nil
					},
					Response: func(req *ChatRequest) Response {
						return ToolReply("p1", "manage_projects", map[string]any{"action": "create", "slug": "launch", "name": "Launch"})
					},
				},
				Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, "p1", `"created":true`) {
						return fmt.Errorf("manage_projects did not create: %q", toolContent(req, "p1"))
					}
					return nil
				}, TextReply("Launch ready.")),
			}}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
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
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				seen = append(seen, fmt.Sprintf("%s: %d", label, resp.StatusCode))
				return page
			}
			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			call("read", "POST", "/threads/"+bot.ID+"/messages", `{"id":"read","text":"What can you do?"}`, 202)
			awaitServeTurn(t, db, "read", "completed", "done")
			// No file tools, so skills ride on read_skill and the card is inlined.
			call("tools", "PATCH", "/agents/"+bot.ID+"/configuration", `{"tools":[]}`, 200)
			call("ask", "POST", "/threads/"+bot.ID+"/messages", `{"id":"ask","text":"Load your skills and check them."}`, 202)
			awaitServeTurn(t, db, "ask", "completed", "done")
			for _, turn := range []struct{ id, text string }{
				{"remember", "Remember my meeting time and report format."},
				{"recall", "Set up a project for the launch."},
			} {
				call(turn.id, "POST", "/threads/"+bot.ID+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, turn.id, turn.text), 202)
				awaitServeTurn(t, db, turn.id, "completed", "done")
			}
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("emulator: %s", strings.Join(fails, " | "))
			}
			seen = append(seen, "read prompt: "+promptFacts(home, readPrompt))
			seen = append(seen, "ask prompt: "+promptFacts(home, askPrompt))
			var slug, name string
			if err := db.QueryRow(`SELECT slug,name FROM projects WHERE slug='launch'`).Scan(&slug, &name); err != nil {
				t.Fatalf("no launch project after the turn: %v", err)
			}
			seen = append(seen, fmt.Sprintf("project: %s %s", slug, name))
			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			if reference == nil {
				reference = seen
			} else if !reflect.DeepEqual(seen, reference) {
				for i := range min(len(seen), len(reference)) {
					if seen[i] != reference[i] {
						t.Errorf("Rust = %q\nGo = %q", seen[i], reference[i])
					}
				}
				t.Fatalf("recorded %d vs %d", len(seen), len(reference))
			}
		}) {
			return
		}
	}
}

// promptFacts normalises the skill listing so the temp data directory does not
// differ, then reports which skills and card reference the prompt carried.
func promptFacts(home, prompt string) string {
	prompt = strings.ReplaceAll(prompt, home, "HOME")
	facts := []string{}
	for _, name := range []string{"polymux", "bot-creator", "report", "skill-creator", "plugin-creator"} {
		element := `<skill name="` + name + `"`
		if strings.Contains(prompt, element+">") {
			facts = append(facts, name+"=inline")
		} else if strings.Contains(prompt, element+` location="HOME/`) {
			facts = append(facts, name+"=path")
		} else {
			facts = append(facts, name+"=absent")
		}
	}
	facts = append(facts,
		fmt.Sprintf("read-skill-line=%t", strings.Contains(prompt, "load it with read_skill before acting.")),
		fmt.Sprintf("read-file-line=%t", strings.Contains(prompt, "read its file before acting.")),
		fmt.Sprintf("card-inline=%t", strings.Contains(prompt, "# HTML Cards")),
		fmt.Sprintf("card-path=%t", strings.Contains(prompt, "The card reference is at HOME/")),
		fmt.Sprintf("tool-search-guide=%t", strings.Contains(prompt, "More tools load with tool_search when needed")),
	)
	return strings.Join(facts, " ")
}

// latestText returns the content of the request's last user message, without
// the generated clock or volatile memory stamps.
func latestText(req *ChatRequest) string {
	for i := len(req.Messages) - 1; i >= 0; i-- {
		if req.Messages[i].Role == "user" {
			text := contentText(req.Messages[i].Content)
			text = strings.ReplaceAll(text, "Current UTC time", "UTC")
			text = revisionPattern.ReplaceAllString(text, `"revision":"REVISION"`)
			return stampPattern.ReplaceAllString(text, `"$1":0`)
		}
	}
	return ""
}

var (
	revisionPattern = regexp.MustCompile(`"revision":"[A-Z2-7]{26}"`)
	stampPattern    = regexp.MustCompile(`"(updatedAt|createdAt|nextAt|at)":"[^"]*"`)
)

// declares reports whether the request's tool list carries a function of this name.
func declares(req *ChatRequest, name string) bool {
	for _, declared := range declaredToolsNames(req) {
		if declared == name {
			return true
		}
	}
	return false
}

func declaredToolsNames(req *ChatRequest) []string {
	var tools []struct {
		Function struct {
			Name string `json:"name"`
		} `json:"function"`
	}
	if len(req.Tools) > 0 {
		_ = json.Unmarshal(req.Tools, &tools)
	}
	names := make([]string, 0, len(tools))
	for _, tool := range tools {
		names = append(names, tool.Function.Name)
	}
	return names
}
