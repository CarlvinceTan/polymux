//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"errors"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeTurn(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference [3]serveTurn
	for i, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := t.TempDir()
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			const doneText = "Durable first reply."
			const crashText = "Second turn interrupted by restart."
			const nextText = "Reply after restart."
			firstHeld, firstClosed := make(chan struct{}), make(chan struct{})
			provider := StartEmulator([]Step{
				Fixed(nil, TextReply(doneText)),
				Fixed(nil, HoldReply("", nil, func() { close(firstHeld) }, func() { close(firstClosed) })),
				Fixed(func(req *ChatRequest) error {
					if !strings.Contains(requestText(req), "Continue after restart.") {
						return errors.New("provider replayed the interrupted request instead of the next turn")
					}
					return nil
				}, TextReply(nextText)),
			})
			// Process cleanups registered below run before the provider is closed.
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL, "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			if i == 0 {
				bin.env = append(bin.env, "POLYMUX_AGENTS="+filepath.Join(data, "agents.json"))
			}
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			process := startServe(t, bin, home, data)
			owner := serveOwner(t, data)
			path := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
			db, err := sql.Open("sqlite3", path)
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			send := func(p serveProcess, id, text string, want int) {
				t.Helper()
				body, _ := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
				serveRequest(t, client, "POST", p.url+"/threads/"+agentID+"/messages", owner, string(body), want).Body.Close()
			}
			send(process, "serve-first", "First foreground turn.", 202)
			first := awaitServeTurn(t, db, "serve-first", "completed", "done")
			if first.text != doneText || first.reply != "done" || first.job != "done" {
				t.Fatalf("first turn did not persist its reply: %+v", first)
			}
			if got := provider.Count(); got != 1 {
				t.Fatalf("first turn used %d provider calls, want 1", got)
			}
			send(process, "serve-crash", crashText, 202)
			waitServeSignal(t, firstHeld, "provider did not reach the interrupted turn")
			before := awaitServeTurn(t, db, "serve-crash", "running", "running")
			crashServe(t, process)
			waitServeSignal(t, firstClosed, "provider connection survived whole-runtime kill")

			process = startServe(t, bin, home, data)
			if serveOwner(t, data) != owner {
				t.Fatal("restart replaced the owner credential")
			}
			interrupted := awaitServeTurn(t, db, "serve-crash", "failed", "done")
			if interrupted.reply != "error" || interrupted.code != "provider" ||
				!strings.Contains(interrupted.detail, "The host stopped while the model was answering") ||
				interrupted.attempt != before.attempt+1 || interrupted.id != before.id ||
				interrupted.replyID != before.replyID {
				t.Fatalf("restart did not settle the original interrupted turn: %+v", interrupted)
			}
			if got := awaitServeTurn(t, db, "serve-first", "completed", "done"); got != first {
				t.Fatalf("recovery changed the completed turn: first=%+v now=%+v", first, got)
			}
			send(process, "serve-crash", crashText, 200)
			if got := provider.Count(); got != 2 {
				t.Fatalf("restart or idempotent retry ran extra work: calls=%d", got)
			}
			send(process, "serve-next", "Continue after restart.", 202)
			next := awaitServeTurn(t, db, "serve-next", "completed", "done")
			if next.text != nextText || next.reply != "done" {
				t.Fatalf("fresh turn after recovery did not persist its reply: %+v", next)
			}
			checkServeEvents(t, client, process, owner, first, interrupted, next)
			process.stop(t)
			if err := provider.Done(); err != nil || provider.Count() != 3 {
				t.Fatalf("recovery or idempotent retry ran extra work: calls=%d (%v)", provider.Count(), err)
			}
			first.id, first.replyID, interrupted.id, interrupted.replyID = "", "", "", ""
			next.id, next.replyID = "", ""
			result := [3]serveTurn{first, interrupted, next}
			if i == 0 {
				reference = result
			} else if !reflect.DeepEqual(result, reference) {
				t.Fatalf("persisted outcomes differ:\nGo   %+v\nRust %+v", reference, result)
			}
			t.Logf("HTTP 202: first and post-restart replies persisted; attempt %d settled the original interrupted run/reply without another call; duplicate POST 200", interrupted.attempt)
		}) {
			return
		}
	}
}

func checkServeEvents(t *testing.T, client *http.Client, process serveProcess, owner string, turns ...serveTurn) {
	t.Helper()
	resp := serveRequest(t, client, "GET", process.url+"/threads/"+agentID+"/events?limit=100", owner, "", 200)
	defer resp.Body.Close()
	var events []contract.Event
	if err := json.NewDecoder(resp.Body).Decode(&events); err != nil {
		t.Fatal(err)
	}
	for _, turn := range turns {
		var terminal, reply int
		for _, event := range events {
			if event.Type == "run.done" && event.Run != nil && event.Run.ID == turn.id && event.Run.Status == turn.run {
				terminal++
			}
			if event.Message != nil && event.Message.ID == turn.replyID && event.Message.Status == turn.reply &&
				(event.Type == "message.done" || event.Type == "message.error") {
				reply++
			}
		}
		if terminal != 1 || reply != 1 {
			t.Fatalf("run %s replay has %d terminal run events and %d terminal replies, want one each", turn.id, terminal, reply)
		}
	}
}

type serveTurn struct {
	id, replyID, run, job, reply, text, code, detail string
	attempt                                          int
}

func awaitServeTurn(t *testing.T, db *sql.DB, id, run, job string) serveTurn {
	t.Helper()
	for end := time.Now().Add(12 * time.Second); ; time.Sleep(40 * time.Millisecond) {
		var got serveTurn
		err := db.QueryRowContext(t.Context(), `SELECT r.id,j.state,r.status,
			COALESCE(m.id,''),COALESCE(m.status,''),COALESCE(json_extract(m.data,'$.parts[0].text'),''),
			COALESCE(json_extract(r.data,'$.error.code'),''),COALESCE(json_extract(r.data,'$.error.detail'),''),json_extract(r.data,'$.attempt')
			FROM jobs j JOIN runs r ON r.job_id=j.id
			LEFT JOIN messages m ON m.id=json_extract(r.data,'$.messageID')
			WHERE j.id=?`, id).Scan(&got.id, &got.job, &got.run, &got.replyID, &got.reply, &got.text, &got.code, &got.detail, &got.attempt)
		if err == nil && got.run == run && got.job == job && got.replyID != "" {
			return got
		}
		if time.Now().After(end) {
			t.Fatalf("turn %q: got %+v (%v), want run=%s job=%s", id, got, err, run, job)
		}
	}
}

func seedServeAgent(t *testing.T, data string) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	agent := contract.Agent{ID: agentID, Name: "Serve probe", Model: evalModel}
	err = db.Register(t.Context(), []contract.Agent{agent})
	_ = db.Close()
	if err != nil {
		t.Fatal(err)
	}
	body, err := json.Marshal([]agentruntime.Definition{{Agent: agent, Tools: []string{}}})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(data, "agents.json"), body, 0600); err != nil {
		t.Fatal(err)
	}
}

func waitServeSignal(t *testing.T, signal <-chan struct{}, label string) {
	t.Helper()
	select {
	case <-signal:
	case <-time.After(12 * time.Second):
		t.Fatal(label)
	}
}

func crashServe(t *testing.T, p serveProcess) {
	t.Helper()
	if err := syscall.Kill(-p.pid.Pid, syscall.SIGKILL); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-p.done:
		if err == nil {
			t.Fatal("whole-runtime kill exited cleanly")
		}
	case <-time.After(5 * time.Second):
		t.Fatal("whole-runtime kill did not reap the server")
	}
}
