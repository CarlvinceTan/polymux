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

var (
	stopClock    = regexp.MustCompile(`Current UTC time: [^"\\]*`)
	stopReminder = regexp.MustCompile(regexp.QuoteMeta(voiceReminder))
	stopRoster   = regexp.MustCompile(`\[\{"ID":.*?\}\]`)
	stopID       = regexp.MustCompile(`[0-9a-f]{32}`)
)

// stopHistory renders a provider request's history as role and text lines, without the
// clock, so the history a stopped turn leaves behind can be compared across servers.
func stopHistory(req *ChatRequest) string {
	var lines []string
	for _, m := range req.Messages {
		if m.Role == "system" {
			continue
		}
		text := stopReminder.ReplaceAllString(stopClock.ReplaceAllString(contentText(m.Content), "<clock>"), "")
		// Roster order follows random IDs, so only its presence is compared.
		text = stopID.ReplaceAllString(stopRoster.ReplaceAllString(text, "<roster>"), "<id>")
		line := m.Role + ": " + strings.TrimSpace(text)
		if len(m.ToolCalls) > 0 && string(m.ToolCalls) != "null" {
			// Key order differs between servers; compare the calls as data.
			var calls any
			canonical := m.ToolCalls
			if json.Unmarshal(m.ToolCalls, &calls) == nil {
				canonical, _ = json.Marshal(calls)
			}
			line += " calls=" + string(canonical)
		}
		if m.ToolCallID != "" {
			line += " result-for=" + m.ToolCallID
		}
		lines = append(lines, line)
	}
	return strings.Join(lines, "\n")
}

// TestRustServeStopLive compares what a live Stop leaves behind on both servers, for a
// direct chat and a group chat, while the model is still answering and while a command is
// running: the run settles as cancelled, the command's process group is gone, the stopped
// prompt stays in history, and the next turn sends the same provider history.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeStopLive$' .
func TestRustServeStopLive(t *testing.T) {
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
			// follows records the provider history of a turn that comes after a stop.
			follows := func(label, marker string, reply Response) Step {
				return Fixed(func(req *ChatRequest) error {
					if !strings.Contains(requestText(req), marker) {
						return fmt.Errorf("%s: request omitted %q: %s", label, marker, requestText(req))
					}
					seen = append(seen, label+" history:\n"+stopHistory(req))
					return nil
				}, reply)
			}
			intro := Fixed(func(*ChatRequest) error { return nil }, TextReply("Here."))
			opened := map[string]chan struct{}{"direct": make(chan struct{}), "group": make(chan struct{})}
			hold := func(name string) Response {
				return HoldReply("partial ", make(chan struct{}), func() { close(opened[name]) }, nil)
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				intro, intro,
				// Direct chat: held model answer.
				Fixed(func(*ChatRequest) error { return nil }, hold("direct")),
				follows("direct held", "Next direct.", TextReply("Direct ok.")),
				// Direct chat: running command.
				Fixed(func(*ChatRequest) error { return nil }, ToolReply("d1", "bash", map[string]any{"command": "sleep 30; touch direct-done.txt"})),
				follows("direct command", "Next command.", TextReply("Command ok.")),
				// Group chat: held model answer.
				Fixed(func(*ChatRequest) error { return nil }, hold("group")),
				follows("group held", "Next group.", TextReply("Group ok.")),
				// Group chat: running command.
				Fixed(func(*ChatRequest) error { return nil }, ToolReply("g1", "bash", map[string]any{"command": "sleep 30; touch group-done.txt"})),
				follows("group command", "Next group command.", TextReply("Group command ok.")),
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
			createBot := func(name string) string {
				t.Helper()
				var bot struct{ ID string }
				if err := json.Unmarshal(call("create "+name, "POST", "/agents", `{"name":"`+name+`"}`, 201), &bot); err != nil || bot.ID == "" {
					t.Fatal(err)
				}
				awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
				return bot.ID
			}
			orchard := createBot("Orchard")
			notebook := createBot("Notebook")
			call("tools", "PATCH", "/agents/"+orchard+"/configuration", `{"tools":["read","write","edit","bash"]}`, 200)
			var group struct{ ID string }
			if err := json.Unmarshal(call("create group", "POST", "/threads",
				fmt.Sprintf(`{"title":"Garden","agentIDs":[%q,%q]}`, orchard, notebook), 201), &group); err != nil {
				t.Fatal(err)
			}
			// outcome waits for the job and reports how its run ended.
			outcome := func(label, job string) {
				t.Helper()
				for end := time.Now().Add(12 * time.Second); ; time.Sleep(30 * time.Millisecond) {
					var state, status string
					err := db.QueryRow(`SELECT j.state, COALESCE((SELECT group_concat(r.status) FROM runs r WHERE r.job_id=j.id),'') FROM jobs j WHERE j.id=?`, job).Scan(&state, &status)
					if err == nil && state == "done" && status != "" && !strings.Contains(status, "running") {
						seen = append(seen, fmt.Sprintf("%s: job=%s runs=%s", label, state, status))
						return
					}
					if time.Now().After(end) {
						t.Fatalf("%s: job %s is %q (%s, %v)", label, job, state, status, err)
					}
				}
			}
			started := func(label, job string) {
				t.Helper()
				for end := time.Now().Add(12 * time.Second); ; time.Sleep(30 * time.Millisecond) {
					var n int
					if err := db.QueryRow(`SELECT count(*) FROM runs WHERE job_id=? AND COALESCE(json_extract(data,'$.tools[0].name'),'')='bash'`, job).Scan(&n); err == nil && n > 0 {
						return
					}
					if time.Now().After(end) {
						t.Fatalf("%s: the command never started (%v)", label, emulator.Failures())
					}
				}
			}
			gone := func(label string, paths ...string) {
				t.Helper()
				time.Sleep(1500 * time.Millisecond)
				for _, path := range paths {
					_, err := os.Stat(path)
					seen = append(seen, fmt.Sprintf("%s marker=%t", label, err == nil))
				}
			}
			agentDir := func(id string) string { return filepath.Join(data, "agents", id) }

			// stoppedReply records how a stopped turn's reply ended: as an error, without the
			// partial text it had streamed.
			stoppedReply := func(label, job string) {
				t.Helper()
				var status, text string
				if err := db.QueryRow(`SELECT m.status, COALESCE(json_extract(m.data,'$.parts'),'null') FROM messages m JOIN runs r ON r.id=json_extract(m.data,'$.runID') WHERE r.job_id=?`, job).Scan(&status, &text); err != nil {
					t.Fatalf("%s: %v", label, err)
				}
				seen = append(seen, fmt.Sprintf("%s reply: %s parts=%s", label, status, text))
			}

			// Direct chat, model still answering.
			call("hold direct", "POST", "/threads/"+orchard+"/messages", `{"id":"d-hold","text":"Hold direct."}`, 202)
			waitServeSignal(t, opened["direct"], "direct turn never reached the model")
			// A message queued behind the stopped turn survives a plain Stop and runs after it.
			call("next direct", "POST", "/threads/"+orchard+"/messages", `{"id":"d-next","text":"Next direct."}`, 202)
			call("stop direct", "POST", "/threads/"+orchard+"/stop", "", 200)
			outcome("direct held", "d-hold")
			outcome("direct next", "d-next")
			stoppedReply("direct held", "d-hold")

			// Direct chat, command running.
			call("command direct", "POST", "/threads/"+orchard+"/messages", `{"id":"d-cmd","text":"Run it."}`, 202)
			started("direct command", "d-cmd")
			call("stop command", "POST", "/threads/"+orchard+"/stop", "", 200)
			outcome("direct command", "d-cmd")
			gone("direct command", filepath.Join(agentDir(orchard), "direct-done.txt"))
			call("next command", "POST", "/threads/"+orchard+"/messages", `{"id":"d-cmd-next","text":"Next command."}`, 202)
			outcome("direct command next", "d-cmd-next")

			// Group chat, model still answering.
			call("hold group", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-hold","text":"@Orchard Hold group."}`, 202)
			waitServeSignal(t, opened["group"], "group turn never reached the model")
			call("next group", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-next","text":"@Orchard Next group."}`, 202)
			call("stop group", "POST", "/threads/"+group.ID+"/stop", "", 200)
			outcome("group held", "g-hold")
			outcome("group next", "g-next")
			stoppedReply("group held", "g-hold")

			// Group chat, command running.
			call("command group", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-cmd","text":"@Orchard Run it."}`, 202)
			started("group command", "g-cmd")
			call("stop group command", "POST", "/threads/"+group.ID+"/stop", "", 200)
			outcome("group command", "g-cmd")
			gone("group command", filepath.Join(agentDir(orchard), "group-done.txt"))
			call("next group command", "POST", "/threads/"+group.ID+"/messages", `{"id":"g-cmd-next","text":"@Orchard Next group command."}`, 202)
			outcome("group command next", "g-cmd-next")

			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatalf("%v\nseen:\n%s", err, strings.Join(seen, "\n"))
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
