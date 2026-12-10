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
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"
)

// lastUserText is the text of the newest user message of a provider request.
func lastUserText(req *ChatRequest) string {
	for i := len(req.Messages) - 1; i >= 0; i-- {
		if req.Messages[i].Role == "user" {
			return contentText(req.Messages[i].Content)
		}
	}
	return ""
}

// TestRustServeStopTools compares a live Stop that arrives while a tool other than the
// shell is running, and the cases around it, on both servers: a slow outbound request
// (the host tool Rust runs live), a bot that spoke before it, a file read of a pipe, a
// message queued behind the stopped turn, and a child task running a command. Each run
// must settle as cancelled, the tool's work must stop, the stopped reply must keep its
// tool chips, and the next turn must send the same provider history. A Stop that
// withdraws the queue (`?queued=1`) keeps a message sent mid-run, which Go holds as a
// steer for the run.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeStopTools$' .
func TestRustServeStopTools(t *testing.T) {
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
			var (
				mu   sync.Mutex
				seen []string
			)
			// Durations no other process shares, so the checks and the cleanup find only these.
			childSleep, parentSleep := fmt.Sprint(40000+os.Getpid()%9000), fmt.Sprint(50000+os.Getpid()%9000)
			t.Cleanup(func() {
				_ = exec.Command("pkill", "-f", "sleep "+childSleep).Run()
				_ = exec.Command("pkill", "-f", "sleep "+parentSleep).Run()
			})
			note := func(format string, args ...any) {
				mu.Lock()
				defer mu.Unlock()
				seen = append(seen, fmt.Sprintf(format, args...))
			}
			// The slow server answers nothing until its caller goes away, and says which.
			reached := map[string]chan struct{}{}
			dropped := map[string]chan struct{}{}
			for _, name := range []string{"direct-chatty", "direct-http", "group-http", "direct-queued", "direct-withdrawn", "group-both", "direct-texty", "direct-batch"} {
				reached[name], dropped[name] = make(chan struct{}, 2), make(chan struct{}, 2)
			}
			slow := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				name := strings.TrimPrefix(r.URL.Path, "/")
				reached[name] <- struct{}{}
				select {
				case <-r.Context().Done():
					dropped[name] <- struct{}{}
				case <-time.After(20 * time.Second):
				}
			}))
			t.Cleanup(slow.Close)

			respond := func(req *ChatRequest) Response {
				if len(declaredTools(t, req)) == 1 {
					return TextReply("Here.")
				}
				last := req.Messages[len(req.Messages)-1]
				user := lastUserText(req)
				if last.Role == "tool" && last.ToolCallID == "s-chat" {
					return ToolReply("h-chatty", "http_request", map[string]any{"url": slow.URL + "/direct-chatty"})
				}
				if last.Role == "tool" {
					return TextReply("Tool finished.")
				}
				// A group turn reads the whole room, so the newest marker decides.
				newest, at := "", -1
				for _, marker := range []string{"Chatty.", "Slow direct.", "Texty.", "Batch.", "Slow both.", "Slow group.", "Slow queued.", "Slow withdrawn.", "Slow read.", "Delegate.", "Child sleep.", "Parent sleep.", "Next direct-http", "Next group-http", "Next queued", "Next withdrawn", "Next fifo", "Next chatty", "Next both", "Next texty", "Next batch", "Next queued", "Next withdrawn"} {
					if i := strings.LastIndex(user, marker); i > at {
						newest, at = marker, i
					}
				}
				switch newest {
				case "Chatty.":
					return ToolReply("s-chat", "send_to_user", map[string]any{"text": "On it."})
				case "Slow direct.":
					return ToolReply("h-direct", "http_request", map[string]any{"url": slow.URL + "/direct-http"})
				case "Texty.":
					reply := ToolReply("h-texty", "http_request", map[string]any{"url": slow.URL + "/direct-texty"})
					reply.AssistantText = "Looking into it."
					return reply
				case "Batch.":
					return Response{Kind: "tool", ToolBatch: []ScriptedTool{
						{ID: "b-slow", Name: "http_request", Arguments: `{"url":"` + slow.URL + `/direct-batch"}`},
						{ID: "b-touch", Name: "bash", Arguments: `{"command":"touch batch-second.txt"}`},
					}}
				case "Slow both.":
					return ToolReply("h-both", "http_request", map[string]any{"url": slow.URL + "/group-both"})
				case "Slow group.":
					return ToolReply("h-group", "http_request", map[string]any{"url": slow.URL + "/group-http"})
				case "Slow queued.":
					return ToolReply("h-queued", "http_request", map[string]any{"url": slow.URL + "/direct-queued"})
				case "Slow withdrawn.":
					return ToolReply("h-withdrawn", "http_request", map[string]any{"url": slow.URL + "/direct-withdrawn"})
				case "Slow read.":
					return ToolReply("r-fifo", "read", map[string]any{"path": "pipe"})
				case "Delegate.":
					return ToolReply("t-child", "task", map[string]any{"action": "run", "prompt": "Child sleep."})
				case "Child sleep.":
					return ToolReply("c-sleep", "bash", map[string]any{"command": "sleep " + childSleep + "; touch child-done.txt"})
				case "Parent sleep.":
					return ToolReply("p-sleep", "bash", map[string]any{"command": "sleep " + parentSleep + ""})
				case "":
				default:
					note("%s history:\n%s", newest, stopHistory(req))
					return TextReply("Next ok.")
				}
				return TextReply("NO_RESPONSE")
			}
			steps := make([]Step, 96)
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
			if err := json.Unmarshal(call("create group", "POST", "/threads", fmt.Sprintf(`{"title":"Garden","agentIDs":[%q,%q]}`, orchard, notebook), 201), &group); err != nil {
				t.Fatal(err)
			}
			agentDir := filepath.Join(data, "agents", orchard)
			if err := os.MkdirAll(agentDir, 0o700); err != nil {
				t.Fatal(err)
			}
			if err := syscall.Mkfifo(filepath.Join(agentDir, "pipe"), 0o600); err != nil {
				t.Fatal(err)
			}

			// settled waits for every run of a job, and of the child jobs, to end and
			// records how they ended, with the state of each tool row.
			settled := func(label, job string, children ...bool) {
				t.Helper()
				for end := time.Now().Add(14 * time.Second); ; time.Sleep(30 * time.Millisecond) {
					var state, status, tools string
					err := db.QueryRow(`SELECT j.state, COALESCE((SELECT group_concat(r.status) FROM runs r WHERE r.job_id=j.id),''),
						COALESCE((SELECT group_concat(COALESCE(json_extract(x.value,'$.status'),'')) FROM runs r, json_each(r.data,'$.tools') x WHERE r.job_id=j.id),'')
						FROM jobs j WHERE j.id=?`, job).Scan(&state, &status, &tools)
					var live int
					_ = db.QueryRow(`SELECT count(*) FROM runs r JOIN jobs j ON j.id=r.job_id WHERE j.id LIKE 'child:%' AND r.status='running'`).Scan(&live)
					if err == nil && state == "done" && status != "" && !strings.Contains(status, "running") && (live == 0 || len(children) > 0) {
						note("%s: job=%s runs=%s tools=%s", label, state, status, tools)
						return
					}
					if time.Now().After(end) {
						t.Fatalf("%s: job %s is %q (%s, %v) with %d child runs live", label, job, state, status, err, live)
					}
				}
			}
			started := func(label, job, tool string) {
				t.Helper()
				for end := time.Now().Add(12 * time.Second); ; time.Sleep(30 * time.Millisecond) {
					var n int
					if err := db.QueryRow(`SELECT count(*) FROM runs WHERE job_id=? AND COALESCE(json_extract(data,'$.tools[0].name'),'')=?`, job, tool).Scan(&n); err == nil && n > 0 {
						return
					}
					if time.Now().After(end) {
						t.Fatalf("%s: the %s tool never started (%v)", label, tool, emulator.Failures())
					}
				}
			}
			stoppedReply := func(label, job string) {
				t.Helper()
				var status, text string
				if err := db.QueryRow(`SELECT m.status, COALESCE(json_extract(m.data,'$.parts'),'null') FROM messages m JOIN runs r ON r.id=json_extract(m.data,'$.runID') WHERE r.job_id=?`, job).Scan(&status, &text); err != nil {
					t.Fatalf("%s: %v", label, err)
				}
				note("%s reply: %s parts=%s", label, status, text)
			}
			// disconnected reports whether the slow server saw its caller go away.
			disconnected := func(name string) {
				t.Helper()
				select {
				case <-dropped[name]:
					note("%s: request abandoned=true", name)
				case <-time.After(5 * time.Second):
					note("%s: request abandoned=false", name)
				}
			}
			alive := func(label, pattern string) {
				t.Helper()
				time.Sleep(1200 * time.Millisecond)
				err := exec.Command("pgrep", "-f", pattern).Run()
				note("%s: process alive=%t", label, err == nil)
			}
			message := func(thread, id, text string) {
				t.Helper()
				call(id, "POST", "/threads/"+thread+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, id, text), 202)
			}

			// A slow request, direct, with a message queued behind it that a plain Stop keeps.
			message(orchard, "d-http", "Slow direct.")
			waitServeSignal(t, reached["direct-http"], "the direct request never reached the slow server")
			message(orchard, "d-http-next", "Next direct-http")
			call("stop", "POST", "/threads/"+orchard+"/stop", "", 200)
			settled("direct http", "d-http")
			disconnected("direct-http")
			settled("direct http next", "d-http-next")
			stoppedReply("direct http", "d-http")

			// The same in a group chat.
			message(group.ID, "g-http", "@Orchard Slow group.")
			waitServeSignal(t, reached["group-http"], "the group request never reached the slow server")
			message(group.ID, "g-http-next", "@Orchard Next group-http")
			call("stop", "POST", "/threads/"+group.ID+"/stop", "", 200)
			settled("group http", "g-http")
			disconnected("group-http")
			settled("group http next", "g-http-next")
			stoppedReply("group http", "g-http")

			// Words beside the slow call, and a second call queued behind it in the same step.
			message(orchard, "d-texty", "Texty.")
			waitServeSignal(t, reached["direct-texty"], "the texty request never reached the slow server")
			call("stop texty", "POST", "/threads/"+orchard+"/stop", "", 200)
			settled("direct texty", "d-texty")
			disconnected("direct-texty")
			stoppedReply("direct texty", "d-texty")
			message(orchard, "d-texty-next", "Next texty")
			settled("direct texty next", "d-texty-next")
			message(orchard, "d-batch", "Batch.")
			waitServeSignal(t, reached["direct-batch"], "the batch request never reached the slow server")
			call("stop batch", "POST", "/threads/"+orchard+"/stop", "", 200)
			settled("direct batch", "d-batch")
			disconnected("direct-batch")
			stoppedReply("direct batch", "d-batch")
			_, batchErr := os.Stat(filepath.Join(agentDir, "batch-second.txt"))
			note("the call queued behind the slow one ran: %t", batchErr == nil)
			message(orchard, "d-batch-next", "Next batch")
			settled("direct batch next", "d-batch-next")

			// Two members of a group, both waiting on the slow server.
			message(group.ID, "g-both", "@Orchard @Notebook Slow both.")
			waitServeSignal(t, reached["group-both"], "the first member's request never reached the slow server")
			call("stop both", "POST", "/threads/"+group.ID+"/stop", "", 200)
			settled("group both", "g-both")
			disconnected("group-both")
			message(group.ID, "g-both-next", "@Orchard Next both")
			settled("group both next", "g-both-next")

			// A bot that spoke before its slow request keeps what it said.
			message(orchard, "d-chatty", "Chatty.")
			waitServeSignal(t, reached["direct-chatty"], "the chatty request never reached the slow server")
			call("stop chatty", "POST", "/threads/"+orchard+"/stop", "", 200)
			settled("direct chatty", "d-chatty")
			disconnected("direct-chatty")
			stoppedReply("direct chatty", "d-chatty")
			message(orchard, "d-chatty-next", "Next chatty")
			settled("direct chatty next", "d-chatty-next")

			// A Stop that also withdraws the queue: a message sent mid-run is a steer, which
			// the withdrawal leaves alone.
			message(orchard, "d-queued", "Slow queued.")
			waitServeSignal(t, reached["direct-queued"], "the queued-case request never reached the slow server")
			message(orchard, "d-queued-next", "Next queued")
			call("stop queued", "POST", "/threads/"+orchard+"/stop?queued=1", "", 200)
			settled("direct queued", "d-queued")
			disconnected("direct-queued")
			settled("direct queued next", "d-queued-next")
			message(orchard, "d-after-withdraw", "Next withdrawn")
			settled("after withdraw", "d-after-withdraw")

			// A read that blocks on a pipe.
			message(orchard, "d-fifo", "Slow read.")
			started("fifo read", "d-fifo", "read")
			time.Sleep(400 * time.Millisecond)
			call("stop fifo", "POST", "/threads/"+orchard+"/stop", "", 200)
			settled("fifo read", "d-fifo")
			message(orchard, "d-fifo-next", "Next fifo")
			settled("fifo next", "d-fifo-next")

			// A child task running a command, and a parent running its own, when Stop arrives.
			message(orchard, "d-child", "Delegate.")
			settled("delegating turn", "d-child", false)
			for end := time.Now().Add(12 * time.Second); exec.Command("pgrep", "-f", "sleep "+childSleep+"").Run() != nil; time.Sleep(40 * time.Millisecond) {
				if time.Now().After(end) {
					t.Fatalf("the child's command never started (%v)", emulator.Failures())
				}
			}
			message(orchard, "d-parent", "Parent sleep.")
			started("parent command", "d-parent", "bash")
			call("stop child", "POST", "/threads/"+orchard+"/stop", "", 200)
			settled("parent and child", "d-parent")
			stoppedReply("parent command", "d-parent")
			alive("child command", "sleep "+childSleep+"")
			alive("parent command", "sleep "+parentSleep+"")
			_, statErr := os.Stat(filepath.Join(agentDir, "child-done.txt"))
			note("child finished its command: %t", statErr == nil)

			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Logf("emulator: %v", err)
			}
			mu.Lock()
			got := append([]string(nil), seen...)
			mu.Unlock()
			for i := range got {
				got[i] = strings.ReplaceAll(got[i], slow.URL, "SLOW")
				// Go's http_request tool (internal/server/credential.go) races a stop: the cancelled request is
				// reported as "Tool http_request was aborted" or, when the transport sees the cancel first,
				// "API request failed". Under load the Go server picks the second often enough to flake, so the
				// two spellings of the same aborted call compare as one.
				got[i] = strings.ReplaceAll(got[i], "[error] API request failed", "[error] Tool http_request was aborted")
			}
			if reference == nil {
				reference = got
			} else if !reflect.DeepEqual(got, reference) {
				t.Fatalf("Rust =\n%s\n\nGo =\n%s", strings.Join(got, "\n"), strings.Join(reference, "\n"))
			}
			t.Logf("%s:\n%s", bin.runtime, strings.Join(got, "\n"))
		}) {
			return
		}
	}
}
