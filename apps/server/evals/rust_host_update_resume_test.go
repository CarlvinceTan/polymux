//go:build darwin

package evals

import (
	"bufio"
	"bytes"
	"context"
	"database/sql"
	"encoding/hex"
	"encoding/json"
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
	log := filepath.Join(logs, "launchd.log")
	t.Cleanup(func() { removeServeJob(t, target) })
	env := append(os.Environ(),
		"POLYMUX_RUST_HOST_FIXTURE=1", "POLYMUX_HOST_IMPORT_PIG=1",
		"POLYMUX_HOST_LABEL="+label, "POLYMUX_HOST_DIR="+agents, "POLYMUX_DATA_DIR="+data,
		"POLYMUX_LOG_DIR="+logs, "POLYMUX_LISTEN="+address, "POLYMUX_NO_MDNS=1", "POLYMUX_TUNNEL=0",
		"POLYMUX_OCTET_HOST="+worker, "POLYMUX_HOST_OCTET_AGENT="+agentID,
		"POLYMUX_MODEL_URL="+provider.URL, "POLYMUX_MODEL="+evalModel,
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
	ctx, cancel := context.WithTimeout(t.Context(), 70*time.Second)
	defer cancel()
	crash := exec.CommandContext(ctx, helper, "host", "update")
	crash.Env = append(env, "POLYMUX_TEST_HOST_PAUSE=sealed")
	awaitPausedUpdater(t, crash)

	seal, err := os.ReadFile(marker)
	if err != nil {
		t.Fatalf("coordinator paused without a durable seal: %v", err)
	}
	if decoded, err := hex.DecodeString(string(seal)); err != nil || len(decoded) != 16 {
		t.Fatalf("invalid maintenance identity %q: %v", seal, err)
	}
	ready := incumbent
	ready.State = "ready"
	checkSealed := func() {
		t.Helper()
		got, err := readStatus()
		if err != nil || got != ready {
			t.Fatalf("sealed Go instance changed: got %+v (%v), want %+v", got, err, ready)
		}
		body := `{"id":"` + string(seal) + `","action":"confirm"}`
		res := serveRequest(t, client, "POST", endpoint+"/maintenance", owner, body, 200)
		defer res.Body.Close()
		var confirmed appUpdateStatus
		if err := json.NewDecoder(res.Body).Decode(&confirmed); err != nil ||
			confirmed.activationStatus != ready.activationStatus || confirmed.Build != ready.Build {
			t.Fatalf("Go did not confirm maintenance identity %s: %+v (%v)", seal, confirmed, err)
		}
		if got, err := os.ReadFile(marker); err != nil || !bytes.Equal(got, seal) {
			t.Fatalf("maintenance marker changed: got %q (%v), want %q", got, err, seal)
		}
		if count := provider.Count(); count != 0 {
			t.Fatalf("provider called %d times before activation", count)
		}
	}
	checkSealed()
	if err := crash.Process.Kill(); err != nil {
		t.Fatalf("kill update coordinator PID %d: %v", crash.Process.Pid, err)
	}
	err = crash.Wait()
	if crash.ProcessState == nil {
		t.Fatalf("could not reap the update coordinator: %v", err)
	}
	if status, ok := crash.ProcessState.Sys().(syscall.WaitStatus); !ok || status.Signal() != syscall.SIGKILL {
		t.Fatalf("update coordinator was not killed: %v (%v)", status, err)
	}
	checkSealed()
	const send = `{"id":"host-resume-chat","text":"Are you running?","attachmentIDs":[]}`
	serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner, send, 503).Body.Close()
	plist := filepath.Join(agents, label+".plist")
	staged := filepath.Join(agents, label+"."+string(seal)+".staged")
	unit, err := os.ReadFile(staged)
	if err != nil {
		t.Fatal(err)
	}
	hostCommand(t, "/usr/bin/plutil", "-replace", "ThrottleInterval", "-integer", "11", staged)
	if out, err := run("update", 8*time.Second); err == nil || !strings.Contains(string(out), "update intent does not match") {
		t.Fatalf("changed staged plist was not refused: %v: %s", err, out)
	}
	checkSealed()
	if err := os.WriteFile(staged, unit, 0600); err != nil {
		t.Fatal(err)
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
	awaitJobExit(t, oldPID, time.Now().Add(3*time.Second))
	checkServe(t, client, endpoint, owner, serveBinary{file: rust, runtime: "Octet"})
	if got, err := os.ReadFile(plist); err != nil || !bytes.Equal(got, unit) {
		t.Fatalf("resume did not install the staged plist for maintenance identity %s: %v", seal, err)
	}
	if _, err := os.Lstat(staged); !os.IsNotExist(err) {
		t.Fatalf("resume did not consume the original staged plist: %v", err)
	}
	if _, err := os.Lstat(marker); !os.IsNotExist(err) {
		t.Fatalf("activation did not clear the maintenance marker: %v", err)
	}
	if serveOwner(t, data) != owner || provider.Count() != 0 {
		t.Fatalf("activation changed the owner or dispatched provider work: calls=%d", provider.Count())
	}
	t.Logf("maintenance %s: coordinator kill and altered plist left Go PID %d sealed; retry activated Rust PID %d", seal, oldPID, updated.pid)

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
	if out, err := run("update", 8*time.Second); err != nil {
		t.Fatalf("same-build update failed: %v: %s", err, out)
	}
	if got, err := readStatus(); err != nil || got != updated {
		t.Fatalf("same-build update changed Rust: got %+v (%v), want %+v", got, err, updated)
	}
	if _, err := os.Lstat(marker); !os.IsNotExist(err) {
		t.Fatalf("same-build update left a maintenance marker: %v", err)
	}
}

func awaitPausedUpdater(t *testing.T, cmd *exec.Cmd) {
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
		if line == "fixture update paused before bootout" {
			return
		}
		output.WriteString(line + "\n")
	}
	t.Fatalf("update coordinator did not pause before bootout: %v\n%s", scanner.Err(), output.String())
}
