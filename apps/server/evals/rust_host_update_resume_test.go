//go:build darwin

package evals

import (
	"bufio"
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net"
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
)

func TestRustHostUpdateResumesSealedIncumbent(t *testing.T) {
	if os.Getenv("POLYMUX_TEST_LAUNCHD") != "1" {
		t.Skip("set POLYMUX_TEST_LAUNCHD=1 for disposable launchd jobs")
	}
	goBin := os.Getenv("POLYMUX_GO_SERVER")
	if goBin == "" {
		t.Fatal("set POLYMUX_GO_SERVER to a build-stamped Go incumbent")
	}
	rust, worker := reactionBinaries(t)
	goBin, rust, worker = absoluteOctetPath(t, goBin), absoluteOctetPath(t, rust), absoluteOctetPath(t, worker)
	for _, checkpoint := range []struct{ name, pause, line string }{
		{"sealed", "sealed", "fixture update paused before bootout"},
		{"unloaded", "unloaded", "fixture update paused after bootout"},
		{"renamed", "renamed", "fixture update paused after plist rename"},
		{"candidate", "candidate", "fixture update paused with sealed candidate"},
		{"activated", "activated", "fixture update paused after activation"},
		{"receipt-restart", "activated", "fixture update paused after activation"},
		{"paused-receipt-restart", "activated", "fixture update paused after activation"},
		{"receipt-mode", "activated", "fixture update paused after activation"},
		{"marker-sync", "", ""},
		{"cancelled", "sealed", "fixture update paused before bootout"},
	} {
		t.Run(checkpoint.name, func(t *testing.T) {
			exerciseHostResume(t, goBin, rust, worker, checkpoint.name, checkpoint.pause, checkpoint.line)
		})
	}
}

func exerciseHostResume(t *testing.T, goBin, rust, worker, scenario, checkpoint, pauseLine string) {
	home := absoluteOctetPath(t, t.TempDir())
	data, agents, logs := filepath.Join(home, "data"), filepath.Join(home, "agents"), filepath.Join(home, "logs")
	for _, dir := range []string{data, agents, logs} {
		if err := os.Mkdir(dir, 0700); err != nil {
			t.Fatal(err)
		}
	}
	seedAppUpdateAgent(t, data)
	const reply = "Rust is answering after the update."
	provider := StartEmulator([]Step{Fixed(nil, TextReply(reply))})
	t.Cleanup(provider.Close)

	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := listener.Addr().String()
	listener.Close()
	helper := filepath.Join(home, "Polymux Resume.app", "Contents/Helpers/Polymux Server.app/Contents/MacOS/polymux")
	if err := os.MkdirAll(filepath.Dir(helper), 0700); err != nil {
		t.Fatal(err)
	}
	hostCommand(t, "/usr/bin/install", "-m", "0755", goBin, helper)
	label := serveJobLabel("host-resume-update")
	target := "gui/" + strconv.Itoa(os.Getuid()) + "/" + label
	plist := filepath.Join(agents, label+".plist")
	intent := filepath.Join(agents, label+".update")
	log := filepath.Join(logs, "launchd.log")
	t.Cleanup(func() { removeServeJob(t, target) })
	failMarkerSync := "0"
	if scenario == "marker-sync" {
		failMarkerSync = "1"
	}
	env := append(os.Environ(),
		"POLYMUX_RUST_HOST_FIXTURE=1", "POLYMUX_HOST_IMPORT_PIG=1",
		"POLYMUX_HOST_LABEL="+label, "POLYMUX_HOST_DIR="+agents, "POLYMUX_DATA_DIR="+data,
		"POLYMUX_LOG_DIR="+logs, "POLYMUX_LISTEN="+address, "POLYMUX_NO_MDNS=1", "POLYMUX_TUNNEL=0",
		"POLYMUX_OCTET_HOST="+worker, "POLYMUX_HOST_OCTET_AGENT="+agentID,
		"POLYMUX_MODEL_URL="+provider.URL, "POLYMUX_MODEL="+evalModel,
		"POLYMUX_TEST_HOST_FAIL_MARKER_SYNC="+failMarkerSync,
	)
	run := func(action string, timeout time.Duration) ([]byte, error) {
		ctx, cancel := context.WithTimeout(t.Context(), timeout)
		defer cancel()
		cmd := exec.CommandContext(ctx, helper, "host", action)
		cmd.Env = append(env, "POLYMUX_TEST_HOST_PAUSE=")
		return cmd.CombinedOutput()
	}
	if out, err := run("install", 30*time.Second); err != nil {
		t.Fatalf("install disposable Go: %v: %s", err, out)
	}
	oldPID, endpoint := awaitServeJob(t, target, log, 0, 1)
	original := readResumeFile(t, plist)
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 2 * time.Second}
	defer client.CloseIdleConnections()
	checkServe(t, client, endpoint, owner, serveBinary{file: goBin, runtime: "PiG"})
	readStatus := func() (appUpdateStatus, error) {
		return readAppUpdate(t.Context(), client, endpoint, owner, target)
	}
	incumbent, err := readStatus()
	if err != nil || incumbent.pid != oldPID || incumbent.Instance == "" || incumbent.State != "running" {
		t.Fatalf("could not identify the Go incumbent: %+v (%v)", incumbent, err)
	}

	next := helper + ".next"
	hostCommand(t, "/usr/bin/install", "-m", "0755", rust, next)
	if err := os.Rename(next, helper); err != nil {
		t.Fatal(err)
	}
	marker := filepath.Join(data, "maintenance")
	receipt := filepath.Join(data, ".activation-receipt")
	keepUpdater := scenario == "paused-receipt-restart"
	receiptRestart := scenario == "receipt-restart" || keepUpdater
	pause := func(name, line string) *exec.Cmd {
		t.Helper()
		timeout := 70 * time.Second
		if keepUpdater {
			// Leave time for launchd to restart Rust while this coordinator is stopped.
			timeout += 45 * time.Second
		}
		ctx, cancel := context.WithTimeout(t.Context(), timeout)
		t.Cleanup(cancel)
		cmd := exec.CommandContext(ctx, helper, "host", "update")
		cmd.Env = append(env, "POLYMUX_TEST_HOST_PAUSE="+name)
		awaitPausedUpdater(t, cmd, line)
		return cmd
	}
	var updater *exec.Cmd
	if scenario == "marker-sync" {
		if out, err := run("update", 70*time.Second); !hostUpdateRefused(err) {
			t.Fatalf("marker sync fault did not fail the update: %v: %s", err, out)
		}
	} else {
		updater = pause(checkpoint, pauseLine)
	}

	journalBytes := readResumeFile(t, intent)
	var journal struct {
		ID       string
		OldPlist string `json:"old_plist"`
		NewPlist string `json:"new_plist"`
	}
	if err := json.Unmarshal(journalBytes, &journal); err != nil {
		t.Fatalf("decode update intent: %v", err)
	}
	seal := journal.ID
	if decoded, err := hex.DecodeString(seal); err != nil || len(decoded) != 16 {
		t.Fatalf("invalid maintenance identity %q: %v", seal, err)
	}
	var live appUpdateStatus
	switch scenario {
	case "sealed", "cancelled":
		live = incumbent
		live.State = "ready"
	case "candidate", "activated", "receipt-restart", "paused-receipt-restart", "receipt-mode", "marker-sync":
		wantState := "ready"
		if checkpoint == "activated" {
			wantState = "running"
		}
		live, err = readStatus()
		build := hostCommand(t, rust, "serve", "--version")
		if err != nil || live.pid == oldPID || live.Instance == "" || live.Instance == incumbent.Instance ||
			live.Build != build || live.State != wantState || live.Active != 0 || live.Blocked != 0 {
			t.Fatalf("Rust candidate did not reach %s: %+v (%v), want build %q", wantState, live, err, build)
		}
	}
	checkReceipt := func() {
		t.Helper()
		if got := readResumeFile(t, receipt); string(got) != seal {
			t.Fatalf("activation receipt = %q, want exact maintenance identity %q", got, seal)
		}
	}
	checkQuiet := func() {
		t.Helper()
		if serveOwner(t, data) != owner {
			t.Fatal("owner changed before retry finished")
		}
		if count := provider.Count(); count != 0 {
			t.Fatalf("provider called %d times before the test sent a message", count)
		}
	}
	checkCheckpoint := func() {
		t.Helper()
		if live.pid != 0 {
			got, err := readStatus()
			if err != nil || got != live {
				t.Fatalf("live instance changed: got %+v (%v), want %+v", got, err, live)
			}
			if live.State == "ready" && scenario != "marker-sync" {
				checkHostSeal(t, client, endpoint, owner, seal, live)
			}
		} else {
			checkHostUnloaded(t, target, oldPID)
		}
		if checkpoint == "activated" || scenario == "marker-sync" {
			checkResumeAbsent(t, marker)
		} else if got := readResumeFile(t, marker); string(got) != seal {
			t.Fatalf("maintenance marker changed: got %q, want %q", got, seal)
		}
		if receiptRestart || scenario == "receipt-mode" {
			checkReceipt()
		}
		checkQuiet()
	}
	checkCheckpoint()
	if keepUpdater {
		awaitHostStop(t, updater.Process.Pid)
	} else if updater != nil {
		killHostUpdater(t, updater)
		checkCheckpoint()
	}
	const send = `{"id":"host-resume-chat","text":"Are you running?","attachmentIDs":[]}`
	if live.State == "ready" {
		serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner, send, 503).Body.Close()
	}
	sendReply := func() {
		t.Helper()
		file := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
		db, err := sql.Open("sqlite3", file)
		if err != nil {
			t.Fatal(err)
		}
		defer db.Close()
		serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner, send, 202).Body.Close()
		turn := awaitServeTurn(t, db, "host-resume-chat", "completed", "done")
		if err := provider.Done(); err != nil || turn.text != reply || turn.reply != "done" || turn.attempt != 1 || provider.Count() != 1 {
			t.Fatalf("Rust did not complete one ordinary turn: %+v, provider calls=%d (%v)", turn, provider.Count(), err)
		}
	}
	checkIntentRetained := func() {
		t.Helper()
		if got := readResumeFile(t, intent); !bytes.Equal(got, journalBytes) {
			t.Fatal("refused update changed the update intent")
		}
	}
	switch scenario {
	case "receipt-mode":
		info, err := os.Lstat(receipt)
		if err != nil {
			t.Fatalf("inspect activation receipt: %v", err)
		}
		if !info.Mode().IsRegular() || info.Mode().Perm() != 0600 {
			t.Fatalf("expected a regular activation receipt with mode 0600, got %v", info.Mode())
		}
		if err := os.Chmod(receipt, 0644); err != nil {
			t.Fatalf("set activation receipt mode to 0644: %v", err)
		}
		if out, err := run("update", 8*time.Second); !hostUpdateRefused(err) {
			t.Fatalf("retry accepted an activation receipt with mode 0644: %v: %s", err, out)
		}
		checkCheckpoint()
		checkIntentRetained()
		if err := os.Chmod(receipt, 0600); err != nil {
			t.Fatalf("restore activation receipt permissions: %v", err)
		}
	case "candidate":
		body := `{"id":"` + seal + `","action":"cancel"}`
		serveRequest(t, client, "POST", endpoint+"/maintenance", owner, body, http.StatusConflict).Body.Close()
		checkCheckpoint()
		checkIntentRetained()
		checkResumeAbsent(t, receipt)
	case "marker-sync":
		if out, err := run("update", 8*time.Second); !hostUpdateRefused(err) {
			t.Fatalf("retry accepted ready admission without a marker: %v: %s", err, out)
		}
		checkCheckpoint()
		checkIntentRetained()
		serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner, send, 503).Body.Close()
		checkResumeAbsent(t, receipt)
		priorLog := readResumeFile(t, log)
		killHostCandidate(t, live.pid)
		checkMissingReceiptRestart(t, address, log, priorLog)
		checkResumeAbsent(t, receipt)
		checkResumeAbsent(t, marker)
		checkIntentRetained()
		checkQuiet()
		t.Logf("after candidate PID %d was killed, its launchd replacement refused startup without an activation receipt", live.pid)
		return
	case "cancelled":
		retry := pause("retry", "fixture update paused before resealing Go")
		awaitHostStop(t, retry.Process.Pid)
		checkCheckpoint()
		checkCancelled := func() {
			t.Helper()
			if got, err := readStatus(); err != nil || got != incumbent {
				t.Fatalf("cancelled update changed the Go incumbent: got %+v (%v), want %+v", got, err, incumbent)
			}
			checkResumeAbsent(t, marker)
			checkQuiet()
		}
		body := `{"id":"` + seal + `","action":"cancel"}`
		serveRequest(t, client, "POST", endpoint+"/maintenance", owner, body, 200).Body.Close()
		checkCancelled()
		if err := retry.Process.Signal(syscall.SIGCONT); err != nil {
			t.Fatalf("resume update coordinator: %v", err)
		}
		if err := retry.Wait(); !hostUpdateRefused(err) {
			t.Fatalf("retry accepted a cancelled seal: %v", err)
		}
		checkCancelled()
		checkIntentRetained()
		return
	}
	staged := filepath.Join(agents, label+"."+seal+".staged")
	resumingCandidate := live.pid != 0 && live.pid != oldPID
	candidate := staged
	if checkpoint == "renamed" || resumingCandidate {
		candidate = plist
		checkResumeAbsent(t, staged)
	} else if got := readResumeFile(t, plist); !bytes.Equal(got, original) {
		t.Fatal("original installed plist changed before the rename")
	}
	unit := readResumeFile(t, candidate)
	oldDigest, newDigest := sha256.Sum256(original), sha256.Sum256(unit)
	if oldDigest == newDigest ||
		journal.OldPlist != hex.EncodeToString(oldDigest[:]) || journal.NewPlist != hex.EncodeToString(newDigest[:]) {
		t.Fatalf("journal does not bind maintenance %s to original and candidate plist digests: %+v", seal, journal)
	}
	if receiptRestart {
		killHostCandidate(t, live.pid)
		restarted := awaitReceiptRestart(t, readStatus, live)
		checkServe(t, client, endpoint, owner, serveBinary{file: rust, runtime: "Octet"})
		checkReceipt()
		checkResumeAbsent(t, marker)
		checkQuiet()
		if keepUpdater {
			if err := updater.Process.Signal(syscall.SIGCONT); err != nil {
				t.Fatalf("resume original update coordinator: %v", err)
			}
			if err := updater.Wait(); !hostUpdateRefused(err) {
				t.Fatalf("original coordinator did not refuse the restarted candidate: %v", err)
			}
		} else if out, err := run("update", 8*time.Second); !hostUpdateRefused(err) ||
			!strings.Contains(string(out), "recorded disposable candidate PID changed") {
			t.Fatalf("coordinator did not refuse the changed candidate PID: %v: %s", err, out)
		}
		if got, err := readStatus(); err != nil || got != restarted {
			t.Fatalf("refused update changed the restarted candidate: got %+v (%v), want %+v", got, err, restarted)
		}
		checkIntentRetained()
		checkReceipt()
		checkQuiet()
		sendReply()
		checkIntentRetained()
		t.Logf("receipt for %s reopened Rust as PID %d; journal for PID %d retained", seal, restarted.pid, live.pid)
		return
	}
	if !resumingCandidate {
		hostCommand(t, "/usr/bin/plutil", "-replace", "ThrottleInterval", "-integer", "11", candidate)
		tampered := readResumeFile(t, candidate)
		if bytes.Equal(unit, tampered) {
			t.Fatal("candidate plist tamper did not change its bytes")
		}
		if out, err := run("update", 8*time.Second); !hostUpdateRefused(err) ||
			checkpoint == "sealed" && !strings.Contains(string(out), "update intent does not match") {
			t.Fatalf("changed candidate plist was not refused: %v: %s", err, out)
		}
		checkCheckpoint()
		if got := readResumeFile(t, candidate); !bytes.Equal(got, tampered) {
			t.Fatal("refused update changed the altered candidate plist")
		}
		if err := os.WriteFile(candidate, unit, 0600); err != nil {
			t.Fatal(err)
		}
	}
	if out, err := run("update", 70*time.Second); err != nil {
		logs, _ := os.ReadFile(log)
		t.Fatalf("resume maintenance identity %s: %v: %s\n%s", seal, err, out, logs)
	}
	updated, err := readStatus()
	if err != nil || updated.pid == oldPID || updated.Instance == "" || updated.Instance == incumbent.Instance ||
		updated.State != "running" || updated.Active != 0 || updated.Blocked != 0 {
		t.Fatalf("resume did not activate a new instance: %+v (%v), incumbent %+v", updated, err, incumbent)
	}
	if resumingCandidate && (updated.pid != live.pid || updated.Instance != live.Instance) {
		t.Fatalf("resume replaced the Rust candidate: before %+v, after %+v", live, updated)
	}
	awaitJobExit(t, oldPID, time.Now().Add(3*time.Second))
	checkServe(t, client, endpoint, owner, serveBinary{file: rust, runtime: "Octet"})
	if got, err := os.ReadFile(plist); err != nil || !bytes.Equal(got, unit) {
		t.Fatalf("resume did not install the staged plist for maintenance identity %s: %v", seal, err)
	}
	checkResumeAbsent(t, staged)
	checkResumeAbsent(t, marker)
	checkResumeAbsent(t, intent)
	checkQuiet()
	t.Logf("maintenance %s: coordinator killed at %s; retry finished with Rust PID %d", seal, checkpoint, updated.pid)

	sendReply()
	if out, err := run("update", 8*time.Second); err != nil {
		t.Fatalf("same-build update failed: %v: %s", err, out)
	}
	if got, err := readStatus(); err != nil || got != updated {
		t.Fatalf("same-build update changed Rust: got %+v (%v), want %+v", got, err, updated)
	}
	checkResumeAbsent(t, marker)
	checkResumeAbsent(t, intent)
	if count := provider.Count(); count != 1 {
		t.Fatalf("same-build update dispatched provider work: total calls=%d", count)
	}
}

func readResumeFile(t *testing.T, path string) []byte {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	return data
}

func checkResumeAbsent(t *testing.T, path string) {
	t.Helper()
	if _, err := os.Lstat(path); !os.IsNotExist(err) {
		t.Fatalf("expected %s to be absent: %v", path, err)
	}
}

func checkHostSeal(t *testing.T, client *http.Client, endpoint, owner, seal string, ready appUpdateStatus) {
	t.Helper()
	body := `{"id":"` + seal + `","action":"confirm"}`
	res := serveRequest(t, client, "POST", endpoint+"/maintenance", owner, body, 200)
	defer res.Body.Close()
	var confirmed appUpdateStatus
	if err := json.NewDecoder(res.Body).Decode(&confirmed); err != nil ||
		confirmed.activationStatus != ready.activationStatus || confirmed.Build != ready.Build {
		t.Fatalf("instance did not confirm maintenance identity %s: %+v (%v)", seal, confirmed, err)
	}
}

func killHostCandidate(t *testing.T, pid int) {
	t.Helper()
	if err := syscall.Kill(pid, syscall.SIGKILL); err != nil {
		t.Fatalf("kill launchd candidate PID %d: %v", pid, err)
	}
	awaitJobExit(t, pid, time.Now().Add(5*time.Second))
}

func checkMissingReceiptRestart(t *testing.T, address, log string, priorLog []byte) {
	t.Helper()
	var newLog []byte
	for deadline := time.Now().Add(35 * time.Second); time.Now().Before(deadline); time.Sleep(100 * time.Millisecond) {
		logged := readResumeFile(t, log)
		if !bytes.HasPrefix(logged, priorLog) {
			t.Fatal("launchd log changed before the restart")
		}
		newLog = logged[len(priorLog):]
		if !bytes.Contains(newLog, []byte("fixture activation receipt is missing")) {
			continue
		}
		if launchdReady.Match(newLog) {
			t.Fatalf("candidate restarted a listener without a receipt:\n%s", newLog)
		}
		conn, err := net.DialTimeout("tcp4", address, time.Second)
		if err == nil {
			conn.Close()
			t.Fatalf("the API listener accepted a connection without a receipt:\n%s", newLog)
		}
		if !errors.Is(err, syscall.ECONNREFUSED) {
			t.Fatalf("could not confirm the API listener is absent: %v", err)
		}
		return
	}
	t.Fatalf("launchd did not report refusing a restart without a receipt:\n%s", newLog)
}

func awaitReceiptRestart(t *testing.T, readStatus func() (appUpdateStatus, error), previous appUpdateStatus) appUpdateStatus {
	t.Helper()
	var status appUpdateStatus
	var err error
	for deadline := time.Now().Add(35 * time.Second); time.Now().Before(deadline); time.Sleep(100 * time.Millisecond) {
		status, err = readStatus()
		if err == nil && status.pid != previous.pid && status.Instance != "" && status.Instance != previous.Instance &&
			status.Build == previous.Build && status.State == "running" && status.Active == 0 && status.Blocked == 0 {
			return status
		}
	}
	t.Fatalf("launchd did not restart the activated candidate: before %+v, after %+v (%v)", previous, status, err)
	return appUpdateStatus{}
}

func checkHostUnloaded(t *testing.T, target string, oldPID int) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	out, err := exec.CommandContext(ctx, "/bin/launchctl", "print", target).CombinedOutput()
	if err == nil || !strings.Contains(string(out), "Could not find service") {
		t.Fatalf("launchd job is not confirmed absent: %v: %s", err, out)
	}
	if err := syscall.Kill(oldPID, 0); err != syscall.ESRCH {
		t.Fatalf("incumbent PID %d is not confirmed gone: %v", oldPID, err)
	}
}

func hostUpdateRefused(err error) bool {
	var failure *exec.ExitError
	return errors.As(err, &failure) && failure.Exited()
}

func killHostUpdater(t *testing.T, cmd *exec.Cmd) {
	t.Helper()
	if err := cmd.Process.Kill(); err != nil {
		t.Fatalf("kill update coordinator PID %d: %v", cmd.Process.Pid, err)
	}
	err := cmd.Wait()
	if cmd.ProcessState == nil {
		t.Fatalf("could not reap the update coordinator: %v", err)
	}
	if status, ok := cmd.ProcessState.Sys().(syscall.WaitStatus); !ok || status.Signal() != syscall.SIGKILL {
		t.Fatalf("update coordinator was not killed: %v (%v)", status, err)
	}
}

func awaitHostStop(t *testing.T, pid int) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	for ctx.Err() == nil {
		out, err := exec.CommandContext(ctx, "/bin/ps", "-o", "state=", "-p", strconv.Itoa(pid)).CombinedOutput()
		if err != nil {
			t.Fatalf("inspect paused update coordinator PID %d: %v: %s", pid, err, out)
		}
		if strings.HasPrefix(strings.TrimSpace(string(out)), "T") {
			return
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatalf("update coordinator PID %d did not stop", pid)
}

func awaitPausedUpdater(t *testing.T, cmd *exec.Cmd, pauseLine string) {
	t.Helper()
	stderr, err := cmd.StderrPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if cmd.ProcessState == nil {
			_ = cmd.Process.Kill()
			_ = cmd.Wait()
		}
	})
	var output strings.Builder
	scanner := bufio.NewScanner(stderr)
	for scanner.Scan() {
		line := scanner.Text()
		if line == pauseLine {
			return
		}
		output.WriteString(line + "\n")
	}
	t.Fatalf("update coordinator did not emit %q: %v\n%s", pauseLine, scanner.Err(), output.String())
}
