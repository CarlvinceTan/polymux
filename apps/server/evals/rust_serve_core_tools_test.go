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

// TestRustServeCoreTools compares the core server tools between Go and Rust:
// track_work (open -> park waiting_for=user, which makes the turn waiting_input),
// the three memory tools, manage_routines (create -> list -> pause -> resume ->
// proactivity -> cancel) and recall_history, all driven through the model. Go
// defers manage_projects and manage_triggers to tool_search, so this seeds their
// rows, reads them back and fires POST /triggers/{id}/events at the binding.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeCoreTools$' .
func TestRustServeCoreTools(t *testing.T) {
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
			// A step answers a tool call and checks the request carried what the
			// previous call answered, so each tool's result is real.
			answers := func(callID, want string, reply Response) Step {
				return Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, callID, want) {
						return fmt.Errorf("model request omitted result of %s (%q); got %q", callID, want, toolContent(req, callID))
					}
					return nil
				}, reply)
			}
			// echoed replies with an argument copied from an earlier tool result,
			// so a generated routine ID round-trips through the model call.
			echoed := func(callID, idFrom, check, field, name, want string, args map[string]any) Step {
				return Step{
					Expect: func(req *ChatRequest) error {
						if !hasToolResult(req, check, want) {
							return fmt.Errorf("model request omitted result of %s (%q); got %q", check, want, toolContent(req, check))
						}
						if toolField(req, idFrom, field) == "" {
							return fmt.Errorf("model request omitted %s", field)
						}
						return nil
					},
					Response: func(req *ChatRequest) Response {
						args["id"] = toolField(req, idFrom, field)
						return ToolReply(callID, name, args)
					},
				}
			}
			steps := []Step{
				// The introduction, before the turn that runs every tool.
				Fixed(nil, TextReply("Orchard here.")),
				// track_work: save an open item, then park one waiting on the user.
				Fixed(nil, ToolReply("w1", "track_work", map[string]any{"action": "save", "text": "Draft the launch note", "state": "open"})),
				answers("w1", "Draft the launch note", ToolReply("w2", "track_work", map[string]any{"action": "save", "id": "park", "text": "Confirm the launch date", "state": "parked", "waiting_for": "user"})),
				answers("w2", "Confirm the launch date", ToolReply("w3", "track_work", map[string]any{"action": "list"})),
				answers("w3", "Draft the launch note", ToolReply("m0", "save_memory", map[string]any{"name": "report-format", "text": "Prefers a one-page brief.", "revision": ""})),
				// memory: recall, then history, then a stale forget.
				answers("m0", "\"revision\":\"", ToolReply("m2", "recall_memory", map[string]any{"query": "report-format"})),
				answers("m2", "one-page brief", ToolReply("m3", "recall_history", map[string]any{"query": "report"})),
				Fixed(nil, ToolReply("m4", "forget_memory", map[string]any{"name": "report-format", "revision": "wrong"})),
				answers("m4", "memory revision conflict", ToolReply("r1", "manage_routines", map[string]any{"action": "create", "prompt": "Morning check.", "at": futureInstant()})),
				// routines: list -> pause -> resume -> proactivity -> cancel.
				answers("r1", "\"status\":\"active\"", ToolReply("r2", "manage_routines", map[string]any{"action": "list"})),
				echoed("r3", "r1", "r1", "id", "manage_routines", "\"prompt\":\"Morning check.\"", map[string]any{"action": "pause"}),
				echoed("r4", "r1", "r3", "id", "manage_routines", "\"status\":\"paused\"", map[string]any{"action": "resume"}),
				answers("r4", "\"status\":\"active\"", ToolReply("r5", "manage_routines", map[string]any{"action": "proactivity"})),
				echoed("r6", "r1", "r5", "id", "manage_routines", "pause proactivity", map[string]any{"action": "cancel"}),
			}
			// Go reaches projects and triggers only through tool_search, which Rust
			// does not port; Rust declares both directly, so only its turn calls
			// them. Both servers still get identical project and trigger rows.
			if bin.runtime == "Octet" {
				steps = append(steps,
					answers("r6", "\"cancelled\":true", ToolReply("p1", "manage_projects", map[string]any{"action": "create", "slug": "launch", "name": "Launch"})),
					answers("p1", "\"joined\":true", ToolReply("p2", "manage_projects", map[string]any{"action": "list"})),
					answers("p2", "\"slug\":\"launch\"", ToolReply("p3", "manage_projects", map[string]any{"action": "join", "slug": "launch"})),
					answers("p3", "\"joined\":true", ToolReply("p4", "manage_projects", map[string]any{"action": "leave", "slug": "launch"})),
					answers("p4", "\"joined\":false", ToolReply("t1", "manage_triggers", map[string]any{"action": "save", "id": "trig", "source": "sensor", "prompt": "Handle the gate.", "enabled": true})),
					answers("t1", "\"source\":\"sensor\"", ToolReply("t2", "manage_triggers", map[string]any{"action": "list"})),
					answers("t2", "Handle the gate.", ToolReply("w5", "track_work", map[string]any{"action": "save", "id": "wait", "text": "Await the launch date", "state": "parked", "waiting_for": "user"})),
					answers("w5", "Await the launch date", TextReply("All set.")),
				)
			} else {
				steps = append(steps,
					answers("r6", "\"cancelled\":true", ToolReply("w5", "track_work", map[string]any{"action": "save", "id": "wait", "text": "Await the launch date", "state": "parked", "waiting_for": "user"})),
					answers("w5", "Await the launch date", TextReply("All set.")),
				)
			}
			steps = append(steps,
				// The trigger event fires an isolated turn carrying its prompt.
				Fixed(func(req *ChatRequest) error {
					if !strings.Contains(requestText(req), "Established trigger task: Handle the gate.") {
						return fmt.Errorf("trigger turn omitted its established task; body %q", requestText(req))
					}
					return nil
				}, TextReply("Noted the gate.")),
				// Any follow-up request the trigger turn makes.
				Fixed(nil, TextReply("NO_RESPONSE")),
			)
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
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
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
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("intro: %s", strings.Join(fails, " | "))
			}

			// One message runs every core tool in order.
			call("tools", "POST", "/threads/"+bot.ID+"/messages", fmt.Sprintf(`{"id":"core","text":%q}`, "Set up the launch."), 202)
			awaitJob(t, db, "core")
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("tools turn: %s", strings.Join(fails, " | "))
			}
			turn := awaitServeTurn(t, db, "core", "completed", "done")
			seen = append(seen, fmt.Sprintf("turn: %s %s %s", turn.run, turn.reply, masked(turn.text)))
			runID, _, _, _ := awaitRun(db, "core")
			var outcome, summary string
			if err := db.QueryRow(`SELECT COALESCE(json_extract(data,'$.outcome'),''),COALESCE(json_extract(data,'$.summary'),'')
				FROM runs WHERE id=?`, runID).Scan(&outcome, &summary); err != nil {
				t.Fatal(err)
			}
			seen = append(seen, fmt.Sprintf("outcome: %s %s", outcome, summary))

			recordWork(t, db, bot.ID, &seen)
			recordMemory(t, data, bot.ID, &seen)
			recordRoutines(t, db, bot.ID, &seen)

			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("core tools: %s", strings.Join(fails, " | "))
			}
			// Go's turn cannot reach these tools, so its rows are seeded directly.
			if bin.runtime == "PiG" {
				seedDeferred(t, db, bot.ID)
			}
			recordProjects(t, db, bot.ID, &seen)
			// Fire the trigger binding and check the turn it starts.
			var triggerID string
			if err := db.QueryRow(`SELECT id FROM triggers WHERE agent_id=? ORDER BY id LIMIT 1`, bot.ID).Scan(&triggerID); err != nil {
				t.Fatalf("no trigger row after the tools turn: %v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			seen = append(seen, "trigger rows: "+masked(triggerID))
			var ingested struct {
				JobID string `json:"jobID"`
			}
			if err := json.Unmarshal(call("ingest", "POST", "/triggers/"+triggerID+"/events",
				`{"id":"evt-1","source":"sensor","text":"Gate sensor opened"}`, 200), &ingested); err != nil {
				t.Fatal(err)
			}
			got := awaitServeTurn(t, db, ingested.JobID, "completed", "done")
			seen = append(seen, fmt.Sprintf("trigger turn: %s %s", got.run, masked(got.text)))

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
				t.Fatalf("recorded %d vs %d", len(seen), len(reference))
			}
		}) {
			return
		}
	}
}

var (
	revision = regexp.MustCompile(`"revision":"[A-Z2-7]{26}"`)
	stamp    = regexp.MustCompile(`"(updatedAt|createdAt|nextAt|at)":"[^"]*"`)
)

// toolText strips the <harness> wrapper Go's runtime puts around a failed tool
// call, and hides the random revision and timestamp a memory save generates.
func toolText(text string) string {
	text = strings.TrimSuffix(strings.TrimPrefix(text, "<harness>\n[error] "), "\n</harness>")
	text = revision.ReplaceAllString(text, `"revision":"REVISION"`)
	return stamp.ReplaceAllString(text, `"$1":0`)
}

// toolContent returns one tool result's text.
func toolContent(req *ChatRequest, callID string) string {
	message, ok := toolMessage(req, callID)
	if !ok {
		return ""
	}
	return contentText(message.Content)
}

// toolField reads one string field of an earlier tool result in the request.
func toolField(req *ChatRequest, callID, field string) string {
	message, ok := toolMessage(req, callID)
	if !ok {
		return ""
	}
	return fieldValue(contentText(message.Content), field)
}

// fieldValue pulls the first quoted value of a JSON field name from arbitrary
// tool text, which is how the model reads a generated routine ID.
func fieldValue(text, field string) string {
	marker := `"` + field + `":"`
	at := strings.Index(text, marker)
	if at < 0 {
		return ""
	}
	rest := text[at+len(marker):]
	end := strings.IndexByte(rest, '"')
	if end < 0 {
		return ""
	}
	return rest[:end]
}

// seedDeferred writes a project and a trigger binding. Go reaches these tools
// only through tool_search, which this slice does not port; the Rust dispatch
// for both is proven by the octet core unit tests.
func seedDeferred(t *testing.T, db *sql.DB, agent string) {
	t.Helper()
	if _, err := db.Exec(`INSERT INTO projects(slug,name,description) VALUES('launch','Launch','')`); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec(`INSERT INTO triggers(id,agent_id,data) VALUES('trig',?,?)`, agent,
		`{"id":"trig","agentID":"`+agent+`","source":"sensor","prompt":"Handle the gate.","enabled":true}`); err != nil {
		t.Fatal(err)
	}
}

// awaitJob waits for a job to settle, then lets the test read why it failed.
func awaitJob(t *testing.T, db *sql.DB, job string) {
	t.Helper()
	for end := time.Now().Add(12 * time.Second); time.Now().Before(end); time.Sleep(20 * time.Millisecond) {
		var state string
		if err := db.QueryRow(`SELECT state FROM jobs WHERE id=?`, job).Scan(&state); err == nil && state == "done" {
			return
		}
	}
	t.Fatalf("job %s did not finish", job)
}

// futureInstant is a shared RFC3339 instant both servers accept.
func futureInstant() string {
	return time.Now().UTC().Add(2 * time.Hour).Format(time.RFC3339)
}

// awaitRun returns the newest run's id, reply, outcome and summary for a job.
func awaitRun(db *sql.DB, job string) (string, string, string, string) {
	var id, reply, outcome, summary string
	err := db.QueryRow(`SELECT r.id,COALESCE(m.status,''),COALESCE(json_extract(r.data,'$.outcome'),''),
		COALESCE(json_extract(r.data,'$.summary'),'')
		FROM runs r LEFT JOIN messages m ON m.id=json_extract(r.data,'$.messageID')
		WHERE r.job_id=? ORDER BY r.rowid DESC LIMIT 1`, job).Scan(&id, &reply, &outcome, &summary)
	if err != nil {
		return "", "", "", ""
	}
	return id, reply, outcome, summary
}

// recordWork dumps the conversation's open-work rows in order.
func recordWork(t *testing.T, db *sql.DB, agent string, seen *[]string) {
	t.Helper()
	rows, err := db.Query(`SELECT id,data FROM open_work WHERE agent_id=? AND thread_id=? ORDER BY rowid`, agent, agent)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	for rows.Next() {
		var id, data string
		if err := rows.Scan(&id, &data); err != nil {
			t.Fatal(err)
		}
		*seen = append(*seen, "work: "+masked(id)+" "+masked(data))
	}
}

// recordMemory lists each owner's memory.sqlite scopes and entry names.
func recordMemory(t *testing.T, data, agent string, seen *[]string) {
	t.Helper()
	path := filepath.Join(data, "memory", agent, "memory.sqlite")
	db, err := sql.Open("sqlite3", path+"?mode=ro&_busy_timeout=5000")
	if err != nil {
		*seen = append(*seen, "memory: absent")
		return
	}
	defer db.Close()
	rows, err := db.Query(`SELECT d.key_value,r.content FROM documents d
		JOIN document_revisions r ON r.document_id=d.id AND r.kind='base'
		WHERE d.retired_at IS NULL ORDER BY d.key_value`)
	if err != nil {
		*seen = append(*seen, "memory: "+err.Error())
		return
	}
	defer rows.Close()
	for rows.Next() {
		var key, content string
		if err := rows.Scan(&key, &content); err != nil {
			t.Fatal(err)
		}
		*seen = append(*seen, "memory: "+masked(key)+" "+masked(toolText(content)))
	}
}

// recordRoutines lists stored routines by prompt and status.
func recordRoutines(t *testing.T, db *sql.DB, agent string, seen *[]string) {
	t.Helper()
	rows, err := db.Query(`SELECT COALESCE(json_extract(data,'$.prompt'),''),
		COALESCE(json_extract(data,'$.status'),''),COALESCE(next_at,'') FROM routines WHERE agent_id=? ORDER BY rowid`, agent)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	for rows.Next() {
		var prompt, status string
		var due string
		if err := rows.Scan(&prompt, &status, &due); err != nil {
			t.Fatal(err)
		}
		*seen = append(*seen, fmt.Sprintf("routine: %s %s due=%t", prompt, status, due != ""))
	}
}

// recordProjects lists stored projects with their members.
func recordProjects(t *testing.T, db *sql.DB, agent string, seen *[]string) {
	t.Helper()
	rows, err := db.Query(`SELECT p.slug,COALESCE(m.agent_id,'') FROM projects p
		LEFT JOIN project_members m ON m.slug=p.slug ORDER BY p.slug,m.agent_id`)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	for rows.Next() {
		var slug, member string
		if err := rows.Scan(&slug, &member); err != nil {
			t.Fatal(err)
		}
		*seen = append(*seen, "project: "+slug+" "+masked(member))
	}
}
