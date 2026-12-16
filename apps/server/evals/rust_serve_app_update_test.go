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

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeAppUpdate(t *testing.T) {
	if os.Getenv("POLYMUX_TEST_LAUNCHD") != "1" {
		t.Skip("set POLYMUX_TEST_LAUNCHD=1 to run a disposable app and job")
	}
	source, goBin := os.Getenv("POLYMUX_PACKAGED_APP"), os.Getenv("POLYMUX_GO_SERVER")
	rust, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if source == "" || goBin == "" || rust == "" || worker == "" {
		t.Fatal("set POLYMUX_PACKAGED_APP to a Debug Polymux.app and POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST to the test binaries")
	}
	signer := localFixtureSigner(t)
	source, goBin = absoluteOctetPath(t, source), absoluteOctetPath(t, goBin)
	rust, worker = absoluteOctetPath(t, rust), absoluteOctetPath(t, worker)
	rustBuild := hostCommand(t, rust, "serve", "--version")
	if rustBuild == "" || rustBuild == "unknown" {
		t.Fatal("build the Rust fixture with an explicit POLYMUX_BUILD_SHA")
	}
	home := absoluteOctetPath(t, t.TempDir())
	data, agents, logs := filepath.Join(home, "data"), filepath.Join(home, "agents"), filepath.Join(home, "logs")
	clientDir := filepath.Join(home, "client")
	for _, dir := range []string{data, agents, logs, clientDir} {
		if err := os.Mkdir(dir, 0700); err != nil {
			t.Fatal(err)
		}
	}
	socket, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := socket.Addr().String()
	socket.Close()
	endpoint := "http://" + address
	const oldText, oldReply = "Remember the orchard.", "The orchard is north."
	const newText, newReply = "Where is the orchard?", "North."
	provider := StartEmulator([]Step{
		Fixed(nil, TextReply(oldReply)),
		Fixed(func(req *ChatRequest) error {
			var history []string
			for _, msg := range req.Messages {
				for _, text := range []string{oldText, oldReply, newText} {
					for range strings.Count(contentText(msg.Content), text) {
						history = append(history, msg.Role+":"+text)
					}
				}
			}
			want := "user:" + oldText + "\nassistant:" + oldReply + "\nuser:" + newText
			if strings.Join(history, "\n") != want {
				return fmt.Errorf("Rust provider received incorrect Go context: %q", history)
			}
			return nil
		}, TextReply(newReply)),
	})
	t.Cleanup(func() {
		provider.Close()
		if failures := provider.Failures(); len(failures) != 0 {
			t.Errorf("model fixture failures: %s", strings.Join(failures, "; "))
		}
	})
	key := filepath.Join(data, "model.key")
	model, err := json.Marshal(map[string]string{"url": provider.URL, "model": evalModel, "keyFile": key})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(key, []byte(evalKey), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(data, "model.json"), model, 0600); err != nil {
		t.Fatal(err)
	}
	seedAppUpdateAgent(t, data)

	label := serveJobLabel("app-update")
	target := "gui/" + strconv.Itoa(os.Getuid()) + "/" + label
	bundle := "com.flarehq.polymux.app.test." + strings.TrimPrefix(label, "com.flarehq.polymux.server.test.")
	app := filepath.Join(home, "Polymux Host Update.app")
	plist := filepath.Join(app, "Contents/Info.plist")
	helperBundle := filepath.Join(app, "Contents/Helpers/Polymux Server.app")
	helper := filepath.Join(helperBundle, "Contents/MacOS/polymux")
	jobFile, jobLog := filepath.Join(agents, label+".plist"), filepath.Join(logs, "launchd.log")
	pack := absoluteOctetPath(t, "../../../scripts/lib/server-app.sh")
	entitlements := absoluteOctetPath(t, "../../Polymux/Polymux-local.entitlements")
	sign := func() {
		t.Helper()
		if signer.hash == "" {
			hostCommand(t, "/usr/bin/codesign", "--force", "--deep", "--sign", "-", "--entitlements", entitlements, app)
			return
		}
		script := absoluteOctetPath(t, "../../../scripts/lib/sign.sh")
		// Debug builds can split their executable across dylibs; hardened runtime needs the same team on each.
		var dylibs []string
		for _, name := range []string{"Polymux.debug.dylib", "__preview.dylib"} {
			file := filepath.Join(app, "Contents/MacOS", name)
			if _, err := os.Stat(file); err == nil {
				dylibs = append(dylibs, file)
			} else if !os.IsNotExist(err) {
				t.Fatal(err)
			}
		}
		ctx, cancel := context.WithTimeout(t.Context(), 2*time.Minute)
		defer cancel()
		const signBundle = `
. "$1"
app=$2 identity=$3 entitlements=$4
shift 4
unset POLYMUX_MAC_PROFILE
for item do sign_item "$item" "$identity"; done
sign_app "$app" "$identity" "$entitlements"
`
		args := []string{"-eu", "-c", signBundle, "sign-fixture", script, app, signer.hash, entitlements}
		cmd := exec.CommandContext(ctx, "/bin/sh", append(args, dylibs...)...)
		cmd.Env = append(os.Environ(), "PATH=/usr/bin:/bin:/usr/sbin:/sbin")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("sign disposable app: %v: %s", err, out)
		}
		hostCommand(t, "/usr/bin/codesign", "--verify", "--deep", "--strict", app)
		signer.verify(t, app)
		signer.verify(t, helperBundle)
		signer.verify(t, helper)
		for _, file := range dylibs {
			signer.verify(t, file)
		}
	}
	hostCommand(t, "/usr/bin/ditto", source, app)
	hostCommand(t, "/bin/sh", "-eu", "-c", `. "$1"; server_app "$2" "$3" "$4"`, "package", pack, goBin, app, bundle+".server")
	hostCommand(t, "/usr/bin/plutil", "-replace", "CFBundleIdentifier", "-string", bundle, plist)
	hostCommand(t, "/usr/bin/plutil", "-insert", "LSUIElement", "-bool", "YES", plist)
	sign()
	t.Cleanup(func() {
		if out, err := exec.Command("/usr/bin/defaults", "delete", bundle).CombinedOutput(); err != nil && !strings.Contains(string(out), "not found") {
			t.Errorf("remove disposable app preferences: %v: %s", err, out)
		}
	})
	if _, err := os.Lstat(jobFile); !os.IsNotExist(err) {
		t.Fatalf("app host was not fresh: %v", err)
	}
	t.Cleanup(func() { removeServeJob(t, target) })

	env := []string{
		"POLYMUX_RUST_HOST_FIXTURE=1", "POLYMUX_HOST_LABEL=" + label, "POLYMUX_HOST_DIR=" + agents,
		"POLYMUX_DATA_DIR=" + data, "POLYMUX_LOG_DIR=" + logs, "POLYMUX_CLIENT_DIR=" + clientDir,
		"POLYMUX_LISTEN=" + address, "POLYMUX_NO_MDNS=1", "POLYMUX_TUNNEL=0",
	}
	var appPID string
	stopApp := func() {
		if appPID == "" {
			return
		}
		ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
		defer cancel()
		if out, err := exec.CommandContext(ctx, "testcopy", "stop", appPID).CombinedOutput(); err != nil {
			t.Errorf("stop disposable app: %v: %s", err, out)
			return
		}
		appPID = ""
	}
	t.Cleanup(stopApp)
	launchApp := func(phase string, prefs ...string) {
		t.Helper()
		appLog := filepath.Join(logs, phase+".log")
		t.Cleanup(func() {
			if t.Failed() {
				if out, err := os.ReadFile(appLog); err == nil {
					t.Logf("disposable app %s log: %s", phase, out)
				}
			}
		})
		args := []string{"launch", "--profile", label, "--log", appLog}
		for _, entry := range env {
			args = append(args, "--env", entry)
		}
		args = append(args, "--", filepath.Join(app, "Contents/MacOS/Polymux"), "-onboarding.completed", "YES")
		appPID = hostCommand(t, "testcopy", append(args, prefs...)...)
	}
	checkProgram := func() {
		t.Helper()
		program := hostCommand(t, "/usr/bin/plutil", "-extract", "ProgramArguments.0", "raw", "-o", "-", jobFile)
		job := hostCommand(t, "/bin/launchctl", "print", target)
		if program != helper || !strings.Contains(job, "program = "+helper+"\n") {
			t.Fatalf("launchd did not run the bundled helper at %q: plist program %q\n%s", helper, program, job)
		}
		if signer.hash != "" {
			signer.verify(t, program)
		}
	}

	launchApp("install")
	goPID, found := awaitServeJob(t, target, jobLog, 0, 1)
	if found != endpoint {
		t.Fatalf("app job listened at %s, want %s", found, endpoint)
	}
	checkProgram()
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 2 * time.Second}
	defer client.CloseIdleConnections()
	checkServe(t, client, endpoint, owner, serveBinary{file: goBin, runtime: "PiG"})
	readStatus := func() (appUpdateStatus, error) {
		return readAppUpdate(t.Context(), client, endpoint, owner, target)
	}
	incumbent, err := readStatus()
	if err != nil || incumbent.pid != goPID || incumbent.Instance == "" || incumbent.State != "running" {
		t.Fatalf("could not identify the Go incumbent: %+v (%v)", incumbent, err)
	}
	send := func(id, text string) {
		t.Helper()
		body, err := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		if err != nil {
			t.Fatal(err)
		}
		serveRequest(t, client, "POST", endpoint+"/threads/"+agentID+"/messages", owner, string(body), 202).Body.Close()
	}
	file := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", file)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	pointer := func() string {
		t.Helper()
		var path string
		if err := db.QueryRowContext(t.Context(), "SELECT path FROM sessions WHERE agent_id=?", agentID).Scan(&path); err != nil {
			t.Fatal(err)
		}
		return path
	}
	send("app-update-go", oldText)
	first := awaitServeTurn(t, db, "app-update-go", "completed", "done")
	if first.text != oldReply || first.reply != "done" || provider.Count() != 1 || !strings.HasPrefix(pointer(), "durable:") {
		t.Fatalf("Go did not persist a PiG turn: %+v, provider calls=%d", first, provider.Count())
	}
	t.Logf("app-installed Go helper PID %d completed an authenticated PiG turn", goPID)
	stopApp()
	if t.Failed() {
		return
	}

	// Rename over the running Go executable so its mapped inode is left alone.
	staged := filepath.Join(home, "rust-helper")
	hostCommand(t, "/usr/bin/ditto", rust, staged)
	if err := os.Rename(staged, helper); err != nil {
		t.Fatal(err)
	}
	sign()
	if got, err := readStatus(); err != nil || got != incumbent {
		t.Fatalf("replacing the app's helper changed the incumbent before relaunch: %+v (%v), want %+v", got, err, incumbent)
	}
	env = append(env, "POLYMUX_OCTET_HOST="+worker, "POLYMUX_HOST_OCTET_AGENT="+agentID,
		"POLYMUX_HOST_IMPORT_PIG=1", "POLYMUX_MODEL_URL="+provider.URL, "POLYMUX_MODEL="+evalModel)
	launchApp("update", "-serverAddress", endpoint)

	var updated appUpdateStatus
	for deadline := time.Now().Add(45 * time.Second); ; time.Sleep(100 * time.Millisecond) {
		updated, err = readStatus()
		if err == nil && updated.pid != goPID && updated.Instance != "" && updated.Instance != incumbent.Instance &&
			updated.Build == rustBuild && updated.State == "running" && updated.Active == 0 && updated.Blocked == 0 {
			break
		}
		if time.Now().After(deadline) {
			out, _ := os.ReadFile(jobLog)
			t.Fatalf("app relaunch did not activate Rust build %q: got %+v (%v), Go incumbent %+v\n%s", rustBuild, updated, err, incumbent, out)
		}
	}
	checkProgram()
	awaitJobExit(t, goPID, time.Now().Add(3*time.Second))
	checkServe(t, client, endpoint, owner, serveBinary{file: rust, runtime: "Octet"})
	if serveOwner(t, data) != owner {
		t.Fatal("app update replaced the owner credential")
	}
	if got := awaitServeTurn(t, db, "app-update-go", "completed", "done"); got != first {
		t.Fatalf("app update changed the completed Go turn: before=%+v after=%+v", first, got)
	}
	checkServeEvents(t, client, serveProcess{url: endpoint}, owner, first)
	if _, err := os.Stat(filepath.Join(data, "maintenance")); !os.IsNotExist(err) {
		t.Fatalf("activation did not clear the seal: %v", err)
	}
	send("app-update-rust", newText)
	second := awaitServeTurn(t, db, "app-update-rust", "completed", "done")
	if err := provider.Done(); err != nil || second.text != newReply || second.reply != "done" ||
		second.attempt != 1 || provider.Count() != 2 || !strings.HasPrefix(pointer(), "octet:") {
		t.Fatalf("Rust did not continue the Go conversation: %+v, provider calls=%d (%v)", second, provider.Count(), err)
	}
	t.Logf("same-path app relaunch activated Rust helper PID %d, preserving owner and PiG context", updated.pid)
	stopApp()
	if t.Failed() {
		return
	}
	// Swift doesn't expose the background helper's exit status. Verify its no-op explicitly.
	runUpdate := func() ([]byte, error) {
		ctx, cancel := context.WithTimeout(t.Context(), 8*time.Second)
		defer cancel()
		probe := exec.CommandContext(ctx, helper, "host", "update")
		probe.Env = append(os.Environ(), env...)
		return probe.CombinedOutput()
	}
	if out, err := runUpdate(); err != nil {
		t.Fatalf("same-build host update did not return successfully: %v: %s", err, out)
	}
	if got, err := readStatus(); err != nil || got != updated {
		t.Fatalf("same-build host update changed the Rust helper: got %+v (%v), want %+v", got, err, updated)
	}
	launchApp("same-build", "-serverAddress", endpoint)
	for deadline := time.Now().Add(5 * time.Second); time.Now().Before(deadline); time.Sleep(100 * time.Millisecond) {
		got, err := readStatus()
		if err != nil || got != updated {
			t.Fatalf("same-build app relaunch changed the Rust helper: got %+v (%v), want %+v", got, err, updated)
		}
	}
	t.Logf("same-build updater returned without restarting Rust helper PID %d; app relaunch left it running", updated.pid)
	const seal = "app-update-already-sealed"
	for _, action := range []string{"begin", "seal"} {
		serveRequest(t, client, "POST", endpoint+"/maintenance", owner,
			`{"id":"`+seal+`","action":"`+action+`"}`, 200).Body.Close()
	}
	if out, err := runUpdate(); err == nil || !strings.Contains(string(out), "admission is not open") {
		t.Fatalf("same-build updater reported success over sealed admission: %v: %s", err, out)
	}
	got, err := readStatus()
	mark, markErr := os.ReadFile(filepath.Join(data, "maintenance"))
	if err != nil || got.pid != updated.pid || got.Instance != updated.Instance || got.State != "ready" ||
		markErr != nil || string(mark) != seal {
		t.Fatalf("same-build refusal changed the sealed job: %+v (%v), marker error %v", got, err, markErr)
	}
}

func seedAppUpdateAgent(t *testing.T, data string) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	// Save only the definition; creating an agent through the API schedules a greeting.
	agent := contract.Agent{ID: agentID, Name: "Host update probe", Model: evalModel}
	body, err := json.Marshal(agentruntime.Definition{Agent: agent, Tools: []string{}})
	if err != nil {
		t.Fatal(err)
	}
	if err := db.SaveDefinition(t.Context(), agent, body); err != nil {
		t.Fatal(err)
	}
}

type appUpdateStatus struct {
	activationStatus
	Build string `json:"buildSHA"`
	pid   int
}

func readAppUpdate(ctx context.Context, client *http.Client, endpoint, owner, target string) (appUpdateStatus, error) {
	var status appUpdateStatus
	out, err := exec.CommandContext(ctx, "/bin/launchctl", "print", target).CombinedOutput()
	if err != nil {
		return status, fmt.Errorf("inspect disposable launchd job: %w: %s", err, out)
	}
	if match := launchdPID.FindSubmatch(out); match != nil {
		status.pid, _ = strconv.Atoi(string(match[1]))
	} else {
		return status, fmt.Errorf("disposable launchd job has no PID")
	}
	req, err := http.NewRequestWithContext(ctx, "GET", endpoint+"/maintenance", nil)
	if err != nil {
		return status, err
	}
	req.Header.Set("Authorization", "Bearer "+owner)
	res, err := client.Do(req)
	if err != nil {
		return status, err
	}
	defer res.Body.Close()
	if res.StatusCode != http.StatusOK {
		return status, fmt.Errorf("maintenance HTTP %d", res.StatusCode)
	}
	err = json.NewDecoder(res.Body).Decode(&status)
	return status, err
}
