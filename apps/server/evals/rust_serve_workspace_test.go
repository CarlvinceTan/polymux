//go:build unix

package evals

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"sort"
	"strings"
	"testing"
	"time"
)

// TestRustServeWorkspace compares the workspace file and shell tools between Go
// and Rust: `write`, `edit`, `read` and `bash` in the bot's own folder with
// their declared schemas and result text, a `bash` command whose request the
// secret proxy fills and redacts, and a `stop` that ends a running shell.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeWorkspace$' .
func TestRustServeWorkspace(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	const secret = "workspace-eval-secret-value"
	fileTools := map[string]bool{"read": true, "write": true, "edit": true, "bash": true}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			var schemas, declared string
			// A loopback service echoes the header the proxy filled, so the reply
			// proves the value arrived and was redacted on the way back.
			var hits int
			var echoed string
			loopback := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				hits++
				echoed = r.Header.Get("X-Api-Key")
				fmt.Fprint(w, "echo "+r.Header.Get("X-Api-Key"))
			}))
			t.Cleanup(loopback.Close)
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				// The introduction runs without file tools.
				Fixed(func(req *ChatRequest) error { return nil }, TextReply("Orchard here.")),
				// The four tools, with Go's own declarations.
				Fixed(func(req *ChatRequest) error {
					declared = strings.Join(filter(declaredTools(t, req), fileTools), ",")
					schemas = fileSchemaJSON(t, req, fileTools)
					return nil
				}, ToolReply("w1", "write", map[string]any{"path": "AGENTS.md", "content": "# Notes\n\nKeep the ledger tidy.\n"})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, "write: "+toolContent(req, "w1"))
					return nil
				}, ToolReply("e1", "edit", map[string]any{
					"path":  "AGENTS.md",
					"edits": []map[string]any{{"oldText": "Keep the ledger tidy.", "newText": "Keep the ledger clean."}},
				})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, "edit: "+toolContent(req, "e1"))
					return nil
				}, ToolReply("r1", "read", map[string]any{"path": "AGENTS.md"})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, "read: "+toolContent(req, "r1"))
					return nil
				}, ToolReply("b1", "bash", map[string]any{"command": "echo plum && pwd"})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, "bash: "+toolContent(req, "b1"))
					return nil
				}, ToolReply("b2", "bash", map[string]any{"command": "echo sour >&2; exit 3"})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, "failing bash: "+toolContent(req, "b2"))
					return nil
				}, TextReply("Files done.")),
				// A secret bound to the loopback service, filled and redacted for a command.
				Fixed(func(req *ChatRequest) error { return nil },
					ToolReply("s1", "request_secret", map[string]any{"name": "loop", "label": "Loop service key", "origin": loopback.URL})),
				Fixed(func(req *ChatRequest) error {
					if !hasToolResult(req, "s1", "awaiting_user") {
						return fmt.Errorf("the credential card was not posted: %q", toolContent(req, "s1"))
					}
					return nil
				}, TextReply("Use the card.")),
				// The resumed turn runs a command the proxy fills the secret into.
				Fixed(func(req *ChatRequest) error { return nil },
					ToolReply("p1", "bash", map[string]any{"command": "curl -sS -H 'X-Api-Key: {{secret:loop}}' " + loopback.URL})),
				Fixed(func(req *ChatRequest) error {
					seen = append(seen, fmt.Sprintf("proxy hits: %d", hits))
					seen = append(seen, "proxy header: "+masked(echoed))
					seen = append(seen, "proxy bash: "+masked(toolContent(req, "p1")))
					return nil
				}, TextReply("Service answered.")),
				// A command that outlives its turn is ended by the user's stop.
				Fixed(func(req *ChatRequest) error { return nil },
					ToolReply("q1", "bash", map[string]any{"command": "sleep 30; touch finished.txt"})),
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
			call("tools", "PATCH", "/agents/"+bot.ID+"/configuration", `{"tools":["read","write","edit","bash"]}`, 200)
			call("files", "POST", "/threads/"+bot.ID+"/messages", `{"id":"files","text":"Make the notes."}`, 202)
			awaitServeTurn(t, db, "files", "completed", "done")

			// The card the credential tool posted is answered by the user.
			call("ask", "POST", "/threads/"+bot.ID+"/messages", `{"id":"ask","text":"Ask for the loop key."}`, 202)
			awaitServeTurn(t, db, "ask", "completed", "done")
			card := ""
			rows, err := db.Query(`SELECT id FROM messages WHERE thread_id=? AND COALESCE(json_extract(data,'$.parts[0].kind'),'')='credential'`, bot.ID)
			if err != nil {
				t.Fatal(err)
			}
			for rows.Next() {
				if err := rows.Scan(&card); err != nil {
					t.Fatal(err)
				}
			}
			rows.Close()
			if card == "" {
				t.Fatalf("%s: the credential card was not stored", bin.runtime)
			}
			answer := fmt.Sprintf(`{"value":%q}`, secret)
			call("credential", "POST", "/threads/"+bot.ID+"/messages/"+card+"/credential", answer, 200)
			awaitServeTurn(t, db, "credential-answer:"+card, "completed", "done")

			// A long command, ended by the thread's stop.
			call("sleep", "POST", "/threads/"+bot.ID+"/messages", `{"id":"sleep","text":"Take your time."}`, 202)
			done := filepath.Join(data, "agents", bot.ID, "finished.txt")
			deadline := time.Now().Add(12 * time.Second)
			for {
				var started int
				if err := db.QueryRow(`SELECT count(*) FROM runs WHERE job_id='sleep' AND COALESCE(json_extract(data,'$.tools[0].name'),'')='bash'`).Scan(&started); err == nil && started > 0 {
					break
				}
				if time.Now().After(deadline) {
					t.Logf("model requests: %d, failures: %v", emulator.Count(), emulator.Failures())
					var state, tools, activity, toolID string
					_ = db.QueryRow(`SELECT COALESCE(j.state,''),COALESCE(json_extract(r.data,'$.tools'),'[]'),
						COALESCE(json_extract(r.data,'$.activity'),''),COALESCE(json_extract(r.data,'$.toolID'),'')
						FROM jobs j LEFT JOIN runs r ON r.job_id=j.id WHERE j.id='sleep'`).Scan(&state, &tools, &activity, &toolID)
					t.Fatalf("%s: the sleeping command never started (job=%q tools=%s activity=%q tool=%q failures=%v)",
						bin.runtime, state, tools, activity, toolID, emulator.Failures())
				}
				time.Sleep(40 * time.Millisecond)
			}
			stopRequest, err := http.NewRequest("POST", process.url+"/threads/"+bot.ID+"/stop", nil)
			if err != nil {
				t.Fatal(err)
			}
			stopRequest.Header.Set("Authorization", "Bearer "+owner)
			stopResponse, err := client.Do(stopRequest)
			if err != nil {
				t.Fatal(err)
			}
			stopBody, _ := io.ReadAll(stopResponse.Body)
			stopResponse.Body.Close()
			if stopResponse.StatusCode != 200 {
				t.Fatalf("%s: stop returned %d: %s", bin.runtime, stopResponse.StatusCode, stopBody)
			}
			stopped := awaitServeTurn(t, db, "sleep", "cancelled", "done")
			// The shell's process group is gone, so its next command never runs.
			time.Sleep(1500 * time.Millisecond)
			_, statErr := os.Stat(done)
			seen = append(seen, fmt.Sprintf("stopped: %s %s marker=%t", stopped.run, stopped.job, statErr == nil))
			seen = append(seen, "declared: "+declared)
			seen = append(seen, "schemas: "+masked(schemas))
			// Go's durable deltas carry no tool arguments, so its `fileActivity`
			// never fires; the Rust turn reports the file activity it can see.
			// Both are asserted here and kept out of the compared lines.
			activities := fileActivities(t, db, bot.ID)
			switch bin.runtime {
			case "PiG":
				if len(activities) != 0 {
					t.Errorf("Go reported file activity: %v", activities)
				}
			case "Octet":
				want := "instructions.updated AGENTS.md,instructions.updated AGENTS.md"
				if got := strings.Join(activities, ","); got != want {
					t.Errorf("file activity = %q, want %q", got, want)
				}
			}
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("emulator: %s", strings.Join(fails, " | "))
			}
			if hits != 1 {
				t.Errorf("%s: the loopback service saw %d requests", bin.runtime, hits)
			}
			// The proxy fills the reference on the way out and redacts it coming back.
			if echoed != secret {
				t.Errorf("%s: the proxy did not fill the bound origin, saw %q", bin.runtime, echoed)
			}
			for _, line := range seen {
				if strings.HasPrefix(line, "proxy bash: ") && strings.Contains(line, secret) {
					t.Errorf("%s: the command's reply was not redacted: %s", bin.runtime, line)
				}
			}
			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			// Paths and identifiers differ per run, so only the shape is compared.
			compared := normalizeWorkspaceSeen(seen, home, bot.ID, secret)
			if reference == nil {
				reference = compared
			} else if !reflect.DeepEqual(compared, reference) {
				for i := range min(len(compared), len(reference)) {
					if compared[i] != reference[i] {
						t.Errorf("Rust = %q\nGo = %q", compared[i], reference[i])
					}
				}
				t.Fatalf("recorded %d vs %d", len(compared), len(reference))
			}
		}) {
			return
		}
	}
}

// fileSchemaJSON returns the file tools' declarations as name, description and
// parameters, with the parameters compared as JSON so member order (which
// serde_json sorts) does not hide a content difference.
func fileSchemaJSON(t *testing.T, req *ChatRequest, wanted map[string]bool) string {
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
		if !wanted[tool.Function.Name] {
			continue
		}
		// Compacted, not decoded and written again: the order of the members is part of the request.
		var flat bytes.Buffer
		if err := json.Compact(&flat, tool.Function.Parameters); err != nil {
			t.Fatalf("%s parameters: %v", tool.Function.Name, err)
		}
		kept = append(kept, fmt.Sprintf("%s|%s|%s", tool.Function.Name, tool.Function.Description, flat.String()))
	}
	sort.Strings(kept)
	return strings.Join(kept, "\n")
}

// normalizeWorkspaceSeen replaces the run's own paths and secret value, so the
// comparison is about behaviour rather than where it ran.
func normalizeWorkspaceSeen(seen []string, home, agent, secret string) []string {
	out := make([]string, len(seen))
	for i, line := range seen {
		line = strings.ReplaceAll(line, home, "HOME")
		line = strings.ReplaceAll(line, agent, "AGENT")
		line = strings.ReplaceAll(line, secret, "SECRET")
		out[i] = line
	}
	return out
}

// fileActivities lists the skill and instructions activities the turn saved.
func fileActivities(t *testing.T, db *sql.DB, thread string) []string {
	t.Helper()
	rows, err := db.Query(`SELECT COALESCE(json_extract(data,'$.payload.kind'),''),
			COALESCE(json_extract(data,'$.payload.objectID'),'')
		FROM events WHERE thread_id=? AND json_extract(data,'$.type')='activity'`, thread)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var kinds []string
	for rows.Next() {
		var kind, object string
		if err := rows.Scan(&kind, &object); err != nil {
			t.Fatal(err)
		}
		if kind == "skill.saved" || kind == "instructions.updated" {
			kinds = append(kinds, kind+" "+object)
		}
	}
	return kinds
}

// TestRustServeDiffCard compares the post-turn diff card Go and Rust publish for
// a bot working in a git workspace: the card's attachment, its extracted text
// and the message that carries it.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeDiffCard$' .
func TestRustServeDiffCard(t *testing.T) {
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
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				Fixed(func(req *ChatRequest) error { return nil }, TextReply("Orchard here.")),
				Fixed(func(req *ChatRequest) error { return nil },
					ToolReply("b1", "bash", map[string]any{"command": "printf 'two\\n' >> notes.txt"})),
				// The command writes to a file, so it reports no output of its own.
				Fixed(func(req *ChatRequest) error {
					if got := toolContent(req, "b1"); got != "(no tool output)" {
						return fmt.Errorf("the ledger command reported %q", got)
					}
					return nil
				}, TextReply("Ledger updated.")),
			}}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			repo := workspaceRepo(t, home)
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
			call("configure", "PATCH", "/agents/"+bot.ID+"/configuration",
				fmt.Sprintf(`{"workspace":%q,"tools":["read","write","edit","bash"]}`, repo), 200)
			call("turn", "POST", "/threads/"+bot.ID+"/messages", `{"id":"turn","text":"Record the second line."}`, 202)
			awaitServeTurn(t, db, "turn", "completed", "done")
			// The card is published after the turn, so wait for it.
			card := ""
			deadline := time.Now().Add(15 * time.Second)
			for {
				rows, err := db.Query(`SELECT COALESCE(json_extract(data,'$.parts'),'[]') FROM messages
					WHERE thread_id=? AND id NOT LIKE 'reply:%' AND id NOT LIKE 'created:%'`, bot.ID)
				if err != nil {
					t.Fatal(err)
				}
				for rows.Next() {
					var parts string
					if err := rows.Scan(&parts); err != nil {
						t.Fatal(err)
					}
					if strings.Contains(parts, `"name":"Changes.html"`) {
						card = parts
					}
				}
				rows.Close()
				if card != "" {
					break
				}
				if time.Now().After(deadline) {
					t.Fatalf("%s: no diff card after the turn", bin.runtime)
				}
				time.Sleep(50 * time.Millisecond)
			}
			seen = append(seen, "card: "+masked(card))
			if fails := emulator.Failures(); len(fails) > 0 {
				t.Fatalf("emulator: %s", strings.Join(fails, " | "))
			}
			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
			}
			compared := normalizeWorkspaceSeen(seen, home, bot.ID, "")
			if reference == nil {
				reference = compared
			} else if !reflect.DeepEqual(compared, reference) {
				for i := range min(len(compared), len(reference)) {
					if compared[i] != reference[i] {
						t.Errorf("Rust = %q\nGo = %q", compared[i], reference[i])
					}
				}
				t.Fatalf("recorded %d vs %d", len(compared), len(reference))
			}
		}) {
			return
		}
	}
}

// workspaceRepo prepares a git repository whose origin/dev holds one commit, so
// a turn's diff has something to compare against.
func workspaceRepo(t *testing.T, home string) string {
	t.Helper()
	repo := filepath.Join(home, "repo")
	bare := filepath.Join(home, "origin.git")
	if err := os.MkdirAll(repo, 0o755); err != nil {
		t.Fatal(err)
	}
	for _, step := range []struct {
		dir  string
		args []string
	}{
		{home, []string{"init", "-q", "--bare", "-b", "dev", bare}},
		{repo, []string{"init", "-q", "-b", "dev"}},
		{repo, []string{"config", "user.email", "eval@example.com"}},
		{repo, []string{"config", "user.name", "Eval"}},
		{repo, []string{"remote", "add", "origin", bare}},
	} {
		cmd := exec.Command("git", step.args...)
		cmd.Dir = step.dir
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", step.args, err, out)
		}
	}
	if err := os.WriteFile(filepath.Join(repo, "notes.txt"), []byte("one\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{
		{"add", "notes.txt"},
		{"commit", "-q", "-m", "notes"},
		{"push", "-q", "origin", "dev"},
		{"fetch", "-q", "origin"},
	} {
		cmd := exec.Command("git", args...)
		cmd.Dir = repo
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
	}
	return repo
}
