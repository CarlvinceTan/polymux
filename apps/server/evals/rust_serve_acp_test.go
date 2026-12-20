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
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/acptest"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// TestRustServeACP compares external ACP agent turns between Go and Rust: the
// `task` tool delegating to an external command, the agent's streamed text and
// tool activity reaching the child's chat, an agent that crashes mid-turn, the
// refusals for an invalid `external` argument, the `agents` listing, and a Stop
// that cancels the agent's turn.
//
// The agent is this test binary re-executed, as Go's `acptest` fixture is.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeACP$' .
func TestRustServeACP(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	agent, err := filepath.Abs(os.Args[0])
	if err != nil {
		t.Fatal(err)
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		// The delegated command is this test binary, which serves ACP instead of
		// running tests when the environment says so.
		bin.env = append(bin.env, acptest.Env+"=1")
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			fake := map[string]any{"command": agent, "args": []string{"-test.run=^$"}}
			delegate := func(prompt string, external map[string]any) map[string]any {
				return map[string]any{"action": "run", "prompt": prompt, "external": external}
			}
			respond := func(req *ChatRequest) Response {
				// An introduction offers only ask_user, so history cannot be mistaken for one.
				if len(declaredTools(t, req)) == 1 {
					return TextReply("Orchard here.")
				}
				// Once this turn's tool has answered, reply with plain text.
				if answered(req, "task") {
					return TextReply("Parent continued.")
				}
				text := requestText(req)
				latest, at := "", -1
				for _, marker := range []string{
					"Delegate to a command.",
					"Delegate to a waiting agent.",
					"Delegate to a crashing agent.",
					"Both external fields.",
					"Bad external command.",
					"Delegate to a self-cancelling agent.",
					"Delegate to an echo agent.",
				} {
					if index := strings.LastIndex(text, marker); index > at {
						latest, at = marker, index
					}
				}
				switch latest {
				case "Delegate to a command.":
					return ToolReply("call-task", "task", delegate("Say hello", fake))
				case "Delegate to a waiting agent.":
					return ToolReply("call-task", "task", delegate(acptest.Wait, fake))
				case "Delegate to a crashing agent.":
					return ToolReply("call-task", "task", delegate(acptest.Crash, fake))
				case "Delegate to a self-cancelling agent.":
					return ToolReply("call-task", "task", delegate(acptest.SelfCancel, fake))
				case "Delegate to an echo agent.":
					return ToolReply("call-task", "task", delegate("Say "+acptest.Echo, fake))
				case "Both external fields.":
					return ToolReply("call-task", "task", delegate("Say hello", map[string]any{
						"agent": "stand-in", "command": agent, "args": []string{"-test.run=^$"},
					}))
				case "Bad external command.":
					return ToolReply("call-task", "task", delegate("Say hello", map[string]any{"command": "agent\nrm -rf /"}))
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
			bin := bin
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
				deadline := time.Now().Add(20 * time.Second)
				for time.Now().Before(deadline) {
					var state string
					if err := db.QueryRow(`SELECT state FROM jobs WHERE id=?`, job).Scan(&state); err == nil && state == "done" {
						return
					}
					time.Sleep(25 * time.Millisecond)
				}
				t.Fatalf("%s: job %s did not finish\nseen:\n%s", label, masked(job), strings.Join(seen, "\n"))
			}
			// child projects the newest child run and its reply, once it is terminal.
			child := func(label string) {
				t.Helper()
				deadline := time.Now().Add(20 * time.Second)
				var id, status string
				for time.Now().Before(deadline) {
					err := db.QueryRow(`SELECT id,status FROM runs WHERE json_extract(data,'$.trigger')='child'
						ORDER BY rowid DESC LIMIT 1`).Scan(&id, &status)
					if err == nil && store.Terminal(status) {
						break
					}
					time.Sleep(25 * time.Millisecond)
				}
				var summary, outcome, code, detail, name, command, tools string
				if err := db.QueryRow(`SELECT COALESCE(json_extract(data,'$.summary'),''),
					COALESCE(json_extract(data,'$.outcome'),''),COALESCE(json_extract(data,'$.error.code'),''),COALESCE(json_extract(data,'$.error.detail'),''),
					COALESCE(json_extract(data,'$.external.name'),''),COALESCE(json_extract(data,'$.external.command'),''),
					COALESCE(json_extract(data,'$.tools'),'[]')
					FROM runs WHERE id=?`, id).Scan(&summary, &outcome, &code, &detail, &name, &command, &tools); err != nil {
					t.Fatalf("%s: child run: %v\nseen:\n%s", label, err, strings.Join(seen, "\n"))
				}
				var replyStatus, reply string
				if err := db.QueryRow(`SELECT COALESCE(status,''),COALESCE(data,'') FROM messages
					WHERE json_extract(data,'$.runID')=? ORDER BY rowid DESC LIMIT 1`, id).Scan(&replyStatus, &reply); err != nil {
					replyStatus, reply = "none", ""
				}
				seen = append(seen, fmt.Sprintf("%s child: %s %s %s %s %q %q %t %s %s", label, status, summary, outcome, code, detail,
					masked(name), command != "", masked(toolNames(t, tools)), partSummary(t, replyStatus, reply)))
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

			orchard := createBot("orchard", "Orchard")

			// 1. The bot hands a task to an external command; the agent streams
			// its text and tool activity into the child's chat.
			call("delegate", "POST", "/threads/"+orchard+"/messages", `{"id":"c-task","text":"Delegate to a command."}`, 202)
			awaitJob("delegate", "c-task")
			child("delegate")

			// 2. An agent that exits mid-turn fails the child without hanging it.
			call("crash", "POST", "/threads/"+orchard+"/messages", `{"id":"c-crash","text":"Delegate to a crashing agent."}`, 202)
			awaitJob("crash", "c-crash")
			child("crash")

			// 3. An invalid external argument is refused before any agent runs.
			call("both", "POST", "/threads/"+orchard+"/messages", `{"id":"c-both","text":"Both external fields."}`, 202)
			awaitJob("both", "c-both")
			call("bad", "POST", "/threads/"+orchard+"/messages", `{"id":"c-bad","text":"Bad external command."}`, 202)
			awaitJob("bad", "c-bad")
			seen = append(seen, "refusals: "+refusals(emulator.Requests()))

			// 4. Stop cancels the agent's turn and ends the child cancelled.
			call("wait", "POST", "/threads/"+orchard+"/messages", `{"id":"c-wait","text":"Delegate to a waiting agent."}`, 202)
			awaitJob("wait", "c-wait")
			for end := time.Now().Add(20 * time.Second); ; time.Sleep(25 * time.Millisecond) {
				var reply string
				_ = db.QueryRow(`SELECT COALESCE(data,'') FROM messages WHERE json_extract(data,'$.parts[0].text') LIKE '%Working%'
					ORDER BY rowid DESC LIMIT 1`).Scan(&reply)
				if strings.Contains(reply, "Working") {
					break
				}
				if time.Now().After(end) {
					t.Fatalf("the agent never streamed\nseen:\n%s", strings.Join(seen, "\n"))
				}
			}
			call("stop", "POST", "/threads/"+orchard+"/stop", "", 200)
			child("stop")

			// 5. An agent that ends its own turn as cancelled is a stopped child.
			call("self-cancel", "POST", "/threads/"+orchard+"/messages", `{"id":"c-self","text":"Delegate to a self-cancelling agent."}`, 202)
			awaitJob("self-cancel", "c-self")
			child("self-cancel")

			// 6. With a workspace, the agent's session opens in the child's own checkout.
			call("workspace", "PATCH", "/agents/"+orchard+"/configuration", fmt.Sprintf(`{"workspace":%q}`, workspaceRepo(t, home)), 200)
			call("echo", "POST", "/threads/"+orchard+"/messages", `{"id":"c-echo","text":"Delegate to an echo agent."}`, 202)
			awaitJob("echo", "c-echo")
			child("echo")
			// The external agent is briefed with the worker rules ahead of the task prompt.
			if echoed := seen[len(seen)-1]; !strings.Contains(echoed, "You are carrying out a delegated task for the user's bot") {
				t.Fatalf("the echo agent was not briefed: %s", echoed)
			}

			process.stop(t)
			if err := emulator.DoneAllowExtra(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			for i := range seen {
				seen[i] = strings.ReplaceAll(seen[i], home, "HOME")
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

// toolNames lists the names of a run's tool rows.
func toolNames(t *testing.T, tools string) string {
	t.Helper()
	var rows []struct{ Name, Status string }
	if err := json.Unmarshal([]byte(tools), &rows); err != nil {
		return "tools-invalid"
	}
	var names []string
	for _, row := range rows {
		names = append(names, row.Name+"("+row.Status+")")
	}
	return strings.Join(names, ",")
}

// partSummary renders a reply's status and parts, masking generated IDs.
func partSummary(t *testing.T, status, data string) string {
	t.Helper()
	if data == "" {
		return status + " none"
	}
	var message struct {
		Parts []struct {
			Kind string `json:"kind"`
			Name string `json:"name"`
			Text string `json:"text"`
		} `json:"parts"`
	}
	if err := json.Unmarshal([]byte(data), &message); err != nil {
		return status + " invalid"
	}
	var parts []string
	for _, part := range message.Parts {
		switch part.Kind {
		case "text":
			parts = append(parts, fmt.Sprintf("text=%q", masked(part.Text)))
		case "tool":
			parts = append(parts, "tool:"+part.Name)
		default:
			parts = append(parts, part.Kind)
		}
	}
	return status + " " + strings.Join(parts, "|")
}

// refusals reports which tool refusals reached the model's transcript.
func refusals(requests []*ChatRequest) string {
	var found []string
	for _, want := range []string{
		"set external.agent or external.command, not both",
		"invalid external command",
	} {
		for _, request := range requests {
			if strings.Contains(string(request.raw), want) {
				found = append(found, want)
				break
			}
		}
	}
	return strings.Join(found, "; ")
}
