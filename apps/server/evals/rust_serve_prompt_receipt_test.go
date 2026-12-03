//go:build unix

package evals

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServePromptReceipt(t *testing.T) {
	rust, worker := reactionBinaries(t)
	rust, worker = absoluteOctetPath(t, rust), absoluteOctetPath(t, worker)
	for _, tc := range []struct {
		name    string
		crash   bool
		late    bool
		partial bool
	}{
		{name: "completed turn clears receipt"},
		{name: "server kill preserves receipt and blocks restart", crash: true},
		{name: "server kill preserves partial assistant frames", crash: true, partial: true},
		{name: "server kill after a withheld final result leaves the journal intact", crash: true, late: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			dsn := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
			db, err := sql.Open("sqlite3", dsn)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = db.Close() })

			const job = "prompt-receipt-send"
			const prompt = "Keep this ordinary prompt exactly once."
			const answer = "The provider ran after the prompt checkpoint."
			const partialText = "Unfinished assistant text."
			const nextJob = "prompt-receipt-next"
			const nextPrompt = "Continue from the same journal."
			const nextAnswer = "The reopened journal continued."
			type observation struct {
				snapshot receiptSnapshot
				err      error
			}
			observed := make(chan observation, 1)
			release, closed := make(chan struct{}), make(chan struct{})
			finish := sync.OnceFunc(func() { close(release) })
			defer finish()
			reply := HoldReply("", release, func() {
				snapshot, err := inspectPromptReceipt(t.Context(), db, data, job, prompt, 1)
				observed <- observation{snapshot, err}
				if !tc.crash || tc.late {
					<-release
				}
			}, func() { close(closed) })
			if tc.crash && !tc.late {
				reply.Release = nil
				if tc.partial {
					reply.Chunks = []string{partialText}
				}
			} else {
				reply.Chunks = []string{answer}
			}
			steps := []Step{Fixed(func(req *ChatRequest) error {
				if strings.Count(requestText(req), prompt) != 1 {
					return errors.New("provider did not receive exactly one copy of the submitted prompt")
				}
				return nil
			}, reply)}
			if !tc.crash {
				steps = append(steps, Fixed(func(req *ChatRequest) error {
					if _, err := inspectPromptReceipt(t.Context(), db, data, nextJob, nextPrompt, 3); err != nil {
						return err
					}
					text := requestText(req)
					if strings.Count(text, prompt) != 1 || strings.Count(text, answer) != 1 ||
						strings.Count(text, nextPrompt) != 1 {
						return errors.New("reopened journal did not replay exactly one prior turn")
					}
					return nil
				}, TextReply(nextAnswer)))
			} else if tc.partial || tc.late {
				steps = append(steps, Fixed(func(req *ChatRequest) error {
					text := requestText(req)
					if strings.Count(text, prompt) != 1 || strings.Count(text, nextPrompt) != 1 ||
						strings.Contains(text, partialText) || strings.Contains(text, answer) {
						return fmt.Errorf("repaired history did not preserve only the stopped prompt: %s", text)
					}
					return nil
				}, TextReply(nextAnswer)))
			}
			provider := StartEmulator(steps)
			t.Cleanup(provider.Close)
			bin := serveBinary{
				file: rust, runtime: "Octet",
				flags: []string{"--octet-worker", worker, "--octet-agent", agentID},
				env:   []string{"POLYMUX_MODEL_URL=" + provider.URL, "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey},
			}
			enabled := bin
			enabled.env = append(enabled.env, "POLYMUX_TEST_PROMPT_RECEIPT=1")
			var withheld string
			if tc.late {
				enabled.flags = append([]string(nil), bin.flags...)
				enabled.flags[1], withheld = fencePromptResult(t, home, worker)
			}
			process := startServe(t, enabled, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			receiptPath := filepath.Join(data, ".prompt-checkpoint")
			requireNoPromptReceipt(t, receiptPath)
			wire, err := json.Marshal(contract.SendRequest{ID: job, Text: prompt, AttachmentIDs: []string{}})
			if err != nil {
				t.Fatal(err)
			}
			serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", owner, string(wire), http.StatusAccepted).Body.Close()

			var snapshot receiptSnapshot
			select {
			case got := <-observed:
				if got.err != nil {
					t.Fatal(got.err)
				}
				snapshot = got.snapshot
			case <-time.After(12 * time.Second):
				t.Fatalf("provider did not inspect the prompt checkpoint: calls=%d (%v)", provider.Count(), provider.Done())
			}
			t.Logf("provider opened with a private receipt for %s, entry %s, %d bytes, sha256=%s",
				snapshot.receipt.Run, snapshot.receipt.Entry, snapshot.receipt.Bytes, snapshot.receipt.SHA256)
			snapshot.requireUnchanged(t, receiptPath)
			if tc.crash {
				var partial []byte
				partialPath := snapshot.journalPath + ".partial-assistant-frames"
				if tc.partial {
					for deadline := time.Now().Add(5 * time.Second); ; time.Sleep(10 * time.Millisecond) {
						raw, err := os.ReadFile(partialPath)
						if err == nil && bytes.Contains(raw, []byte(partialText)) {
							partial = raw
							break
						}
						if (err != nil && !errors.Is(err, os.ErrNotExist)) || time.Now().After(deadline) {
							t.Fatalf("partial assistant frames were not written before crash: %v\n%s", err, raw)
						}
					}
				}
				if tc.late {
					finish()
					waitServeSignal(t, closed, "provider did not finish the late-result turn")
					awaitWithheldResult(t, withheld, answer)
					snapshot.journalRaw = snapshot.completedJournal(t, answer)
					var completed bool
					for line := range bytes.SplitSeq(snapshot.journalRaw[snapshot.receipt.Bytes:], []byte("\n")) {
						if bytes.Contains(line, []byte(`"completed-run-v1"`)) &&
							bytes.Contains(line, []byte(`"`+snapshot.receipt.Run+`"`)) {
							completed = true
							break
						}
					}
					if !completed {
						t.Fatal("withheld final_result has no run-specific completion marker after the saved prompt prefix")
					}
					snapshot.requireUnchanged(t, receiptPath)
					requireUnsettledReceipt(t, db, snapshot.receipt)
					t.Log("real worker persisted the assistant and completion marker before the server could receive final_result")
				}
				// Signal only the server. For the in-flight turn, the worker sees host EOF.
				if err := process.pid.Kill(); err != nil {
					t.Fatal(err)
				}
				select {
				case <-closed:
				case <-time.After(5 * time.Second):
					_ = syscall.Kill(-process.pid.Pid, syscall.SIGKILL)
					t.Fatal("provider stream stayed open after the server-only kill")
				}
				if !tc.late {
					t.Log("server-only SIGKILL closed the in-flight provider stream")
				}
				select {
				case err := <-process.done:
					var exit *exec.ExitError
					if !errors.As(err, &exit) || exit.Sys().(syscall.WaitStatus).Signal() != syscall.SIGKILL {
						t.Fatalf("server did not exit from SIGKILL: %v", err)
					}
				case <-time.After(5 * time.Second):
					t.Fatal("server did not exit after SIGKILL")
				}
				lock, err := snapshot.openWriterLock()
				if err != nil {
					t.Fatal(err)
				}
				defer lock.Close()
				for deadline := time.Now().Add(5 * time.Second); ; time.Sleep(10 * time.Millisecond) {
					err := syscall.Flock(int(lock.Fd()), syscall.LOCK_EX|syscall.LOCK_NB)
					if err == nil {
						break
					}
					if err != syscall.EWOULDBLOCK || time.Now().After(deadline) {
						t.Fatalf("could not reacquire the receipt's writer lock: %v", err)
					}
				}
				snapshot.requireUnchanged(t, receiptPath)
				t.Log("reacquired the exact writer lock after host death without changing the journal")

				// The original command also works without the opt-in; a pending receipt must refuse it.
				ctx, cancel := context.WithTimeout(t.Context(), 8*time.Second)
				defer cancel()
				out, err := bin.command(ctx, home, data).CombinedOutput()
				var exit *exec.ExitError
				if !errors.As(err, &exit) || !exit.Exited() || ctx.Err() != nil ||
					!bytes.Contains(out, []byte("pending prompt checkpoint")) ||
					bytes.Contains(out, []byte("Polymux is listening")) {
					t.Fatalf("restart did not refuse before listening: %v\n%s", err, out)
				}
				snapshot.requireUnchanged(t, receiptPath)
				requireUnsettledReceipt(t, db, snapshot.receipt)
				t.Log("restart without opt-in refused before listening and left the receipt and journal intact")
				if tc.partial {
					if raw, err := os.ReadFile(partialPath); err != nil || !bytes.Equal(raw, partial) {
						t.Fatalf("partial assistant frames changed across the handoff: %v\n%s", err, raw)
					}
					t.Log("the writer lock stayed held through restart refusal and the persisted partial frames were unchanged")
				}
				if tc.partial || tc.late {
					recovery := bin
					recovery.env = append(recovery.env, "POLYMUX_TEST_PROMPT_RECEIPT=1")
					checkStoppedRepair(t, recovery, home, data, snapshot, lock, tc.partial)
					restarted := startServe(t, recovery, home, data)
					requireNoPromptReceipt(t, receiptPath)
					if raw, err := os.ReadFile(snapshot.journalPath); err != nil ||
						!bytes.Equal(raw, snapshot.journalRaw[:snapshot.receipt.Bytes]) {
						t.Fatalf("repair did not retain the exact user-only prefix: %v\n%s", err, raw)
					}
					if _, err := os.Lstat(partialPath); !errors.Is(err, os.ErrNotExist) {
						t.Fatalf("repair left partial assistant frames: %v", err)
					}
					wire, err := json.Marshal(contract.SendRequest{ID: nextJob, Text: nextPrompt, AttachmentIDs: []string{}})
					if err != nil {
						t.Fatal(err)
					}
					serveRequest(t, client, "POST", restarted.url+"/threads/"+agentID+"/messages", owner, string(wire), http.StatusAccepted).Body.Close()
					if turn := awaitServeTurn(t, db, nextJob, "completed", "done"); turn.text != nextAnswer {
						t.Fatalf("first turn after repair did not settle: %+v", turn)
					}
					awaitPromptReceiptRemoval(t, receiptPath)
					restarted.stop(t)
				}
			} else {
				finish()
				awaitPromptReceiptRemoval(t, receiptPath)
				var run, jobState, replyState, text string
				err := db.QueryRowContext(t.Context(), `SELECT r.status,j.state,m.status,json_extract(m.data,'$.parts[0].text')
					FROM jobs j JOIN runs r ON r.job_id=j.id JOIN messages m ON m.id=json_extract(r.data,'$.messageID')
					WHERE j.id=? AND r.id=?`, job, snapshot.receipt.Run).Scan(&run, &jobState, &replyState, &text)
				if err != nil || run != "completed" || jobState != "done" || replyState != "done" || text != answer {
					t.Fatalf("receipt cleared before terminal settlement: run=%q job=%q reply=%q text=%q (%v)", run, jobState, replyState, text, err)
				}
				snapshot.completedJournal(t, answer)
				wire, err := json.Marshal(contract.SendRequest{ID: nextJob, Text: nextPrompt, AttachmentIDs: []string{}})
				if err != nil {
					t.Fatal(err)
				}
				serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", owner, string(wire), http.StatusAccepted).Body.Close()
				if turn := awaitServeTurn(t, db, nextJob, "completed", "done"); turn.text != nextAnswer {
					t.Fatalf("second checkpoint did not settle its reply: %+v", turn)
				}
				awaitPromptReceiptRemoval(t, receiptPath)
				process.stop(t)
				requireNoPromptReceipt(t, receiptPath)
				t.Log("both receipts cleared after durable settlement; the second provider call replayed the first turn once")
			}
			if err := provider.Done(); err != nil || provider.Count() != len(steps) {
				t.Fatalf("want %d provider requests: calls=%d (%v)", len(steps), provider.Count(), err)
			}
		})
	}
}

func TestRustServeHTTPStop(t *testing.T) {
	rust, worker := reactionBinaries(t)
	rust, worker = absoluteOctetPath(t, rust), absoluteOctetPath(t, worker)
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	dsn := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", dsn)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })

	const job = "http-stop-send"
	const prompt = "Stop this turn before the provider answers."
	const queuedJob = "http-stop-queued"
	const queuedPrompt = "Withdraw this queued message with the turn."
	const nextJob = "http-stop-next"
	const nextPrompt = "Continue after the stopped turn."
	const nextAnswer = "The stopped conversation continued."

	type observation struct {
		snapshot receiptSnapshot
		err      error
	}
	observed := make(chan observation, 1)
	release, closed := make(chan struct{}), make(chan struct{})
	defer close(release)
	reply := HoldReply("", release, func() {
		snapshot, err := inspectPromptReceipt(t.Context(), db, data, job, prompt, 1)
		observed <- observation{snapshot, err}
	}, func() { close(closed) })
	reply.Release = nil
	provider := StartEmulator([]Step{
		Fixed(func(req *ChatRequest) error {
			if strings.Count(requestText(req), prompt) != 1 {
				return errors.New("provider did not receive exactly one copy of the stopped prompt")
			}
			return nil
		}, reply),
		Fixed(func(req *ChatRequest) error {
			text := requestText(req)
			if strings.Count(text, prompt) != 1 || strings.Count(text, nextPrompt) != 1 ||
				strings.Contains(text, queuedPrompt) {
				return fmt.Errorf("journal after HTTP stop retained the wrong history: %s", text)
			}
			return nil
		}, TextReply(nextAnswer)),
	})
	t.Cleanup(provider.Close)
	bin := serveBinary{
		file: rust, runtime: "Octet",
		flags: []string{"--octet-worker", worker, "--octet-agent", agentID},
		env: []string{"POLYMUX_MODEL_URL=" + provider.URL, "POLYMUX_MODEL=" + evalModel,
			"POLYMUX_MODEL_KEY=" + evalKey, "POLYMUX_TEST_PROMPT_RECEIPT=1"},
	}
	process := startServe(t, bin, home, data)
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	owner := serveOwner(t, data)
	receiptPath := filepath.Join(data, ".prompt-checkpoint")
	requireNoPromptReceipt(t, receiptPath)
	send := func(id, text string) {
		t.Helper()
		wire, err := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		if err != nil {
			t.Fatal(err)
		}
		serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", owner, string(wire), http.StatusAccepted).Body.Close()
	}
	send(job, prompt)
	var snapshot receiptSnapshot
	select {
	case got := <-observed:
		if got.err != nil {
			t.Fatal(got.err)
		}
		snapshot = got.snapshot
	case <-time.After(12 * time.Second):
		t.Fatalf("provider did not inspect the prompt checkpoint: calls=%d (%v)", provider.Count(), provider.Done())
	}
	send(queuedJob, queuedPrompt)
	stopped := serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/stop?queued=1", owner, "", http.StatusOK)
	body, err := io.ReadAll(stopped.Body)
	stopped.Body.Close()
	if err != nil || string(body) != "{\"stopped\":true}\n" {
		t.Fatalf("stop replied %q (%v)", body, err)
	}
	select {
	case <-closed:
	case <-time.After(8 * time.Second):
		t.Fatal("provider stream stayed open after the HTTP stop killed the worker")
	}
	turn := awaitServeTurn(t, db, job, "cancelled", "done")
	if turn.code != "stopped" || turn.reply != "error" {
		t.Fatalf("HTTP stop did not settle the run as stopped: %+v", turn)
	}
	var queuedState, queuedSummary string
	err = db.QueryRowContext(t.Context(), `SELECT j.state,COALESCE(json_extract(r.data,'$.summary'),'')
		FROM jobs j LEFT JOIN runs r ON r.job_id=j.id WHERE j.id=?`, queuedJob).
		Scan(&queuedState, &queuedSummary)
	if err != nil || queuedState != "done" || queuedSummary != "Not dispatched" {
		t.Fatalf("queued work survived the withdrawal: %q %q (%v)", queuedState, queuedSummary, err)
	}
	awaitPromptReceiptRemoval(t, receiptPath)
	if raw, err := os.ReadFile(snapshot.journalPath); err != nil ||
		!bytes.Equal(raw, snapshot.journalRaw[:snapshot.receipt.Bytes]) {
		t.Fatalf("stop did not roll the journal back to the stopped prompt: %v\n%s", err, raw)
	}
	if _, err := os.Lstat(snapshot.journalPath + ".partial-assistant-frames"); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("stop left partial assistant frames: %v", err)
	}
	lock, err := snapshot.openWriterLock()
	if err != nil {
		t.Fatal(err)
	}
	defer lock.Close()
	if err := syscall.Flock(int(lock.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		t.Fatalf("writer lock stayed held after the killed worker: %v", err)
	}
	lock.Close()
	get := serveRequest(t, client, "GET", process.url+"/threads/"+agentID+"/stop", owner, "", http.StatusMethodNotAllowed)
	get.Body.Close()
	if get.Header.Get("Allow") != "POST" {
		t.Fatalf("stop refused with Allow=%q, want POST", get.Header.Get("Allow"))
	}
	serveRequest(t, client, "POST", process.url+"/threads/no-such-thread/stop", owner, "", http.StatusNotFound).Body.Close()
	serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/stop", owner, "", http.StatusOK).Body.Close()
	writable, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	_, err = writable.DB.ExecContext(t.Context(), `INSERT INTO threads(id,agent_id) VALUES('grouped',?)`, agentID)
	_ = writable.Close()
	if err != nil {
		t.Fatal(err)
	}
	serveRequest(t, client, "POST", process.url+"/threads/grouped/stop", owner, "", http.StatusConflict).Body.Close()
	send(nextJob, nextPrompt)
	if next := awaitServeTurn(t, db, nextJob, "completed", "done"); next.text != nextAnswer {
		t.Fatalf("first turn after the HTTP stop did not settle: %+v", next)
	}
	awaitPromptReceiptRemoval(t, receiptPath)
	if err := provider.Done(); err != nil || provider.Count() != 2 {
		t.Fatalf("want two provider requests: calls=%d (%v)", provider.Count(), err)
	}
	process.stop(t)
	requireNoPromptReceipt(t, receiptPath)
	t.Log("HTTP stop committed the Stop, killed the worker, settled its receipt, and the conversation continued")
}

func checkStoppedRepair(t *testing.T, bin serveBinary, home, data string, snapshot receiptSnapshot, lock *os.File, inject bool) {
	t.Helper()
	ctx := t.Context()
	incumbent, err := store.Open(ctx, filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer incumbent.Close()
	stopped, err := incumbent.StopRuns(ctx, agentID)
	if err != nil || !reflect.DeepEqual(stopped, []string{snapshot.receipt.Run}) {
		t.Fatalf("Go Stop did not settle the receipt's run: %v (%v)", stopped, err)
	}
	refused := func(candidate serveBinary, reason string) {
		t.Helper()
		ctx, cancel := context.WithTimeout(ctx, 8*time.Second)
		defer cancel()
		out, err := candidate.command(ctx, home, data).CombinedOutput()
		if ctx.Err() != nil || err == nil || !strings.Contains(string(out), reason) ||
			bytes.Contains(out, []byte("Polymux is listening")) {
			t.Fatalf("repair did not refuse with %q: %v\n%s", reason, err, out)
		}
	}
	refused(bin, "lock")
	if err := syscall.Flock(int(lock.Fd()), syscall.LOCK_UN); err != nil {
		t.Fatal(err)
	}
	if !inject {
		return
	}
	marker := filepath.Join(data, ".prompt-checkpoint")
	alias := snapshot.journalPath + ".alias"
	if err := os.Symlink(snapshot.journalPath, alias); err != nil {
		t.Fatal(err)
	}
	if _, err := incumbent.DB.ExecContext(ctx, `INSERT INTO group_sessions(thread_id,agent_id,path) VALUES(?,?,?)`,
		agentID, agentID, "octet-pending:"+alias); err != nil {
		t.Fatal(err)
	}
	refused(bin, "another Octet pointer owns")
	snapshot.requireUnchanged(t, marker)
	if _, err := incumbent.DB.ExecContext(ctx, `DELETE FROM group_sessions WHERE thread_id=? AND agent_id=?`, agentID, agentID); err != nil {
		t.Fatal(err)
	}
	for _, point := range []string{"partial-unlinked", "journal-truncated", "journal-synced"} {
		injected := bin
		injected.env = append(append([]string(nil), bin.env...), "POLYMUX_TEST_PROMPT_REPAIR_FAIL="+point)
		refused(injected, "injected prompt repair failure: "+point)
		if raw, err := os.ReadFile(marker); err != nil || !bytes.Equal(raw, snapshot.receiptRaw) {
			t.Fatalf("repair lost its checkpoint at %s: %v", point, err)
		}
	}
	t.Log("repair refused a held lock and pending symlink alias, then preserved its receipt across three interrupted retries")
}

func fencePromptResult(t *testing.T, home, worker string) (string, string) {
	t.Helper()
	wrapper := filepath.Join(home, "hold-final-result")
	result := filepath.Join(home, "withheld-final-result")
	quote := func(s string) string { return "'" + strings.ReplaceAll(s, "'", "'\\''") + "'" }
	// Keep stdout open after withholding the result, and exit when host stdin closes.
	body := "#!/bin/sh\nexec 3<&0\n" + quote(worker) + ` "$@" 3<&- | while IFS= read -r line; do
	case "$line" in
		*'"type":"final_result"'*)
			printf '%s\n' "$line" > ` + quote(result) + `
			/bin/cat <&3 >/dev/null
			break ;;
		*) printf '%s\n' "$line" ;;
	esac
done
`
	if err := os.WriteFile(wrapper, []byte(body), 0700); err != nil {
		t.Fatal(err)
	}
	return wrapper, result
}

func awaitWithheldResult(t *testing.T, path, answer string) {
	t.Helper()
	for end := time.Now().Add(12 * time.Second); ; time.Sleep(10 * time.Millisecond) {
		raw, err := os.ReadFile(path)
		if err == nil && bytes.HasSuffix(raw, []byte("\n")) {
			var frame struct {
				Type string
				Data struct{ Status, Output string }
			}
			if err := json.Unmarshal(raw, &frame); err != nil || frame.Type != "final_result" ||
				frame.Data.Status != "completed" || frame.Data.Output != answer {
				t.Fatalf("unexpected withheld final_result: %s (%v)", raw, err)
			}
			return
		}
		if (err != nil && !errors.Is(err, os.ErrNotExist)) || time.Now().After(end) {
			t.Fatalf("real worker did not emit a complete final_result: %s (%v)", raw, err)
		}
	}
}

func requireUnsettledReceipt(t *testing.T, db *sql.DB, r promptReceipt) {
	t.Helper()
	var run, job, reply string
	err := db.QueryRowContext(t.Context(), `SELECT r.status,j.state,m.status
		FROM jobs j JOIN runs r ON r.job_id=j.id JOIN messages m ON m.id=json_extract(r.data,'$.messageID')
		WHERE j.id=? AND r.id=?`, r.Job, r.Run).Scan(&run, &job, &reply)
	if err != nil || run != "running" || job != "running" ||
		(reply != contract.MessageStatusPending && reply != contract.MessageStatusStreaming) {
		t.Fatalf("SQLite did not retain the original in-flight turn: run=%q job=%q reply=%q (%v)", run, job, reply, err)
	}
}

type promptReceipt struct {
	Version uint8  `json:"version"`
	Run     string `json:"run"`
	Job     string `json:"job"`
	Attempt int    `json:"attempt"`
	Journal string `json:"journal"`
	Entry   string `json:"entry"`
	Bytes   int64  `json:"bytes"`
	Device  uint64 `json:"device"`
	Inode   uint64 `json:"inode"`
	SHA256  string `json:"sha256"`
	LockDev uint64 `json:"writer_lock_dev"`
	LockIno uint64 `json:"writer_lock_ino"`
}

type receiptSnapshot struct {
	receipt                  promptReceipt
	receiptRaw, journalRaw   []byte
	receiptInfo, journalInfo os.FileInfo
	journalPath              string
}

func (s receiptSnapshot) openWriterLock() (*os.File, error) {
	lock, err := os.OpenFile(s.journalPath+".writer.lock", os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if err != nil {
		return nil, fmt.Errorf("open pinned writer lock: %w", err)
	}
	info, err := lock.Stat()
	if err != nil {
		lock.Close()
		return nil, err
	}
	stat := info.Sys().(*syscall.Stat_t)
	if !info.Mode().IsRegular() || info.Mode().Perm() != 0600 ||
		uint64(stat.Dev) != s.receipt.LockDev || uint64(stat.Ino) != s.receipt.LockIno {
		lock.Close()
		return nil, fmt.Errorf("receipt does not bind the private writer lock: %+v", s.receipt)
	}
	return lock, nil
}

func (s receiptSnapshot) completedJournal(t *testing.T, answer string) []byte {
	t.Helper()
	raw, messages, _ := readPromptJournal(t, s.journalPath)
	if !bytes.HasPrefix(raw, s.journalRaw) || len(messages) != 2 || messages[1].Parent != s.receipt.Entry ||
		!reflect.DeepEqual(messages[1].Value.Assistant, promptParts(answer)) {
		t.Fatalf("completion did not append one assistant reply to the pinned user entry:\n%s", raw)
	}
	return raw
}

func inspectPromptReceipt(ctx context.Context, db *sql.DB, data, job, prompt string, count int) (receiptSnapshot, error) {
	var got receiptSnapshot
	path := filepath.Join(data, ".prompt-checkpoint")
	info, err := os.Lstat(path)
	if err != nil {
		return got, fmt.Errorf("provider opened without a receipt: %w", err)
	}
	if !info.Mode().IsRegular() || info.Mode().Perm() != 0600 {
		return got, fmt.Errorf("receipt is not a private regular file: %v", info.Mode())
	}
	got.receiptInfo = info
	got.receiptRaw, err = os.ReadFile(path)
	if err != nil {
		return got, err
	}
	if err := json.Unmarshal(got.receiptRaw, &got.receipt); err != nil {
		return got, fmt.Errorf("decode receipt: %w", err)
	}
	r := got.receipt
	if r.Version != 2 || r.Run == "" || r.Job != job || r.Attempt != 1 || r.Entry == "" || r.Bytes <= 0 ||
		r.Journal != filepath.Base(r.Journal) || filepath.Ext(r.Journal) != ".jsonl" {
		return got, fmt.Errorf("invalid receipt for %q: %+v", job, r)
	}
	got.journalPath = filepath.Join(data, "octet", r.Journal)
	lock, err := got.openWriterLock()
	if err != nil {
		return got, err
	}
	defer lock.Close()
	if err := syscall.Flock(int(lock.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != syscall.EWOULDBLOCK {
		return got, fmt.Errorf("worker does not hold the pinned writer lock: %v", err)
	}
	var run, pointer, runState, jobState string
	var attempt int
	err = db.QueryRowContext(ctx, `SELECT r.id,r.status,j.state,json_extract(r.data,'$.attempt'),s.path
		FROM jobs j JOIN runs r ON r.job_id=j.id JOIN sessions s ON s.agent_id=r.agent_id
		WHERE j.id=?`, job).Scan(&run, &runState, &jobState, &attempt, &pointer)
	if err != nil || run != r.Run || attempt != r.Attempt || runState != "running" || jobState != "running" ||
		pointer != "octet:"+got.journalPath {
		return got, fmt.Errorf("receipt %+v does not bind the running turn and its published journal: run=%q attempt=%d runState=%q jobState=%q pointer=%q (%v)",
			r, run, attempt, runState, jobState, pointer, err)
	}
	info, err = os.Lstat(got.journalPath)
	if err != nil {
		return got, fmt.Errorf("inspect pinned journal: %w", err)
	}
	stat := info.Sys().(*syscall.Stat_t)
	if !info.Mode().IsRegular() || uint64(stat.Dev) != r.Device || uint64(stat.Ino) != r.Inode || info.Size() != r.Bytes {
		return got, fmt.Errorf("receipt %+v does not pin the journal's mode, device, inode and size: %v %d %d %d",
			r, info.Mode(), stat.Dev, stat.Ino, info.Size())
	}
	got.journalInfo = info
	got.journalRaw, err = os.ReadFile(got.journalPath)
	if err != nil {
		return got, err
	}
	digest := fmt.Sprintf("%x", sha256.Sum256(got.journalRaw))
	if r.Bytes != int64(len(got.journalRaw)) || r.SHA256 != digest {
		return got, fmt.Errorf("receipt %+v does not match the %d-byte journal with sha256=%s", r, len(got.journalRaw), digest)
	}
	records, complete := bytes.CutSuffix(got.journalRaw, []byte("\n"))
	if !complete {
		return got, errors.New("prompt journal ended with an incomplete record")
	}
	var head string
	var messages []promptRecord
	for line := range bytes.SplitSeq(records, []byte("\n")) {
		var record promptRecord
		if err := json.Unmarshal(line, &record); err != nil {
			return got, fmt.Errorf("decode prompt journal: %w", err)
		}
		switch {
		case record.Type == "entry" && record.Value.Type == "message":
			messages = append(messages, record)
		case record.Type == "head":
			head = record.ID
		}
	}
	if len(messages) != count || head != r.Entry || messages[count-1].ID != r.Entry ||
		messages[count-1].Value.Assistant != nil || messages[count-1].Value.User == nil {
		return got, fmt.Errorf("journal does not have %d messages with the receipt's user entry as head:\n%s", count, got.journalRaw)
	}
	parts := messages[count-1].Value.User.Content
	var copies int
	for _, part := range parts {
		copies += strings.Count(part["Text"], prompt)
	}
	if len(parts) == 0 || !strings.HasPrefix(parts[0]["Text"], "Current UTC time: ") || parts[len(parts)-1]["Text"] != prompt ||
		copies != 1 {
		return got, fmt.Errorf("journal user entry does not contain the clock and exactly one copy of the submitted text: %v", parts)
	}
	return got, nil
}

func (s receiptSnapshot) requireUnchanged(t *testing.T, receiptPath string) {
	t.Helper()
	for _, file := range []struct {
		path string
		want []byte
		info os.FileInfo
	}{{receiptPath, s.receiptRaw, s.receiptInfo}, {s.journalPath, s.journalRaw, s.journalInfo}} {
		info, err := os.Lstat(file.path)
		if err != nil || !os.SameFile(info, file.info) || info.Mode() != file.info.Mode() {
			t.Fatalf("%s no longer has its checkpoint identity and mode: %v (%v)", file.path, info, err)
		}
		if raw, err := os.ReadFile(file.path); err != nil || !bytes.Equal(raw, file.want) {
			t.Fatalf("%s changed from the provider's checkpoint snapshot: %v\n%s", file.path, err, raw)
		}
	}
}

func awaitPromptReceiptRemoval(t *testing.T, path string) {
	t.Helper()
	for end := time.Now().Add(12 * time.Second); ; time.Sleep(10 * time.Millisecond) {
		_, err := os.Lstat(path)
		if errors.Is(err, os.ErrNotExist) {
			return
		}
		if err != nil || time.Now().After(end) {
			t.Fatalf("receipt did not clear after provider finished: %v", err)
		}
	}
}

func requireNoPromptReceipt(t *testing.T, path string) {
	t.Helper()
	if _, err := os.Lstat(path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("expected no pending prompt receipt: %v", err)
	}
}
