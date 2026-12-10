//go:build unix

package evals

import (
	"fmt"
	"os"
	"os/exec"
	"strings"
	"testing"
	"time"
)

// TestRustServeShellDetach compares a bash command that runs past five seconds while a message waits: it
// moves to the background, the run answers the message with the notice and the output so far, and the
// command's result arrives later as a new message. Also: a Stop that ends the detached command leaves no note,
// a long command nobody waits for stays in its turn, and a short one stays when a message waits.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeShellDetach$' .
func TestRustServeShellDetach(t *testing.T) {
	mark := fmt.Sprint(40000 + os.Getpid()%9000)
	var h0 *codemodeHandle
	respond := func(req *ChatRequest) Response {
		h0.record("request:\n  %s", history(req))
		last := req.Messages[len(req.Messages)-1]
		if last.Role == "user" {
			text := lastUserText(req)
			for _, c := range []struct{ key, command string }{
				{"go-a", "echo a; sleep 10; echo b"},
				{"go-stop", "sleep 40." + mark},
				{"go-long", "echo c; sleep 7; echo d"},
				{"go-short", "sleep 3; echo e"},
			} {
				if strings.Contains(text, c.key) {
					return ToolReply(c.key, "bash", map[string]any{"command": c.command})
				}
			}
		}
		return TextReply("Noted.")
	}
	steps := func(h *codemodeHandle) []Step {
		h0 = h
		out := make([]Step, 9)
		for i := range out {
			out[i] = Step{Response: respond}
		}
		return out
	}
	post := func(h *codemodeHandle, id, text string) {
		h.t.Helper()
		h.call("POST", "/threads/"+h.bot+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, id, text), 202)
	}
	shellJob := func(h *codemodeHandle) string {
		var id string
		_ = h.db.QueryRow(`SELECT id FROM jobs WHERE id LIKE 'shell:%' ORDER BY rowid LIMIT 1`).Scan(&id)
		return id
	}
	codemodeScenario(t, nil, steps, func(h *codemodeHandle) {
		// Detached: the message arrives after five seconds.
		post(h, "go-a", "go-a run it")
		time.Sleep(6300 * time.Millisecond)
		post(h, "second-a", "Are you there?")
		awaitJob(h.t, h.db, "go-a")
		awaitJob(h.t, h.db, "second-a")
		h.outcome("go-a")
		deadline := time.Now().Add(20 * time.Second)
		var note string
		for note = shellJob(h); note == "" && time.Now().Before(deadline); note = shellJob(h) {
			time.Sleep(200 * time.Millisecond)
		}
		if note == "" {
			rows, _ := h.db.Query(`SELECT id,state FROM jobs`)
			for rows.Next() {
				var a, b string
				_ = rows.Scan(&a, &b)
				h.t.Logf("job %s %s", a, b)
			}
			h.t.Fatal("no background result arrived")
		}
		awaitJob(h.t, h.db, note)
		// Recorded once the note's turn has ended, so it never races the provider request that carries the note: the
		// poll above sees the job row up to 200 ms after it exists, and a fast server asks the provider before then.
		h.record("note job: shell:RUN:%s", note[strings.LastIndex(note, ":")+1:])
		time.Sleep(500 * time.Millisecond)

		// Stopped after it left: no note, and the process is gone.
		before := h.db
		_ = before
		post(h, "go-stop", "go-stop run it")
		time.Sleep(6300 * time.Millisecond)
		post(h, "second-stop", "Again?")
		awaitJob(h.t, h.db, "go-stop")
		awaitJob(h.t, h.db, "second-stop")
		h.call("POST", "/threads/"+h.bot+"/stop", "", 200)
		time.Sleep(1500 * time.Millisecond)
		alive := exec.Command("pgrep", "-f", "sleep 40."+mark).Run() == nil
		var notes int
		_ = h.db.QueryRow(`SELECT COUNT(*) FROM jobs WHERE id LIKE 'shell:%'`).Scan(&notes)
		h.record("after stop: alive=%v shell jobs=%d", alive, notes)

		// Nobody waits: the command stays in its turn.
		post(h, "go-long", "go-long run it")
		awaitJob(h.t, h.db, "go-long")
		h.outcome("go-long")

		// A message waits, but the command ends within five seconds.
		post(h, "go-short", "go-short run it")
		time.Sleep(1200 * time.Millisecond)
		post(h, "second-short", "Quick?")
		awaitJob(h.t, h.db, "go-short")
		awaitJob(h.t, h.db, "second-short")
		h.outcome("go-short")
		_ = h.db.QueryRow(`SELECT COUNT(*) FROM jobs WHERE id LIKE 'shell:%'`).Scan(&notes)
		h.record("shell jobs at end=%d", notes)
	})
}
