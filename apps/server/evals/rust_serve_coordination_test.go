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
	"strings"
	"sync"
	"testing"
	"time"
)

// TestRustServeCoordination compares multi-agent coordination between Go and
// Rust: the `task` tool delegating to a child subagent, a `message_agent` peer
// request whose result returns as a follow-up that completes the sender, an
// explicit `handoff_agent` in a group chat, and the task-thread trio
// `create_task`, `read_task` and `update_task`.
//
// The emulator answers by the newest prompt in the request rather than by order,
// so a parent and its child may run concurrently on either engine.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeCoordination$' .
func TestRustServeCoordination(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			var orchard, notebook, group, taskID string
			reads := 0
			var mu sync.Mutex
			respond := func(req *ChatRequest) Response {
				text := requestText(req)
				mu.Lock()
				defer mu.Unlock()
				// An introduction offers only ask_user, so history cannot be mistaken for one.
				if len(declaredTools(t, req)) == 1 {
					if strings.Contains(systemPrompt(req), `"Name":"Orchard"`) {
						return TextReply("Orchard here.")
					}
					return TextReply("Notebook here.")
				}
				// Once this turn's tool has answered, reply with plain text.
				switch {
				case answered(req, "message_agent"):
					return TextReply("Asked Notebook about the ledger.")
				case answered(req, "handoff_agent"):
					return TextReply("NO_RESPONSE")
				case answered(req, "create_task"):
					return TextReply("Ledger task started.")
				case answered(req, "read_task"):
					reads++
					if reads > 1 {
						return TextReply("Read the ledger task.")
					}
					return TextReply("Read the ledger task.")
				case answered(req, "update_task"):
					return TextReply("Ledger task done.")
				case answered(req, "task"):
					return TextReply("Parent continued.")
				case answered(req, "manage_tasks"):
					return TextReply("NO_RESPONSE")
				}
				// The newest prompt decides this reply; the chat's history repeats older ones.
				latest, at := "", -1
				for _, marker := range []string{
					"Private parent context",
					"Send a message to Notebook.",
					"Pass the ledger to Notebook.",
					"Start the ledger task.",
					"Read the ledger task.",
					"Durable orchard watch.",
				} {
					if index := strings.LastIndex(text, marker); index > at {
						latest, at = marker, index
					}
				}
				switch latest {
				case "Durable orchard watch.":
					return ToolReply("call-check", "manage_tasks", map[string]any{
						"action": "checkpoint", "goal": "Watch the orchard", "next": "Check the south row",
						"evidence": "Trees looked healthy", "after_seconds": 1,
					})
				case "Private parent context":
					return ToolReply("call-task", "task", map[string]any{
						"action": "run", "prompt": "Count the ripe plums.",
					})
				case "Send a message to Notebook.":
					return ToolReply("call-peer", "message_agent", map[string]any{
						"agent_id": notebook, "intent": "question", "message": "Is the ledger settled?",
					})
				case "Pass the ledger to Notebook.":
					return ToolReply("call-handoff", "handoff_agent", map[string]any{
						"agent_id": notebook, "message": "Review the ledger.",
					})
				case "Start the ledger task.":
					return ToolReply("call-create", "create_task", map[string]any{
						"name": "Seal the ledger", "description": "Seal the ledger before Friday.",
					})
				case "Read the ledger task.":
					return ToolReply("call-read", "read_task", map[string]any{})
				}
				if strings.Contains(text, "This thread is one task") {
					return ToolReply("call-update", "update_task", map[string]any{"status": "done"})
				}
				if strings.Contains(text, "You are carrying out a delegated task for the user's bot") {
					return TextReply("Child found three ripe plums.")
				}
				return TextReply("NO_RESPONSE")
			}
			steps := make([]Step, 512)
			for i := range steps {
				steps[i] = Step{Response: respond}
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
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
			awaitJob := func(label, job string) {
				t.Helper()
				deadline := time.Now().Add(15 * time.Second)
				for time.Now().Before(deadline) {
					var state string
					if err := db.QueryRow(`SELECT state FROM jobs WHERE id=?`, job).Scan(&state); err == nil && state == "done" {
						return
					}
					time.Sleep(25 * time.Millisecond)
				}
				t.Fatalf("%s: job %s did not finish\nseen:\n%s", label, masked(job), strings.Join(seen, "\n"))
			}
			recordJob := func(label, job string) {
				t.Helper()
				awaitJob(label, job)
				rows, err := db.Query(`SELECT r.agent_id,COALESCE(json_extract(r.data,'$.trigger'),''),r.status,
					COALESCE(json_extract(r.data,'$.outcome'),''),COALESCE(json_extract(r.data,'$.summary'),''),
					COALESCE(m.status,''),COALESCE(json_extract(m.data,'$.parts[0].text'),'')
					FROM runs r LEFT JOIN messages m ON m.id=json_extract(r.data,'$.messageID')
					WHERE r.job_id=? ORDER BY r.rowid`, job)
				if err != nil {
					t.Fatal(err)
				}
				defer rows.Close()
				name := func(id string) string {
					switch id {
					case orchard:
						return "orchard"
					case notebook:
						return "notebook"
					default:
						return "other"
					}
				}
				for rows.Next() {
					var agent, trigger, status, outcome, summary, reply, text string
					if err := rows.Scan(&agent, &trigger, &status, &outcome, &summary, &reply, &text); err != nil {
						t.Fatal(err)
					}
					seen = append(seen, fmt.Sprintf("%s run: %s %s %s %s %q %s %q",
						label, name(agent), trigger, status, outcome, summary, reply, masked(text)))
				}
			}
			createBot := func(label, name string) string {
				t.Helper()
				var bot struct{ ID string }
				if err := json.Unmarshal(call(label, "POST", "/agents", `{"name":"`+name+`"}`, 201), &bot); err != nil || bot.ID == "" {
					t.Fatalf("%s: %v", label, err)
				}
				awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
				return bot.ID
			}

			orchard = createBot("orchard", "Orchard")
			notebook = createBot("notebook", "Notebook")

			// 1. task: the parent delegates, the child answers on its worker
			// prompt, and the parent continues.
			call("delegate", "POST", "/threads/"+orchard+"/messages", `{"id":"c-task","text":"Private parent context"}`, 202)
			recordJob("delegate", "c-task")
			// The child runs beside its parent, so wait for its own turn too.
			for end := time.Now().Add(10 * time.Second); ; time.Sleep(25 * time.Millisecond) {
				var running int
				if err := db.QueryRow(`SELECT count(*) FROM runs WHERE json_extract(data,'$.trigger')='child'
					AND status NOT IN('completed','failed','cancelled','interrupted')`).Scan(&running); err == nil && running == 0 {
					break
				}
				if time.Now().After(end) {
					t.Fatalf("child did not finish\nseen:\n%s", strings.Join(seen, "\n"))
				}
			}
			var childStatus string
			if err := db.QueryRow(`SELECT status FROM runs WHERE json_extract(data,'$.trigger')='child' ORDER BY rowid DESC LIMIT 1`).Scan(&childStatus); err != nil {
				t.Fatalf("child run: %v", err)
			}
			seen = append(seen, "child: "+childStatus)
			// The child's started and finished cards reach the parent's chat.
			rows, err := db.Query(`SELECT COALESCE(json_extract(data,'$.payload.kind'),'')
				FROM events WHERE json_extract(data,'$.payload.kind') LIKE 'subagent.%' ORDER BY seq`)
			if err != nil {
				t.Fatal(err)
			}
			var cards []string
			for rows.Next() {
				var kind string
				_ = rows.Scan(&kind)
				cards = append(cards, kind)
			}
			rows.Close()
			seen = append(seen, "cards: "+strings.Join(cards, ","))

			// 2. message_agent: Orchard asks Notebook; the answer returns as a
			// follow-up and the sender completes after it.
			call("peer", "POST", "/threads/"+orchard+"/messages", `{"id":"c-peer","text":"Send a message to Notebook."}`, 202)
			// Wait for the peer's turn, its receipt, and the follow-up it starts.
			for end := time.Now().Add(20 * time.Second); ; time.Sleep(25 * time.Millisecond) {
				var pending int
				_ = db.QueryRow(`SELECT count(*) FROM jobs WHERE state IN('queued','running')`).Scan(&pending)
				var followUps int
				_ = db.QueryRow(`SELECT count(*) FROM jobs WHERE id LIKE 'followup:%'`).Scan(&followUps)
				if pending == 0 && followUps > 0 {
					break
				}
				if time.Now().After(end) {
					t.Fatalf("peer follow-up did not start\nseen:\n%s", strings.Join(seen, "\n"))
				}
			}
			recordJob("peer", "c-peer")
			var deliveryIntent, deliveryStatus string
			if err := db.QueryRow(`SELECT COALESCE(json_extract(data,'$.intent'),''),COALESCE(json_extract(data,'$.status'),'')
				FROM deliveries WHERE target_agent=? ORDER BY rowid DESC LIMIT 1`, notebook).Scan(&deliveryIntent, &deliveryStatus); err != nil {
				t.Fatalf("peer delivery: %v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			seen = append(seen, fmt.Sprintf("delivery: %s %s", deliveryIntent, deliveryStatus))
			var receipt string
			_ = db.QueryRow(`SELECT COALESCE(json_extract(data,'$.parts[0].text'),'') FROM messages WHERE id LIKE 'receipt:%' ORDER BY rowid DESC LIMIT 1`).Scan(&receipt)
			seen = append(seen, "receipt: "+masked(receipt))
			// The paired peers' shared history replays the request and its receipt.
			var history []struct {
				ID      string `json:"id"`
				AgentID string `json:"agentID"`
				Status  string `json:"status"`
				Parts   []struct {
					Text string `json:"text"`
				} `json:"parts"`
			}
			if err := json.Unmarshal(call("history", "GET", "/agents/"+orchard+"/history/"+notebook, "", 200), &history); err != nil {
				t.Fatalf("peer history: %v", err)
			}
			var exchanges []string
			for _, message := range history {
				text := ""
				if len(message.Parts) > 0 {
					text = message.Parts[0].Text
				}
				exchanges = append(exchanges, fmt.Sprintf("%s %s", message.Status, masked(text)))
			}
			// Go may retry a turn, so the count differs; the shape does not.
			var request, reply bool
			for _, message := range history {
				switch message.Parts[0].Text {
				case "Is the ledger settled?":
					request = true
				case "Peer work completed without a text result.":
					reply = true
				}
			}
			seen = append(seen, fmt.Sprintf("peer history: request=%t reply=%t", request, reply))

			// 3. handoff_agent in a group: Orchard hands the stage to Notebook and
			// ends with the handoff line; Notebook runs the explicit stage.
			var created struct{ ID string }
			if err := json.Unmarshal(call("group", "POST", "/threads",
				fmt.Sprintf(`{"title":"Ledger","agentIDs":[%q,%q]}`, orchard, notebook), 201), &created); err != nil || created.ID == "" {
				t.Fatalf("group: %v", err)
			}
			group = created.ID
			call("handoff", "POST", "/threads/"+group+"/messages", `{"id":"c-handoff","text":"@Orchard Pass the ledger to Notebook."}`, 202)
			awaitJob("handoff", "c-handoff")
			rows, err = db.Query(`SELECT data FROM messages WHERE thread_id=? AND status='done' ORDER BY seq`, group)
			if err != nil {
				t.Fatal(err)
			}
			for rows.Next() {
				var text string
				_ = rows.Scan(&text)
				seen = append(seen, "group text: "+masked(messageTextJSON(t, text)))
			}
			rows.Close()

			// 4. manage_tasks checkpoints this stage; a fresh automatic continuation
			// runs after_seconds later, lists it, and completes it.
			call("checkpoint", "POST", "/threads/"+orchard+"/messages", `{"id":"c-check","text":"Durable orchard watch."}`, 202)
			awaitJob("checkpoint", "c-check")
			var rowStatus, rowNext string
			if err := db.QueryRow(`SELECT status,COALESCE(next_at,'') FROM tasks ORDER BY rowid DESC LIMIT 1`).Scan(&rowStatus, &rowNext); err != nil {
				var tools string
				_ = db.QueryRow(`SELECT COALESCE(json_extract(data,'$.tools'),'[]') FROM runs WHERE job_id='c-check'`).Scan(&tools)
				t.Fatalf("durable task: %v tools=%s\nseen:\n%s", err, masked(tools), strings.Join(seen, "\n"))
			}
			seen = append(seen, fmt.Sprintf("durable: %s scheduled=%t", rowStatus, rowNext != ""))

			// 5. create_task, then the task thread seals it, then read_task sees it.
			call("create task", "POST", "/threads/"+orchard+"/messages", `{"id":"c-create","text":"Start the ledger task."}`, 202)
			awaitJob("create task", "c-create")
			var name, description, status string
			if err := db.QueryRow(`SELECT k.thread_id,t.title,k.description,k.status FROM task_threads k
				JOIN threads t ON t.id=k.thread_id ORDER BY k.rowid DESC LIMIT 1`).
				Scan(&taskID, &name, &description, &status); err != nil {
				t.Fatalf("task thread: %v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			seen = append(seen, fmt.Sprintf("task: %q %q", name, description))
			awaitJob("task turn", "assign:"+taskID)
			_ = db.QueryRow(`SELECT status FROM task_threads WHERE thread_id=?`, taskID).Scan(&status)
			seen = append(seen, "task status: "+status)
			call("read tasks", "POST", "/threads/"+orchard+"/messages", `{"id":"c-read","text":"Read the ledger task."}`, 202)
			awaitJob("read tasks", "c-read")
			// read_task's result lists the task Orchard just created.
			var listed bool
			for _, req := range emulator.Requests() {
				if strings.Contains(string(req.raw), "Seal the ledger") {
					listed = true
				}
			}
			seen = append(seen, fmt.Sprintf("read_task listed: %t", listed))

			process.stop(t)
			if err := emulator.DoneAllowExtra(); err != nil {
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
				t.Fatalf("recorded %d vs %d\n\nRust:\n%s\n\nGo:\n%s", len(seen), len(reference), strings.Join(seen, "\n"), strings.Join(reference, "\n"))
			}
		}) {
			return
		}
	}
}

// answered reports whether the current turn (after the latest user message)
// already carries a call of the named tool.
func answered(req *ChatRequest, name string) bool {
	lastUser, lastCall := -1, -1
	for i, message := range req.Messages {
		switch message.Role {
		case "user":
			lastUser = i
		case "assistant":
			if len(message.ToolCalls) > 0 {
				lastCall = i
			}
		}
	}
	if lastCall < lastUser {
		return false
	}
	return strings.Contains(string(req.Messages[lastCall].ToolCalls), `"`+name+`"`)
}

// messageTextJSON joins a stored message's text parts, masking IDs and timestamps.
func messageTextJSON(t *testing.T, data string) string {
	t.Helper()
	var message struct {
		Parts []struct{ Text string } `json:"parts"`
	}
	if err := json.Unmarshal([]byte(data), &message); err != nil {
		return data
	}
	var parts []string
	for _, part := range message.Parts {
		if part.Text != "" {
			parts = append(parts, part.Text)
		}
	}
	return masked(strings.Join(parts, "\n"))
}
