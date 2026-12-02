//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustServeWorkerDiesWithHost(t *testing.T) {
	binary, worker := reactionBinaries(t)
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	if err := os.Symlink(absoluteOctetPath(t, worker), filepath.Join(home, "worker")); err != nil {
		t.Fatal(err)
	}
	wrapper := filepath.Join(home, "worker-with-pid")
	const shim = "#!/bin/sh\nprintf '%s\\n' \"$$\" > worker.pid\nexec \"${0%/*}/worker\"\n"
	if err := os.WriteFile(wrapper, []byte(shim), 0700); err != nil {
		t.Fatal(err)
	}
	held, closed := make(chan struct{}), make(chan struct{})
	const answer = "Fresh reply after the server-only kill."
	provider := StartEmulator([]Step{
		Fixed(nil, HoldReply("", nil, func() { close(held) }, func() { close(closed) })),
		Fixed(nil, TextReply(answer)),
	})
	t.Cleanup(provider.Close)
	bin := serveBinary{
		file: absoluteOctetPath(t, binary), runtime: "Octet",
		flags: []string{"--octet-worker", wrapper, "--octet-agent", agentID},
		env:   []string{"POLYMUX_MODEL_URL=" + provider.URL, "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey},
	}
	process := startServe(t, bin, home, data)
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 5 * time.Second}
	defer client.CloseIdleConnections()
	file := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", file)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	send := func(p serveProcess, id, text string) {
		t.Helper()
		wire, err := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		if err != nil {
			t.Fatal(err)
		}
		serveRequest(t, client, "POST", p.url+"/threads/"+agentID+"/messages", owner, string(wire), 202).Body.Close()
	}
	send(process, "host-kill", "Hold the first request open.")
	waitServeSignal(t, held, "provider did not receive the first turn")
	first := awaitServeTurn(t, db, "host-kill", "running", "running")
	raw, err := os.ReadFile(filepath.Join(data, "octet", "worker.pid"))
	if err != nil {
		t.Fatal(err)
	}
	pid, err := strconv.Atoi(strings.TrimSpace(string(raw)))
	if err != nil || pid <= 1 || pid == process.pid.Pid {
		t.Fatalf("invalid worker PID %q (%v)", raw, err)
	}
	group := process.pid.Pid
	if got, err := syscall.Getpgid(pid); err != nil || got != group {
		t.Fatalf("worker PID %d is not in the test server's group: %d (%v)", pid, got, err)
	}
	if !serveWorkerAlive(t, pid) {
		t.Fatal("worker exited before the server-only kill")
	}
	killedHost := false
	workerExited := false
	t.Cleanup(func() {
		if got, err := syscall.Getpgid(pid); killedHost && !workerExited && err == nil && got == group && serveWorkerAlive(t, pid) {
			_ = syscall.Kill(pid, syscall.SIGKILL)
		}
	})
	if err := process.pid.Kill(); err != nil {
		t.Fatal(err)
	}
	killedHost = true
	t.Logf("sent SIGKILL only to server PID %d; worker PID %d was not signaled", process.pid.Pid, pid)
	select {
	case <-closed:
	case <-time.After(3 * time.Second):
		t.Fatal("provider connection stayed open after the server-only kill")
	}
	for deadline := time.Now().Add(3 * time.Second); serveWorkerAlive(t, pid); time.Sleep(20 * time.Millisecond) {
		if time.Now().After(deadline) {
			t.Fatalf("worker PID %d still running after provider disconnect", pid)
		}
	}
	workerExited = true
	select {
	case <-process.done:
	case <-time.After(3 * time.Second):
		t.Fatal("server did not exit after SIGKILL")
	}
	t.Logf("provider disconnected and worker PID %d exited before restart", pid)

	bin.flags[1] = absoluteOctetPath(t, worker)
	process = startServe(t, bin, home, data)
	failed := awaitServeTurn(t, db, "host-kill", "failed", "done")
	if failed.id != first.id || failed.replyID != first.replyID || failed.attempt != first.attempt+1 ||
		failed.reply != "error" || provider.Count() != 1 {
		t.Fatalf("unexpected recovery: before=%+v after=%+v calls=%d", first, failed, provider.Count())
	}
	send(process, "after-host-kill", "Send a new message after restart.")
	fresh := awaitServeTurn(t, db, "after-host-kill", "completed", "done")
	if err := provider.Done(); err != nil || provider.Count() != 2 || fresh.text != answer || fresh.reply != "done" {
		t.Fatalf("fresh reply did not persist: %+v, provider calls=%d (%v)", fresh, provider.Count(), err)
	}
	process.stop(t)
	t.Log("restart settled the interrupted run without provider retry; fresh reply persisted")
}

func serveWorkerAlive(t *testing.T, pid int) bool {
	t.Helper()
	out, err := exec.Command("/bin/ps", "-o", "stat=", "-p", strconv.Itoa(pid)).Output()
	state := strings.TrimSpace(string(out))
	if exit, ok := err.(*exec.ExitError); ok && exit.ExitCode() == 1 && state == "" {
		return false // No such PID.
	}
	if err != nil || state == "" {
		t.Fatalf("look up worker PID %d: %q (%v)", pid, state, err)
	}
	return !strings.HasPrefix(state, "Z") // An exited orphan may still await reaping.
}
