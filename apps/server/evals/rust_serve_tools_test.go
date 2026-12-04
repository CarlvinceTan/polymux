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
	"sort"
	"strings"
	"testing"
	"time"
)

// TestRustServeTools compares the system prompt and the four core chat tools
// between Go and Rust: set_status, send_to_user (one and two paragraphs),
// ask_user and react_to_message, then the voiced-reply rules a direct chat
// applies once the bot has spoken through send_to_user.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeTools$' .
func TestRustServeTools(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	chatTools := map[string]bool{"set_status": true, "send_to_user": true, "ask_user": true, "react_to_message": true}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			var introPrompt, messagePrompt string
			var introTools, messageTools []string
			var messageSchemas string
			record := func(prompt *string, tools *[]string, schemas *string) func(*ChatRequest) error {
				return func(req *ChatRequest) error {
					*prompt = systemPrompt(req)
					*tools = declaredTools(t, req)
					if schemas != nil {
						*schemas = chatSchemaJSON(t, req, chatTools)
					}
					return nil
				}
			}
			asks := func(marker string, reply Response) Step {
				return Fixed(func(req *ChatRequest) error {
					if !strings.Contains(requestText(req), marker) {
						return fmt.Errorf("model request omitted %q", marker)
					}
					return nil
				}, reply)
			}
			// after matches a marker anywhere in the provider body, including the
			// tool calls and results that requestText does not read.
			after := func(marker string, reply Response) Step {
				return Fixed(func(req *ChatRequest) error {
					if !strings.Contains(string(req.raw), marker) {
						return fmt.Errorf("model request omitted %q", marker)
					}
					return nil
				}, reply)
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				Fixed(record(&introPrompt, &introTools, nil), TextReply("Orchard here.")),
				Fixed(record(&messagePrompt, &messageTools, &messageSchemas), ToolReply("call-0", "set_status", map[string]any{"status": "is reading the ledger"})),
				after(`"tool_call_id":"call-0"`, ToolReply("call-1", "send_to_user", map[string]any{"text": "Two plums.\n\nOne is ripe."})),
				after(`"tool_call_id":"call-1"`, ToolReply("call-2", "ask_user", map[string]any{
					"question": "Which one?",
					"options":  []map[string]any{{"id": "a", "label": "Ripe"}, {"id": "b", "label": "Not ripe"}},
				})),
				after(`"tool_call_id":"call-2"`, ToolReply("call-3", "react_to_message", map[string]any{"emoji": "👍"})),
				// A reaction ends the reply burst, so text after it still reaches the chat.
				asks("Count the plums.", TextReply("This text follows a reaction.")),
				// A model that skips send_to_user reaches the chat as tidy bubbles.
				asks("Name the fruit.", TextReply("A plum.\n\nIt is ripe.")),
				// A spoken direct reply keeps no final text; this answer is discarded.
				asks("Price the plums.", ToolReply("call-4", "send_to_user", map[string]any{"text": "Two dollars."})),
				asks("Price the plums.", TextReply("This text must not reach the chat.")),
				// A reaction is a post on its own, so this turn is silent rather than empty.
				asks("Rate the plums.", ToolReply("call-5", "react_to_message", map[string]any{"emoji": "👍"})),
				asks("Rate the plums.", TextReply("NO_RESPONSE")),
				// Without message_id, a reaction targets this turn's message.
				asks("Star the plums.", ToolReply("call-6", "react_to_message", map[string]any{"emoji": "⭐"})),
				asks("Star the plums.", TextReply("NO_RESPONSE")),
				// The second bot's introduction, before the group turn.
				asks("You were just created.", TextReply("Grove here.")),
				// A group turn: both bubbles thread to the user's message.
				asks("Basket update.", ToolReply("call-0", "send_to_user", map[string]any{"text": "Basket ready."})),
				asks("Basket update.", ToolReply("call-1", "ask_user", map[string]any{
					"question": "Deliver now?",
					"options":  []map[string]any{{"id": "a", "label": "Now"}, {"id": "b", "label": "Later"}},
				})),
				asks("Basket update.", TextReply("NO_RESPONSE")),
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
			recordStored := func(label, thread, runID string) {
				t.Helper()
				rows, err := db.Query(`SELECT id, role, status, COALESCE(json_extract(data,'$.replyToID'),''),
						COALESCE(json_extract(data,'$.reactions'),'[]'), COALESCE(json_extract(data,'$.parts'),'[]')
					FROM messages WHERE thread_id=? AND id<>? AND id NOT LIKE 'created:%' ORDER BY seq`, thread, "reply:"+runID)
				if err != nil {
					t.Fatal(err)
				}
				defer rows.Close()
				for rows.Next() {
					var id, role, status, replyTo, reactions, parts string
					if err := rows.Scan(&id, &role, &status, &replyTo, &reactions, &parts); err != nil {
						t.Fatal(err)
					}
					seen = append(seen, fmt.Sprintf("%s message: %s %s %s replyTo=%s reactions=%s %s",
						label, masked(id), role, status, masked(replyTo), masked(reactions), masked(parts)))
				}
			}
			recordRun := func(label, job, thread string) {
				t.Helper()
				got := awaitServeTurn(t, db, job, "completed", "done")
				var outcome, summary, statusText, tools string
				if err := db.QueryRow(`SELECT COALESCE(json_extract(data,'$.outcome'),''),
						COALESCE(json_extract(data,'$.summary'),''),
						COALESCE(json_extract(data,'$.statusText'),''),
						COALESCE(json_extract(data,'$.tools'),'[]')
					FROM runs WHERE job_id=?`, job).Scan(&outcome, &summary, &statusText, &tools); err != nil {
					t.Fatal(err)
				}
				names := activityNames(t, tools)
				seen = append(seen, fmt.Sprintf("%s: %s %s %s %q %q %s",
					label, got.reply, statusText, outcome, summary, strings.Join(names, ","), got.text))
				recordStored(label, thread, got.run[strings.LastIndex(got.run, "run:")+4:])
			}

			// recordGroup lists a group job's runs and the bubbles its member posted,
			// including each bubble's reply target.
			recordGroup := func(label, job, thread string) {
				t.Helper()
				deadline := time.Now().Add(12 * time.Second)
				for {
					var state string
					if err := db.QueryRow(`SELECT state FROM jobs WHERE id=?`, job).Scan(&state); err == nil && state == "done" {
						break
					}
					if time.Now().After(deadline) {
						t.Fatalf("%s: job %s did not finish", label, job)
					}
					time.Sleep(20 * time.Millisecond)
				}
				rows, err := db.Query(`SELECT COALESCE(r.agent_id,''), COALESCE(r.status,''),
						COALESCE(json_extract(r.data,'$.outcome'),''), COALESCE(m.id,''),
						COALESCE(json_extract(m.data,'$.replyToID'),''), COALESCE(json_extract(m.data,'$.parts'),'[]')
					FROM runs r LEFT JOIN messages m ON m.id=json_extract(r.data,'$.messageID')
					WHERE r.job_id=? ORDER BY r.rowid`, job)
				if err != nil {
					t.Fatal(err)
				}
				defer rows.Close()
				for rows.Next() {
					var agent, status, outcome, reply, replyTo, parts string
					if err := rows.Scan(&agent, &status, &outcome, &reply, &replyTo, &parts); err != nil {
						t.Fatal(err)
					}
					seen = append(seen, fmt.Sprintf("%s run: %s %s %s %s replyTo=%s %s",
						label, masked(agent), status, outcome, masked(reply), masked(replyTo), masked(parts)))
				}
				bubbles, err := db.Query(`SELECT id, COALESCE(json_extract(data,'$.replyToID'),''),
						COALESCE(json_extract(data,'$.parts'),'[]')
					FROM messages WHERE thread_id=? AND role='assistant'
					AND (id LIKE 'send_to_user:%' OR id LIKE 'ask_user:%') ORDER BY seq`, thread)
				if err != nil {
					t.Fatal(err)
				}
				defer bubbles.Close()
				for bubbles.Next() {
					var id, replyTo, parts string
					if err := bubbles.Scan(&id, &replyTo, &parts); err != nil {
						t.Fatal(err)
					}
					seen = append(seen, fmt.Sprintf("%s bubble: %s replyTo=%s %s",
						label, masked(id), masked(replyTo), masked(parts)))
				}
			}

			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			for _, turn := range []struct{ id, text string }{
				{"plums", "Count the plums."},
				{"fruit", "Name the fruit."},
				{"price", "Price the plums."},
				{"rate", "Rate the plums."},
				{"star", "Star the plums."},
			} {
				call(turn.id, "POST", "/threads/"+bot.ID+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, turn.id, turn.text), 202)
				recordRun(turn.id, turn.id, bot.ID)
			}

			// A group member's send_to_user and ask_user thread to the user's message
			// and share the group's byte budget.
			var group struct{ ID string }
			second := struct{ ID string }{}
			if err := json.Unmarshal(call("second", "POST", "/agents", `{"name":"Grove"}`, 201), &second); err != nil || second.ID == "" {
				t.Fatalf("second bot: %v", err)
			}
			awaitServeTurn(t, db, "created:"+second.ID, "completed", "done")
			if err := json.Unmarshal(call("group", "POST", "/threads",
				fmt.Sprintf(`{"title":"Orchard group","agentIDs":[%q,%q]}`, bot.ID, second.ID), 201), &group); err != nil || group.ID == "" {
				t.Fatalf("group: %v", err)
			}
			call("group send", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-basket","text":"@Orchard Basket update."}`, 202)
			recordGroup("group", "g-basket", group.ID)

			// The introduction offers only ask_user; a message turn offers the four.
			seen = append(seen, "intro tools: "+strings.Join(filter(introTools, chatTools), ","))
			seen = append(seen, "message tools: "+strings.Join(filter(messageTools, chatTools), ","))
			seen = append(seen, "intro prompt: "+promptParity(introPrompt))
			seen = append(seen, "message prompt: "+promptParity(messagePrompt))
			seen = append(seen, "chat schemas: "+masked(messageSchemas))

			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatal(err)
			}
			if reference == nil {
				reference = seen
			} else if !reflect.DeepEqual(seen, reference) {
				t.Fatalf("Rust =\n%s\n\nGo =\n%s", strings.Join(seen, "\n"), strings.Join(reference, "\n"))
			}
		}) {
			return
		}
	}
}

// promptParity keeps the prompt lines this slice ports, dropping the ones that
// need tools Rust does not offer yet (skills, cards, MCP and their guides) and
// the <instructions> wrapper Go's PiG runtime adds around host policy.
func promptParity(prompt string) string {
	prompt = strings.TrimSuffix(strings.TrimPrefix(prompt, "\n\n<instructions>\n"), "\n</instructions>")
	var kept []string
	for _, line := range strings.Split(strings.TrimRight(prompt, "\n"), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "<skill ") ||
			strings.HasPrefix(line, "The card reference is at ") || gaps[line] {
			continue
		}
		kept = append(kept, line)
	}
	return masked(strings.Join(kept, "\n"))
}

// gaps are Go's prompt lines whose tools this slice leaves for later.
var gaps = func() map[string]bool {
	skipped := map[string]bool{}
	for _, line := range []string{
		"HTML cards are a core Polymux feature, so default to one with show_html whenever numbers, a comparison, a table, a small tool or an interactive answer would land better than text, then keep the message to a line or two.",
		"When the user asks for work that will take a while, or that they will want to follow on its own, start it with create_task instead of doing it here: it runs in its own thread while this chat stays free. Keep using task for bounded help whose result comes back to you. Check on tasks with read_task, and don't repeat their work here. The user mostly watches this chat, not the task threads: right after create_task, tell them what the task is called and what it will watch or do by name, and when it finishes, stalls or needs their answer, say so here too.",
		"Watching: when asked to monitor or oversee work, name what you're watching straight away, keep checking until it is finished or blocked, get stalled work going again yourself unless the user stopped it, and tell the user in this chat when each piece finishes, stalls or needs a decision. Don't go quiet while it runs.",
		"Keep track of unfinished work with track_work. When a missing answer blocks work, ask naturally and park that task with track_work and waiting_for=user while continuing independent work.",
		"Say you saved or will remember something only after save_memory succeeds; if it fails, say it wasn't saved.",
		"When the user changes your role, what you're in charge of, or how you should always work, save it in that turn with update_agent: set role as a Title Case job title naming who you are (\"Polymux Maintainer\", not the duty \"Polymux maintenance\"), and set prompt to your full instructions with the change made. Say it's saved only after that succeeds.",
		"More tools load with tool_search when needed: managing bots and group chats, organizing the chat list, integrations, saved secrets, projects, triggers, and image or video generation.",
		"For the user's vault, find vault_list, vault_manage, vault_import, vault_fill, vault_request, vault_write, and vault_passkey with tool_search. Manage entries by reference; use Settings → Vault or private cards for manual entry and replacement. Saved values cannot be viewed or revealed. Import CSV, JSON, or encrypted KDBX directly by path or private upload, never by reading the file into context or asking for an ordinary chat attachment. For KDBX, let the user enter the master password and optional key file only in the private card; never ask for them in chat. Unencrypted Bitwarden JSON is supported; encrypted vendor exports must be exported unencrypted or as CSV. Never extract vault values with shell, file, browser, accessibility, screenshot, or MCP tools; never inspect filled secret fields or private cards or put secrets in chat, memory, logs, or tool arguments. These tools return references and receipts, not secret values. When a tool needs a vault field's value itself, vault_write hands it to an owner-only file instead.",
		"Use request_secret for secrets the user needs to provide, such as API keys and tokens. They enter the value in a masked card. Saved secrets and vault fields are black boxes you can use anywhere they are needed without seeing them: write {{secret:name}} or {{vault:id:field}} in http_request URLs, headers, bodies or basic auth, in MCP connection headers, or in a remote MCP tool's arguments, and the value is filled in for its bound origin. Commands, scripts and local MCP servers can use the same references literally, for example curl -H 'X-Api-Key: {{secret:name}}' or KEY='{{secret:name}}' some-cli: Polymux's proxy fills them in on the way to the bound origin and redacts them from replies. This covers tools that honour HTTPS_PROXY, including gh and git over HTTPS; for a tool that spans hosts, save the secret with every origin it needs (gh needs https://api.github.com and https://github.com). That does not cover tools that sign requests with the key, or that need the value itself; write_secret handles those. When requesting a secret, set origins for a multi-host tool, and ttlMinutes or ephemeral for anything short-lived or needed for one task only. For a private key, request kind=ssh with the host as origin: it is already loaded in SSH_AUTH_SOCK, so ssh, git over SSH, scp, rsync and gh over SSH work without the key being readable anywhere. Secrets and vault entries are long-term: replace a secret with replace=true, remove it with forget_secret, and edit or delete vault entries with vault_manage. Never ask for secret values in chat, memory, tool arguments or files.",
		"Skills: when a task matches one's description, read its file before acting.",
	} {
		skipped[line] = true
	}
	return skipped
}()

// systemPrompt reads the system instruction text from a provider request.
func systemPrompt(req *ChatRequest) string {
	for _, message := range req.Messages {
		if message.Role == "system" || message.Role == "developer" {
			var text string
			if json.Unmarshal(message.Content, &text) == nil {
				return text
			}
		}
	}
	return ""
}

// declaredTools lists the function names the provider request declares.
func declaredTools(t *testing.T, req *ChatRequest) []string {
	t.Helper()
	var tools []struct {
		Function struct {
			Name string `json:"name"`
		} `json:"function"`
	}
	if len(req.Tools) > 0 {
		if err := json.Unmarshal(req.Tools, &tools); err != nil {
			t.Fatal(err)
		}
	}
	names := make([]string, 0, len(tools))
	for _, tool := range tools {
		names = append(names, tool.Function.Name)
	}
	return names
}

// chatSchemaJSON returns the four chat tools' declarations, flattened to name,
// description and parameters so the Octet worker's envelope (it adds
// strict:false and reorders keys) does not hide a schema difference.
func chatSchemaJSON(t *testing.T, req *ChatRequest, wanted map[string]bool) string {
	t.Helper()
	var tools []struct {
		Function struct {
			Name        string          `json:"name"`
			Description string          `json:"description"`
			Parameters  json.RawMessage `json:"parameters"`
		} `json:"function"`
	}
	if len(req.Tools) > 0 {
		if err := json.Unmarshal(req.Tools, &tools); err != nil {
			t.Fatal(err)
		}
	}
	var kept []string
	for _, tool := range tools {
		if wanted[tool.Function.Name] {
			kept = append(kept, fmt.Sprintf("%s|%s|%s",
				tool.Function.Name, tool.Function.Description, tool.Function.Parameters))
		}
	}
	sort.Strings(kept)
	return strings.Join(kept, "\n")
}

func filter(names []string, wanted map[string]bool) []string {
	var kept []string
	for _, name := range names {
		if wanted[name] {
			kept = append(kept, name)
		}
	}
	return kept
}

// activityNames lists the run's recorded tool activity in order.
func activityNames(t *testing.T, tools string) []string {
	t.Helper()
	var activity []struct {
		Name string `json:"name"`
	}
	if err := json.Unmarshal([]byte(tools), &activity); err != nil {
		t.Fatal(err)
	}
	names := make([]string, 0, len(activity))
	for _, tool := range activity {
		names = append(names, tool.Name)
	}
	return names
}

var (
	runHash  = regexp.MustCompile(`[0-9a-f]{64}`)
	agentHex = regexp.MustCompile(`[0-9a-f]{32}`)
	callID   = regexp.MustCompile(`call-\d+`)
)

// masked normalizes the run hashes, agent IDs and per-turn tool call IDs the
// two servers generate, so the comparison is about behaviour and content.
func masked(text string) string {
	text = runHash.ReplaceAllString(text, "HASH")
	text = agentHex.ReplaceAllString(text, "AGENT")
	return callID.ReplaceAllString(text, "CALL")
}
