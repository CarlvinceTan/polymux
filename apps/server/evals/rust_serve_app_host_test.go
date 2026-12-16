//go:build darwin

package evals

import (
	"context"
	"crypto/sha256"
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
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustServeAppHost(t *testing.T) {
	if os.Getenv("POLYMUX_TEST_LAUNCHD") != "1" {
		t.Skip("set POLYMUX_TEST_LAUNCHD=1 to run a disposable app and job")
	}
	source, goBin := os.Getenv("POLYMUX_PACKAGED_APP"), os.Getenv("POLYMUX_GO_SERVER")
	if source == "" || goBin == "" {
		t.Fatal("set POLYMUX_PACKAGED_APP to a Debug Polymux.app and POLYMUX_GO_SERVER to the Go CLI")
	}
	rust, worker := reactionBinaries(t)
	rust, worker = absoluteOctetPath(t, rust), absoluteOctetPath(t, worker)
	home := absoluteOctetPath(t, t.TempDir())
	data, agents, logs := filepath.Join(home, "data"), filepath.Join(home, "agents"), filepath.Join(home, "logs")
	seedServeAgent(t, data)
	for _, dir := range []string{agents, logs} {
		if err := os.Mkdir(dir, 0700); err != nil {
			t.Fatal(err)
		}
	}
	const update = "disposable-app-host-update"
	marker := filepath.Join(data, "maintenance")
	if err := os.WriteFile(marker, []byte(update), 0600); err != nil {
		t.Fatal(err)
	}
	socket, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := socket.Addr().String()
	socket.Close()
	endpoint := "http://" + address
	const answer = "Reply from the app-installed Rust server."
	provider := StartEmulator([]Step{Fixed(nil, TextReply(answer))})
	t.Cleanup(provider.Close)

	label := serveJobLabel("embedded")
	target := "gui/" + strconv.Itoa(os.Getuid()) + "/" + label
	bundle := "com.flarehq.polymux.app.test." + strings.TrimPrefix(label, "com.flarehq.polymux.server.test.")
	app := filepath.Join(home, "Polymux Host Probe.app")
	plist := filepath.Join(app, "Contents/Info.plist")
	helper := filepath.Join(app, "Contents/Helpers/Polymux Server.app/Contents/MacOS/polymux")
	pack := absoluteOctetPath(t, "../../../scripts/lib/server-app.sh")
	entitlements := absoluteOctetPath(t, "../../Polymux/Polymux-local.entitlements")
	hostCommand(t, "/usr/bin/ditto", source, app)
	hostCommand(t, "/bin/sh", "-eu", "-c", `. "$1"; server_app "$2" "$3" "$4"`, "package", pack, rust, app, bundle+".server")
	hostCommand(t, "/usr/bin/plutil", "-replace", "CFBundleIdentifier", "-string", bundle, plist)
	hostCommand(t, "/usr/bin/plutil", "-insert", "LSUIElement", "-bool", "YES", plist)
	hostCommand(t, "/usr/bin/codesign", "--force", "--deep", "--sign", "-", "--entitlements", entitlements, app)
	t.Cleanup(func() {
		if out, err := exec.Command("/usr/bin/defaults", "delete", bundle).CombinedOutput(); err != nil && !strings.Contains(string(out), "not found") {
			t.Errorf("remove disposable app preferences: %v: %s", err, out)
		}
	})

	env := []string{
		"POLYMUX_RUST_HOST_FIXTURE=1", "POLYMUX_HOST_LABEL=" + label, "POLYMUX_HOST_DIR=" + agents,
		"POLYMUX_DATA_DIR=" + data, "POLYMUX_LOG_DIR=" + logs, "POLYMUX_CLIENT_DIR=" + filepath.Join(home, "client"),
		"POLYMUX_LISTEN=" + address, "POLYMUX_OCTET_HOST=" + worker, "POLYMUX_HOST_OCTET_AGENT=" + agentID,
		"POLYMUX_MODEL_URL=" + provider.URL, "POLYMUX_MODEL=" + evalModel,
	}
	args := []string{"launch", "--profile", label, "--log", filepath.Join(logs, "app.log")}
	for _, entry := range env {
		args = append(args, "--env", entry)
	}
	jobFile := filepath.Join(agents, label+".plist")
	if _, err := os.Lstat(jobFile); !os.IsNotExist(err) {
		t.Fatalf("app profile was not fresh: %v", err)
	}
	t.Cleanup(func() { removeServeJob(t, target) })
	t.Cleanup(func() {
		if t.Failed() {
			if out, err := os.ReadFile(filepath.Join(logs, "app.log")); err == nil {
				t.Logf("disposable app log: %s", out)
			}
		}
	})
	appPID := hostCommand(t, "testcopy", append(args, "--", filepath.Join(app, "Contents/MacOS/Polymux"), "-onboarding.completed", "YES")...)
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
		defer cancel()
		if out, err := exec.CommandContext(ctx, "testcopy", "stop", appPID).CombinedOutput(); err != nil {
			t.Errorf("stop disposable app: %v: %s", err, out)
		}
	})
	pid, found := awaitServeJob(t, target, filepath.Join(logs, "launchd.log"), 0, 1)
	if found != endpoint {
		t.Fatalf("app job listened at %s, want %s", found, endpoint)
	}
	program := hostCommand(t, "/usr/bin/plutil", "-extract", "ProgramArguments.0", "raw", "-o", "-", jobFile)
	if program != helper || !strings.Contains(hostCommand(t, "/bin/launchctl", "print", target), "program = "+helper+"\n") {
		t.Fatalf("launchd did not execute the app's embedded helper: %q, want %q", program, helper)
	}
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 5 * time.Second}
	defer client.CloseIdleConnections()
	serveRequest(t, client, "GET", endpoint+"/health", "", "", 401).Body.Close()
	ready := serveRequest(t, client, "GET", endpoint+"/health", owner, "", 200)
	var info struct {
		Runtime     string
		Maintenance activationStatus
	}
	if err := json.NewDecoder(ready.Body).Decode(&info); err != nil || info.Runtime != "Octet" || info.Maintenance.State != "ready" || info.Maintenance.Active != 0 {
		t.Fatalf("app-installed candidate was not sealed and ready: %+v (%v)", info, err)
	}
	ready.Body.Close()
	awaitCachedChat(t, filepath.Join(appServerDir(filepath.Join(home, "client"), endpoint), "cache.sqlite"), agentID)
	t.Log("the app authenticated to its installed server and cached the seeded chat")
	t.Logf("app PID %s installed embedded Rust as launchd PID %d; owner-authenticated health is ready and sealed", appPID, pid)
	other := absoluteOctetPath(t, t.TempDir())
	conflict := exec.CommandContext(t.Context(), helper, "host", "remove")
	conflict.Env = append(append(os.Environ(), env...), "POLYMUX_DATA_DIR="+filepath.Join(other, "data"),
		"POLYMUX_HOST_DIR="+filepath.Join(other, "agents"), "POLYMUX_LOG_DIR="+filepath.Join(other, "logs"))
	for _, name := range []string{"data", "agents", "logs"} {
		if err := os.Mkdir(filepath.Join(other, name), 0700); err != nil {
			t.Fatal(err)
		}
	}
	if out, err := conflict.CombinedOutput(); err == nil || !strings.Contains(string(out), "belongs to another fixture") {
		t.Fatalf("foreign job removal was not refused: %v: %s", err, out)
	}
	if current, _ := awaitServeJob(t, target, filepath.Join(logs, "launchd.log"), 0, 1); current != pid {
		t.Fatal("foreign fixture changed the installed launchd process")
	}
	msg, _ := json.Marshal(contract.SendRequest{ID: "app-installed-turn", Text: "Chat after app installation.", AttachmentIDs: []string{}})
	sendURL := endpoint + "/threads/" + agentID + "/messages"
	serveRequest(t, client, "POST", sendURL, owner, string(msg), 503).Body.Close()
	if provider.Count() != 0 {
		t.Fatal("sealed server reached the provider")
	}
	status := serveRequest(t, client, "GET", endpoint+"/maintenance", owner, "", 200)
	var sealed activationStatus
	err = json.NewDecoder(status.Body).Decode(&sealed)
	status.Body.Close()
	if err != nil || sealed.Instance == "" {
		t.Fatalf("could not read sealed instance: %v", err)
	}
	for _, probe := range []string{
		`{"id":"` + update + `","action":"activate-fixture","instance":"wrong"}`,
		`{"id":"wrong-update-identity","action":"activate-fixture","instance":"` + sealed.Instance + `"}`,
	} {
		serveRequest(t, client, "POST", endpoint+"/maintenance", owner, probe, 409).Body.Close()
		if seal, err := os.ReadFile(marker); err != nil || string(seal) != update {
			t.Fatalf("mismatched activation changed the seal: %v", err)
		}
	}
	hostCommand(t, goBin, "drain", "--url", endpoint, "--token-file", filepath.Join(data, "devices", "local-token"), "--id", update, "--cancel")
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatalf("activation did not clear the seal: %v", err)
	}
	checkServe(t, client, endpoint, owner, serveBinary{file: rust, runtime: "Octet"})
	serveRequest(t, client, "POST", sendURL, owner, string(msg), 202).Body.Close()
	file := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", file)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	turn := awaitServeTurn(t, db, "app-installed-turn", "completed", "done")
	if turn.text != answer || turn.reply != "done" || provider.Count() != 1 || provider.Done() != nil {
		t.Fatalf("app-installed server did not persist the turn: %+v, calls=%d", turn, provider.Count())
	}
	checkServeEvents(t, client, serveProcess{url: endpoint}, owner, turn)
	t.Log("owner activation cleared the seal; a fresh API chat turn persisted its reply with one provider call")

	cmd := exec.CommandContext(t.Context(), helper, "host", "remove")
	cmd.Env = append(os.Environ(), env...)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("remove app-installed job: %v: %s", err, out)
	}
	awaitJobExit(t, pid, time.Now().Add(3*time.Second))
	if _, err := os.Stat(jobFile); !os.IsNotExist(err) {
		t.Fatalf("job plist remained after host remove: %v", err)
	}
}

func appServerDir(client, address string) string {
	digest := sha256.Sum256([]byte(address))
	return filepath.Join(client, "server-"+hex.EncodeToString(digest[:16]))
}

func awaitCachedChat(t *testing.T, cache, id string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	for ctx.Err() == nil {
		if _, err := os.Stat(cache); err == nil {
			file := (&url.URL{Scheme: "file", Path: cache, RawQuery: "mode=ro"}).String()
			db, err := sql.Open("sqlite3", file)
			if err != nil {
				t.Fatal(err)
			}
			var data []byte
			err = db.QueryRowContext(ctx, `SELECT json FROM metadata WHERE key='threads'`).Scan(&data)
			db.Close()
			var threads []contract.Thread
			if err == nil && json.Unmarshal(data, &threads) == nil {
				for _, thread := range threads {
					if thread.ID == id {
						return
					}
				}
			}
		}
		time.Sleep(100 * time.Millisecond)
	}
	t.Fatalf("app did not cache chat %q from the server", id)
}

func hostCommand(t *testing.T, name string, args ...string) string {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 25*time.Second)
	defer cancel()
	out, err := exec.CommandContext(ctx, name, args...).CombinedOutput()
	if err != nil {
		t.Fatalf("%s: %v: %s", name, err, out)
	}
	return strings.TrimSpace(string(out))
}
