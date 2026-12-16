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
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeAppPairing(t *testing.T) {
	runRustAppPairing(t, "")
}

func TestRustServeAppTunnelPairing(t *testing.T) {
	sidecar := os.Getenv("POLYMUX_DUMBPIPE")
	if sidecar == "" {
		t.Skip("set POLYMUX_DUMBPIPE to the pinned dumbpipe executable for live Iroh")
	}
	runRustAppPairing(t, absoluteOctetPath(t, sidecar))
}

func runRustAppPairing(t *testing.T, sidecar string) {
	t.Helper()
	if os.Getenv("POLYMUX_TEST_LAUNCHD") != "1" {
		t.Skip("set POLYMUX_TEST_LAUNCHD=1 to launch a disposable app")
	}
	source, goBin := os.Getenv("POLYMUX_PACKAGED_APP"), os.Getenv("POLYMUX_GO_SERVER")
	if source == "" || goBin == "" {
		t.Fatal("set POLYMUX_PACKAGED_APP and POLYMUX_GO_SERVER")
	}
	rust, worker := reactionBinaries(t)
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	deviceAddr, publicAddr := serveListenerAddresses(t)
	issuer := "http://" + publicAddr
	bin := serveBinary{
		file: absoluteOctetPath(t, rust), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID,
			"--device-listen", deviceAddr, "--public-listen", publicAddr},
		env: []string{"POLYMUX_MODEL_URL=http://127.0.0.1:1/v1", "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey},
	}
	if sidecar != "" {
		bin.flags = append(bin.flags, "--no-tunnel=false", "--tunnel-sidecar", sidecar)
	}
	process := startServe(t, bin, home, data)
	httpClient := &http.Client{Timeout: 5 * time.Second}
	defer httpClient.CloseIdleConnections()
	serveRequest(t, httpClient, "GET", issuer+"/network/invite", "", "", 401).Body.Close()
	// The unmodified Go client only formats the invitation returned by Rust.
	report := hostCommand(t, goBin, "pair", "--url", issuer, "--token-file", filepath.Join(data, "devices", "local-token"), "--no-qr")
	var link string
	for _, line := range strings.Split(report, "\n") {
		if strings.HasPrefix(line, "polymux://") {
			if link != "" {
				t.Fatal("pair issued more than one link")
			}
			link = line
		}
	}
	invite, err := url.Parse(link)
	if err != nil || invite.Scheme != "polymux" || invite.Host != "connect" ||
		len(invite.Query().Get("token")) != 43 {
		t.Fatal("Rust did not issue a valid pairing invitation")
	}
	origin, route := invite.Query().Get("url"), invite.Query().Get("ticket")
	var firstSidecar int
	var originalSecret []byte
	if sidecar == "" {
		if origin != issuer || route != "" {
			t.Fatal("Rust did not issue a direct link for its actual listener")
		}
	} else {
		if !strings.HasPrefix(route, "endpoint") || !strings.HasPrefix(origin, "http://") ||
			!strings.HasSuffix(origin, ".tunnel.invalid") {
			t.Fatal("Rust invitation would not require live Iroh")
		}
		firstSidecar = childDumbpipe(t, process.pid.Pid, sidecar)
		originalSecret, err = os.ReadFile(filepath.Join(data, "tunnel", "secret"))
		if err != nil || len(originalSecret) != 65 {
			t.Fatalf("Rust did not persist its tunnel identity: %v", err)
		}
	}
	hash := func(text string) string {
		value := sha256.Sum256([]byte(text))
		return hex.EncodeToString(value[:])
	}
	pairDB, err := sql.Open("sqlite3", (&url.URL{
		Scheme: "file", Path: filepath.Join(data, "devices/pairing.db"), RawQuery: "mode=ro&_busy_timeout=500",
	}).String())
	if err != nil {
		t.Fatal(err)
	}
	defer pairDB.Close()
	ticket := hash(invite.Query().Get("token"))
	var claim, paired string
	if err := pairDB.QueryRow(`SELECT claim,device FROM invitations WHERE hash=?`, ticket).Scan(&claim, &paired); err != nil || claim != "" || paired != "" {
		t.Fatalf("expected a fresh unclaimed Rust invitation: %v", err)
	}

	profile := serveJobLabel("pairing")
	bundle := "com.flarehq.polymux.app.test." + strings.TrimPrefix(profile, "com.flarehq.polymux.server.test.")
	app := filepath.Join(home, "Polymux Pairing Probe.app")
	plist := filepath.Join(app, "Contents/Info.plist")
	hostCommand(t, "/usr/bin/ditto", source, app)
	if err := os.RemoveAll(filepath.Join(app, "Contents/Helpers/Polymux Server.app")); err != nil {
		t.Fatal(err)
	}
	hostCommand(t, "/usr/bin/plutil", "-replace", "CFBundleIdentifier", "-string", bundle, plist)
	hostCommand(t, "/usr/bin/plutil", "-insert", "LSUIElement", "-bool", "YES", plist)
	entitlements := absoluteOctetPath(t, "../../Polymux/Polymux-local.entitlements")
	hostCommand(t, "/usr/bin/codesign", "--force", "--deep", "--sign", "-", "--entitlements", entitlements, app)
	t.Cleanup(func() { _ = exec.Command("/usr/bin/defaults", "delete", bundle).Run() })
	initial, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	initialAddr := initial.Addr().String()
	initial.Close()
	clientDir := filepath.Join(home, "client")
	savedDir := appServerDir(clientDir, origin)
	appLog := filepath.Join(home, "app.log")
	t.Cleanup(func() {
		if t.Failed() {
			if data, err := os.ReadFile(appLog); err == nil {
				t.Logf("disposable app log: %s", data)
			}
		}
	})
	var pid string
	t.Cleanup(func() {
		if pid == "" {
			return
		}
		ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
		defer cancel()
		if out, err := exec.CommandContext(ctx, "testcopy", "stop", pid).CombinedOutput(); err != nil {
			t.Errorf("stop disposable paired app: %v: %s", err, out)
		}
	})
	launch := func() {
		t.Helper()
		pid = hostCommand(t, "testcopy", "launch", "--profile", profile, "--log", appLog,
			"--env", "POLYMUX_DATA_DIR="+filepath.Join(home, "not-server-data"), "--env", "POLYMUX_CLIENT_DIR="+clientDir,
			"--env", "POLYMUX_LISTEN="+initialAddr, "--", filepath.Join(app, "Contents/MacOS/Polymux"),
			"-onboarding.completed", "YES")
	}
	launch()
	awaitPairingFile(t, filepath.Join(appServerDir(clientDir, "http://"+initialAddr), "cache.sqlite"))
	credentialFile := filepath.Join(savedDir, "credential.json")
	if _, err := os.Stat(credentialFile); !os.IsNotExist(err) {
		t.Fatalf("app was pre-paired: %v", err)
	}
	deliverAppInvite(t, home, app, pid, link)
	awaitCachedChat(t, filepath.Join(savedDir, "cache.sqlite"), agentID)
	raw, err := os.ReadFile(credentialFile)
	if err != nil {
		t.Fatal(err)
	}
	var saved struct{ Token, Ticket string }
	if err := json.Unmarshal(raw, &saved); err != nil || len(saved.Token) != 43 ||
		saved.Token == invite.Query().Get("token") || saved.Ticket != route {
		t.Fatal("app did not persist a distinct device credential")
	}
	if err := pairDB.QueryRow(`SELECT claim,device FROM invitations WHERE hash=?`, ticket).Scan(&claim, &paired); err != nil || claim != hash(saved.Token) || paired == "" {
		t.Fatalf("Rust did not record the packaged app's claim: %v", err)
	}
	t.Log("the packaged app followed Rust's unchanged pairing link, saved its own credential, and cached the chat")

	hostCommand(t, "testcopy", "stop", pid)
	pid = ""
	process.stop(t)
	if firstSidecar != 0 {
		awaitJobExit(t, firstSidecar, time.Now().Add(3*time.Second))
		_, nextPublic := serveListenerAddresses(t)
		if nextPublic == publicAddr || nextPublic == deviceAddr {
			t.Fatal("could not reserve a distinct forwarding port for the second sidecar")
		}
		for i, arg := range bin.flags {
			if arg == "--public-listen" {
				bin.flags[i+1] = nextPublic
				break
			}
		}
	}
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	const newChat = "after-pairing-restart"
	err = db.Register(t.Context(), []contract.Agent{{ID: newChat, Name: "New chat while client was stopped"}})
	db.Close()
	if err != nil {
		t.Fatal(err)
	}
	process = startServe(t, bin, home, data)
	launch()
	awaitCachedChat(t, filepath.Join(savedDir, "cache.sqlite"), newChat)
	if firstSidecar != 0 {
		second := childDumbpipe(t, process.pid.Pid, sidecar)
		secret, err := os.ReadFile(filepath.Join(data, "tunnel", "secret"))
		if err != nil || string(secret) != string(originalSecret) || second == firstSidecar {
			t.Fatalf("restart did not retain the identity with a replacement sidecar: %v", err)
		}
		hostCommand(t, "testcopy", "stop", pid)
		pid = ""
		process.stop(t)
		awaitJobExit(t, second, time.Now().Add(3*time.Second))
		t.Log("both dumbpipe children exited on shutdown; a new child and forwarding port served the reopened app using its original ticket")
	}
	current, err := os.ReadFile(credentialFile)
	if err != nil || string(current) != string(raw) {
		t.Fatalf("relaunch replaced the paired credential: %v", err)
	}
	var deviceID string
	if err := pairDB.QueryRow(`SELECT device FROM invitations WHERE hash=?`, ticket).Scan(&deviceID); err != nil || deviceID != paired {
		t.Fatalf("relaunch did not retain the original device claim: %v", err)
	}
	t.Log("after restarting both processes, the app reconnected at the same origin and fetched a new chat with its original credential")
	if pid != "" {
		hostCommand(t, "testcopy", "stop", pid)
		pid = ""
		process.stop(t)
	}
}

func childDumbpipe(t *testing.T, parent int, binary string) int {
	t.Helper()
	output := hostCommand(t, "/bin/ps", "-ww", "-axo", "pid=,ppid=,comm=")
	name := filepath.Base(binary)
	for _, line := range strings.Split(output, "\n") {
		fields := strings.Fields(line)
		if len(fields) >= 3 && fields[1] == strconv.Itoa(parent) && filepath.Base(strings.Join(fields[2:], " ")) == name {
			pid, err := strconv.Atoi(fields[0])
			if err == nil {
				return pid
			}
		}
	}
	t.Fatal("no Rust-owned dumbpipe sidecar was running")
	return 0
}

func awaitPairingFile(t *testing.T, file string) {
	t.Helper()
	for end := time.Now().Add(10 * time.Second); time.Now().Before(end); time.Sleep(50 * time.Millisecond) {
		if _, err := os.Stat(file); err == nil {
			return
		}
	}
	t.Fatalf("disposable app did not open its initial cache: %s", file)
}

func deliverAppInvite(t *testing.T, home, app, pid, link string) {
	t.Helper()
	// Deliver the genuine URL-open event to the already running test instance.
	const source = `import AppKit
let args = CommandLine.arguments
let expected = Int32(args[2])!
let target = URL(fileURLWithPath: args[1]).resolvingSymlinksInPath()
let front = NSWorkspace.shared.frontmostApplication?.processIdentifier
guard NSRunningApplication(processIdentifier: expected)?.bundleURL?.resolvingSymlinksInPath() == target else {
    exit(2)
}
let configuration = NSWorkspace.OpenConfiguration()
configuration.activates = false
configuration.createsNewApplicationInstance = false
configuration.promptsUserIfNeeded = false
NSWorkspace.shared.open([URL(string: args[3])!], withApplicationAt: target, configuration: configuration) { app, error in
    guard error == nil, app?.processIdentifier == expected,
          NSWorkspace.shared.frontmostApplication?.processIdentifier == front else { exit(3) }
    exit(0)
}
RunLoop.main.run()
`
	file := filepath.Join(home, "deliver.swift")
	if err := os.WriteFile(file, []byte(source), 0600); err != nil {
		t.Fatal(err)
	}
	hostCommand(t, "/usr/bin/swift", file, app, pid, link)
}
