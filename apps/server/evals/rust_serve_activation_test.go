//go:build darwin

package evals

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
)

func TestRustServeLaunchdActivation(t *testing.T) {
	runServeHandoff(t, false)
}

func TestRustServeLaunchdRollback(t *testing.T) {
	runServeHandoff(t, true)
}

func runServeHandoff(t *testing.T, rollback bool) {
	t.Helper()
	if os.Getenv("POLYMUX_TEST_LAUNCHD") != "1" {
		t.Skip("set POLYMUX_TEST_LAUNCHD=1 to install disposable launchd jobs")
	}
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Fatal("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	goBin = absoluteOctetPath(t, goBin)
	domain := "gui/" + strconv.Itoa(os.Getuid())
	launchctl(t, "print", domain)
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	marker := filepath.Join(data, "maintenance")
	const queuedReply, freshReply = "Queued turn completed.", "New turn completed."
	steps := []Step{Fixed(func(req *ChatRequest) error {
		if _, err := os.Stat(marker); !os.IsNotExist(err) {
			return fmt.Errorf("provider request arrived before the seal was removed: %v", err)
		}
		if !strings.Contains(requestText(req), "Queued on Go while draining.") {
			return fmt.Errorf("provider did not receive the queued text")
		}
		return nil
	}, TextReply(queuedReply))}
	if !rollback {
		steps = append(steps, Fixed(nil, TextReply(freshReply)))
	}
	provider := StartEmulator(steps)
	t.Cleanup(provider.Close)
	goServer := serveBinary{file: goBin, runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	rustServer := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}}
	label := serveJobLabel("handoff")
	target, log := startServeJob(t, domain, label, goServer, home, data, filepath.Join(home, "go-logs"), provider.URL)
	pid, endpoint := awaitServeJob(t, target, log, 0, 1)
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 5 * time.Second}
	defer client.CloseIdleConnections()
	checkServe(t, client, endpoint, owner, goServer)
	pairs, err := device.Open(t.Context(), data, "localhost")
	if err != nil {
		t.Fatal(err)
	}
	paired, err := pairs.IssueAppToken(t.Context(), "Disposable paired client")
	pairs.Close()
	if err != nil {
		t.Fatal(err)
	}
	file := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", file)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()

	const update = "disposable-launchd-update-001"
	control := func(endpoint, token, id, action string, status int) *http.Response {
		t.Helper()
		body, _ := json.Marshal(map[string]string{"id": id, "action": action})
		return serveRequest(t, client, "POST", endpoint+"/maintenance", token, string(body), status)
	}
	send := func(endpoint, id, text string, status int) *http.Response {
		t.Helper()
		body, _ := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		return serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner, string(body), status)
	}
	runDrain := func(endpoint string, flags ...string) ([]byte, error) {
		t.Helper()
		args := []string{"drain", "--url", endpoint, "--token-file", filepath.Join(data, "devices", "local-token")}
		ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
		defer cancel()
		return exec.CommandContext(ctx, goBin, append(args, flags...)...).CombinedOutput()
	}
	drain := func(endpoint string, flags ...string) []byte {
		t.Helper()
		out, err := runDrain(endpoint, flags...)
		if err != nil {
			t.Fatalf("Go drain %v: %v: %s", flags, err, out)
		}
		return out
	}
	queued := func() {
		t.Helper()
		var state string
		if err := db.QueryRow(`SELECT state FROM jobs WHERE id='queued-before-seal'`).Scan(&state); err != nil || state != "queued" || provider.Count() != 0 {
			t.Fatalf("sealed queue changed: state=%q provider calls=%d (%v)", state, provider.Count(), err)
		}
	}
	assertMarker := func() {
		t.Helper()
		if value, err := os.ReadFile(marker); err != nil || string(value) != update {
			t.Fatalf("maintenance marker: %q (%v)", value, err)
		}
	}
	begin := control(endpoint, owner, update, "begin", 200)
	var beginning activationStatus
	if err := json.NewDecoder(begin.Body).Decode(&beginning); err != nil || beginning.State != "draining" {
		t.Fatalf("Go did not start draining: %+v (%v)", beginning, err)
	}
	begin.Body.Close()
	if rollback {
		confirm := control(endpoint, owner, update, "confirm", 200)
		var status activationStatus
		err := json.NewDecoder(confirm.Body).Decode(&status)
		confirm.Body.Close()
		if err != nil || status.State != "draining" || status.Instance != beginning.Instance {
			t.Fatalf("Go confirmation changed a draining instance: %+v (%v)", status, err)
		}
	}
	send(endpoint, "queued-before-seal", "Queued on Go while draining.", 202).Body.Close()
	drain(endpoint, "--id", update)
	goSeal := decodeActivationStatus(t, drain(endpoint, "--status", "--ready"))
	assertMarker()
	queued()
	t.Logf("Go drain sealed instance %s with one queued turn and zero provider calls", goSeal.Instance)
	removeServeJob(t, target)
	awaitJobExit(t, pid, time.Now().Add(3*time.Second))

	candidate := rustServer
	var previous string
	if rollback {
		candidate, previous = stageRollback(t, home, data, goServer, rustServer)
	}
	target, log = startServeJob(t, domain, label, candidate, home, data, filepath.Join(home, "rust-logs"), provider.URL)
	pid, endpoint = awaitServeJob(t, target, log, pid, 1)
	if serveOwner(t, data) != owner {
		t.Fatal("candidate rotated the owner token")
	}
	version, err := exec.Command(rustServer.file, "serve", "--version").Output()
	if err != nil {
		t.Fatal(err)
	}
	rustSeal := decodeActivationStatus(t, drain(endpoint, "--status", "--ready", "--build", strings.TrimSpace(string(version))))
	if rustSeal.Instance == goSeal.Instance {
		t.Fatal("candidate reused the old process's maintenance instance")
	}
	health := serveRequest(t, client, "GET", endpoint+"/health", owner, "", 200)
	var info struct {
		Runtime     string
		Maintenance activationStatus
	}
	if err := json.NewDecoder(health.Body).Decode(&info); err != nil || info.Runtime != rustServer.runtime || info.Maintenance.State != "ready" ||
		info.Maintenance.Active != 0 || info.Maintenance.Blocked != 0 {
		t.Fatalf("candidate health did not report the seal: %+v (%v)", info, err)
	}
	health.Body.Close()
	refused := send(endpoint, "rejected-while-sealed", "Do not persist this turn.", 503)
	var body struct{ Code string }
	if err := json.NewDecoder(refused.Body).Decode(&body); err != nil || body.Code != "updating" || refused.Header.Get("Retry-After") != "2" {
		t.Fatalf("sealed send did not return updating and Retry-After: %v (%v)", body, err)
	}
	refused.Body.Close()
	serveRequest(t, client, "GET", endpoint+"/maintenance", paired, "", 200).Body.Close()
	control(endpoint, paired, update, "cancel", 403).Body.Close()
	control(endpoint, owner, "different-launchd-update-001", "cancel", 409).Body.Close()
	cancel, _ := json.Marshal(map[string]string{"id": update, "action": "cancel"})
	serveRequest(t, client, "PUT", endpoint+"/maintenance", owner, string(cancel), 405).Body.Close()
	assertMarker()
	queued()
	var rejected int
	if err := db.QueryRow(`SELECT count(*) FROM messages WHERE id='rejected-while-sealed'`).Scan(&rejected); err != nil || rejected != 0 {
		t.Fatalf("sealed write persisted a message: %d (%v)", rejected, err)
	}
	t.Log("Go CLI verified candidate ready; Rust rejected writes and unauthorized activation without claiming the queued turn")

	if rollback {
		// A failed legacy drain must never run its compensating cancel on Rust.
		if out, err := runDrain(endpoint, "--id", update); err == nil || !strings.Contains(string(out), "HTTP 503") {
			t.Fatalf("legacy drain did not fail closed: %v: %s", err, out)
		}
		control(endpoint, paired, update, "confirm", 403).Body.Close()
		control(endpoint, owner, "different-launchd-update-001", "confirm", 409).Body.Close()
		script := absoluteOctetPath(t, "../../../scripts/lib/drain.sh")
		plist := filepath.Join(home, label+".plist")
		runRollback := func(address string) ([]byte, error) {
			t.Helper()
			ctx, cancel := context.WithTimeout(t.Context(), 65*time.Second)
			defer cancel()
			const invoke = `. "$1"
DOMAIN=$2 LABEL=$3 PLIST=$4
rollback_server "$5" "$6" "$7" "$8"`
			cmd := exec.CommandContext(ctx, "/bin/sh", "-eu", "-c", invoke, "rollback", script,
				domain, label, plist, previous, candidate.file, data, address)
			return cmd.CombinedOutput()
		}
		// A stale installer ID and a failed HTTP probe must not unload a live job.
		if err := os.WriteFile(marker, []byte("different-launchd-update-001"), 0600); err != nil {
			t.Fatal(err)
		}
		if out, err := runRollback(endpoint); err == nil || !strings.Contains(string(out), "409") {
			t.Fatalf("rollback did not reject the stale marker: %v: %s", err, out)
		}
		if value, err := os.ReadFile(marker); err != nil || string(value) != "different-launchd-update-001" {
			t.Fatalf("failed rollback changed the stale marker: %q (%v)", value, err)
		}
		if err := os.WriteFile(marker, []byte(update), 0600); err != nil {
			t.Fatal(err)
		}
		if out, err := runRollback("http://127.0.0.1:0"); err == nil || !strings.Contains(string(out), "curl:") {
			t.Fatalf("rollback did not reject the unreachable candidate address: %v: %s", err, out)
		}
		assertMarker()
		queued()
		if current, _ := awaitServeJob(t, target, log, 0, 1); current != pid {
			t.Fatal("failed confirmation replaced the candidate")
		}
		if got := decodeActivationStatus(t, drain(endpoint, "--status", "--ready")); got.Instance != rustSeal.Instance {
			t.Fatal("failed confirmation changed the candidate instance")
		}
		t.Log("rollback rejected stale ID and unreachable HTTP without stopping or unsealing Rust")
		out, err := runRollback(endpoint)
		if err != nil {
			t.Fatalf("deploy rollback: %v: %s", err, out)
		}
		if _, err := os.Stat(marker); !os.IsNotExist(err) || serveOwner(t, data) != owner {
			t.Fatalf("rollback did not reactivate the original owner: %v", err)
		}
		restored, err := os.ReadFile(candidate.file)
		want, wantErr := os.ReadFile(previous)
		if err != nil || wantErr != nil || string(restored) != string(want) {
			t.Fatalf("rollback did not restore the previous executable: %v, %v", err, wantErr)
		}
		job, err := exec.Command("/bin/launchctl", "print", target).Output()
		if current := launchdPID.FindSubmatch(job); err != nil || len(current) == 0 || string(current[1]) == strconv.Itoa(pid) {
			t.Fatalf("rollback did not restore a new process under %s: %v", label, err)
		}
		awaitJobExit(t, pid, time.Now().Add(3*time.Second))
		old := awaitServeTurn(t, db, "queued-before-seal", "completed", "done")
		send(endpoint, "queued-before-seal", "Queued on Go while draining.", 200).Body.Close()
		checkServeEvents(t, client, serveProcess{url: endpoint}, owner, old)
		checkServe(t, client, endpoint, owner, goServer)
		if old.reply != "done" || old.text != queuedReply || old.attempt != 1 || provider.Count() != 1 || provider.Done() != nil {
			t.Fatalf("rolled-back turn did not complete once: %+v calls=%d", old, provider.Count())
		}
		removeServeJob(t, target)
		t.Logf("deploy rollback restored and activated Go under %s; queued job completed once on attempt 1 and duplicate returned 200", label)
		return
	}
	drain(endpoint, "--id", update, "--cancel")
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatalf("activation did not remove the maintenance marker: %v", err)
	}
	old := awaitServeTurn(t, db, "queued-before-seal", "completed", "done")
	send(endpoint, "rejected-while-sealed", "Do not persist this turn.", 202).Body.Close()
	fresh := awaitServeTurn(t, db, "rejected-while-sealed", "completed", "done")
	if old.text != queuedReply || fresh.text != freshReply || provider.Count() != 2 || provider.Done() != nil {
		t.Fatalf("activation did not complete exactly two turns: old=%+v new=%+v calls=%d", old, fresh, provider.Count())
	}
	checkServe(t, client, endpoint, owner, rustServer)
	removeServeJob(t, target)
	t.Log("owner activation removed the seal; the Go-queued turn and a new Rust send each completed once")
}

func stageRollback(t *testing.T, home, data string, goServer, rustServer serveBinary) (serveBinary, string) {
	t.Helper()
	// The production swap keeps the plist fixed. These test launchers only
	// supply each real binary's different loopback-only serve flags.
	quote := func(value string) string { return "'" + strings.ReplaceAll(value, "'", "'\\''") + "'" }
	launcher := func(file string, bin serveBinary, agents string) {
		t.Helper()
		var args string
		for _, flag := range bin.flags {
			args += " " + quote(flag)
		}
		script := fmt.Sprintf("#!/bin/sh\nif [ \"$1\" = serve ]; then\n%s exec %s \"$@\"%s\nfi\nexec %s \"$@\"\n",
			agents, quote(bin.file), args, quote(bin.file))
		if err := os.WriteFile(file, []byte(script), 0700); err != nil {
			t.Fatal(err)
		}
	}
	installed, previous := filepath.Join(home, "polymux"), filepath.Join(home, "polymux.prev")
	launcher(installed, rustServer, "")
	launcher(previous, goServer, "POLYMUX_AGENTS="+quote(filepath.Join(data, "agents.json")))
	socket, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	listen := socket.Addr().String()
	socket.Close()
	return serveBinary{file: installed, runtime: rustServer.runtime, env: []string{"POLYMUX_LISTEN=" + listen}}, previous
}

type activationStatus struct {
	Instance string
	State    string
	Active   int
	Blocked  int
}

func decodeActivationStatus(t *testing.T, body []byte) activationStatus {
	t.Helper()
	var status activationStatus
	if err := json.Unmarshal(body, &status); err != nil || status.Instance == "" || status.State != "ready" || status.Active != 0 || status.Blocked != 0 {
		t.Fatalf("invalid ready status: %s (%v)", body, err)
	}
	return status
}
