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

// TestRustServeCodemodePause compares a codemode script that runs past five seconds while a message waits: its
// next tool call is refused and the script's result carries the pause note; a single call that runs past five
// seconds moves to the background and its result arrives as a new message; a Stop after that ends it without one.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeCodemodePause$' .
func TestRustServeCodemodePause(t *testing.T) {
	mark := fmt.Sprint(50000 + os.Getpid()%9000)
	var h0 *codemodeHandle
	respond := func(req *ChatRequest) Response {
		h0.record("request:\n  %s", history(req))
		last := req.Messages[len(req.Messages)-1]
		if last.Role == "user" {
			text := lastUserText(req)
			for _, c := range []struct{ key, code string }{
				{"cm-pause", "const out = []; for (let i = 0; i < 12; i++) { out.push((await tools.docs__slow({ms: 1000 + i})).content[0].text); } return out.join(',');"},
				{"cm-move", "return (await tools.docs__slow({ms: 9000})).content[0].text;"},
				{"cm-stop", "return (await tools.docs__slow({ms: 40" + mark + "})).content[0].text;"},
			} {
				if strings.Contains(text, c.key) {
					return ToolReply(c.key, "codemode", map[string]any{"code": c.code})
				}
			}
		}
		return TextReply("Noted.")
	}
	steps := func(h *codemodeHandle) []Step {
		h0 = h
		out := make([]Step, 7)
		for i := range out {
			out[i] = Step{Response: respond}
		}
		return out
	}
	post := func(h *codemodeHandle, id, text string) {
		h.t.Helper()
		h.call("POST", "/threads/"+h.bot+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, id, text), 202)
	}
	notes := func(h *codemodeHandle) int {
		var n int
		_ = h.db.QueryRow(`SELECT COUNT(*) FROM jobs WHERE id LIKE 'shell:%'`).Scan(&n)
		return n
	}
	wait := func(h *codemodeHandle, want int) {
		deadline := time.Now().Add(25 * time.Second)
		for notes(h) < want && time.Now().Before(deadline) {
			time.Sleep(200 * time.Millisecond)
		}
		var id string
		_ = h.db.QueryRow(`SELECT id FROM jobs WHERE id LIKE 'shell:%' ORDER BY rowid DESC LIMIT 1`).Scan(&id)
		if id == "" {
			h.t.Fatal("no background result arrived")
		}
		awaitJob(h.t, h.db, id)
		time.Sleep(500 * time.Millisecond)
	}
	codemodeScenario(t, func(python, fixture, logPath string) string {
		return fmt.Sprintf(`{"name":"docs","command":%q,"args":[%q,"stdio",%q]}`, python, fixture, logPath)
	}, steps, func(h *codemodeHandle) {
		post(h, "cm-pause", "cm-pause run it")
		time.Sleep(2500 * time.Millisecond)
		post(h, "second-pause", "Are you there?")
		awaitJob(h.t, h.db, "cm-pause")
		awaitJob(h.t, h.db, "second-pause")
		h.outcome("cm-pause")
		h.record("notes after pause=%d", notes(h))

		post(h, "cm-move", "cm-move run it")
		time.Sleep(1500 * time.Millisecond)
		post(h, "second-move", "Again?")
		awaitJob(h.t, h.db, "cm-move")
		awaitJob(h.t, h.db, "second-move")
		h.outcome("cm-move")
		wait(h, 1)

		before := notes(h)
		post(h, "cm-stop", "cm-stop run it")
		time.Sleep(1500 * time.Millisecond)
		post(h, "second-stop", "And again?")
		awaitJob(h.t, h.db, "cm-stop")
		awaitJob(h.t, h.db, "second-stop")
		h.call("POST", "/threads/"+h.bot+"/stop", "", 200)
		time.Sleep(2 * time.Second)
		_ = exec.Command("true").Run()
		h.record("notes after stop: %d new", notes(h)-before)
	})
}
