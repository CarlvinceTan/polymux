//go:build darwin

package evals

import (
	"context"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

// TestRustHostProduction drives the production host commands (no
// POLYMUX_RUST_HOST_FIXTURE): install a disposable job, update in place, forget
// moved copies, delete, and take over a Go-installed job with a Rust rebind.
//
//	POLYMUX_TEST_LAUNCHD=1 go test -count=1 -v -tags sqlite_fts5 -run '^TestRustHostProduction$' .
func TestRustHostProduction(t *testing.T) {
	if os.Getenv("POLYMUX_TEST_LAUNCHD") != "1" {
		t.Skip("set POLYMUX_TEST_LAUNCHD=1 to run disposable production host jobs")
	}
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Fatal("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	goBin, rustBin, worker = absoluteOctetPath(t, goBin), absoluteOctetPath(t, rustBin), absoluteOctetPath(t, worker)
	domain := "gui/" + strconv.Itoa(os.Getuid())

	type fixture struct {
		home, data, agents, logs, label, target, helper, address string
		env                                                      []string
	}
	setup := func(t *testing.T, name string) *fixture {
		t.Helper()
		home := absoluteOctetPath(t, t.TempDir())
		data, agents, logs := filepath.Join(home, "data"), filepath.Join(home, "agents"), filepath.Join(home, "logs")
		for _, dir := range []string{data, agents, logs} {
			if err := os.MkdirAll(dir, 0o700); err != nil {
				t.Fatal(err)
			}
		}
		label := serveJobLabel("hostprod-" + name)
		target := domain + "/" + label
		helper := filepath.Join(home, "Polymux Host.app", "Contents", "Helpers", "Polymux Server.app", "Contents", "MacOS", "polymux")
		if err := os.MkdirAll(filepath.Dir(helper), 0o700); err != nil {
			t.Fatal(err)
		}
		socket, err := net.Listen("tcp4", "127.0.0.1:0")
		if err != nil {
			t.Fatal(err)
		}
		address := socket.Addr().String()
		socket.Close()
		env := []string{
			"PATH=" + os.Getenv("PATH"), "HOME=" + home,
			"POLYMUX_HOST_LABEL=" + label, "POLYMUX_HOST_DIR=" + agents,
			"POLYMUX_DATA_DIR=" + data, "POLYMUX_LOG_DIR=" + logs,
			"POLYMUX_LISTEN=" + address, "POLYMUX_NO_MDNS=1", "POLYMUX_TUNNEL=0",
		}
		env = append(env, guardEnv()...)
		t.Cleanup(func() { removeServeJob(t, target) })
		return &fixture{home: home, data: data, agents: agents, logs: logs, label: label, target: target, helper: helper, address: address, env: env}
	}
	copyExecutable := func(t *testing.T, source, destination string) {
		t.Helper()
		data, err := os.ReadFile(source)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(destination, data, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	run := func(t *testing.T, f *fixture, action string, limits ...string) ([]byte, error) {
		t.Helper()
		ctx, cancel := context.WithTimeout(t.Context(), 70*time.Second)
		defer cancel()
		args := append([]string{"host", action}, limits...)
		cmd := exec.CommandContext(ctx, f.helper, args...)
		cmd.Env = f.env
		return cmd.CombinedOutput()
	}
	mustRun := func(t *testing.T, f *fixture, action string) string {
		t.Helper()
		out, err := run(t, f, action)
		if err != nil {
			t.Fatalf("host %s: %v: %s", action, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	version := func(t *testing.T, f *fixture) string {
		t.Helper()
		cmd := exec.CommandContext(t.Context(), f.helper, "version")
		cmd.Env = f.env
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("version: %v: %s", err, out)
		}
		return strings.TrimSpace(string(out))
	}
	health := func(t *testing.T, f *fixture) map[string]any {
		t.Helper()
		client := &http.Client{Timeout: 5 * time.Second}
		response := serveRequest(t, client, "GET", "http://"+f.address+"/health", serveOwner(t, f.data), "", 200)
		defer response.Body.Close()
		body, err := io.ReadAll(response.Body)
		if err != nil {
			t.Fatal(err)
		}
		var value map[string]any
		if err := json.Unmarshal(body, &value); err != nil {
			t.Fatalf("health: %v: %s", err, body)
		}
		return value
	}
	launchdPIDOf := func(t *testing.T, f *fixture) int {
		t.Helper()
		output, err := exec.CommandContext(t.Context(), "/bin/launchctl", "print", f.target).CombinedOutput()
		if err != nil {
			t.Fatalf("launchctl print %s: %v: %s", f.target, err, output)
		}
		match := launchdPID.FindSubmatch(output)
		if len(match) == 0 {
			t.Fatalf("launchd PID missing:\n%s", output)
		}
		pid, _ := strconv.Atoi(string(match[1]))
		return pid
	}

	t.Run("install update forget delete", func(t *testing.T) {
		f := setup(t, "rust")
		copyExecutable(t, rustBin, f.helper)
		copyExecutable(t, worker, filepath.Join(filepath.Dir(f.helper), "polymux-runtime"))
		mustRun(t, f, "install")
		plist := filepath.Join(f.agents, f.label+".plist")
		info, err := os.Stat(plist)
		if err != nil || info.Mode().Perm() != 0o600 {
			t.Fatalf("plist mode: %v (%v)", info, err)
		}
		content, err := os.ReadFile(plist)
		if err != nil {
			t.Fatal(err)
		}
		for _, want := range []string{"<key>Label</key><string>" + f.label + "</string>", "<key>ProgramArguments</key><array><string>" + f.helper + "</string><string>serve</string></array>", "<key>RunAtLoad</key><true/>", "<key>KeepAlive</key><true/>", "<key>EnvironmentVariables</key>", "POLYMUX_DATA_DIR", "POLYMUX_LISTEN"} {
			if !strings.Contains(string(content), want) {
				t.Fatalf("plist lacks %q:\n%s", want, content)
			}
		}
		for _, unwanted := range []string{"<key>HOME</key>", "POLYMUX_TOKEN_FILE", "/bin/sh", "POLYMUX_SECURITY"} {
			if strings.Contains(string(content), unwanted) {
				t.Fatalf("plist includes %q:\n%s", unwanted, content)
			}
		}
		pid, endpoint := awaitServeJob(t, f.target, filepath.Join(f.logs, "launchd.log"), 0, 1)
		if endpoint != "http://"+f.address {
			t.Fatalf("job listened at %s, want http://%s", endpoint, f.address)
		}
		rustBuilt := version(t, f)
		infoBody := health(t, f)
		if infoBody["runtime"] != "Octet" || infoBody["buildSHA"] != rustBuilt {
			t.Fatalf("health = %+v, want Octet build %s", infoBody, rustBuilt)
		}

		mustRun(t, f, "update")
		if launchdPIDOf(t, f) != pid {
			t.Fatal("same-build update restarted the job")
		}
		if infoBody = health(t, f); infoBody["buildSHA"] != rustBuilt {
			t.Fatalf("same-build update changed build: %+v", infoBody)
		}

		moved := f.data + ".moved-keep"
		if err := os.MkdirAll(filepath.Join(moved, "nested"), 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(moved, "nested", "old"), []byte("old"), 0o600); err != nil {
			t.Fatal(err)
		}
		mustRun(t, f, "forget")
		if _, err := os.Lstat(moved); !os.IsNotExist(err) {
			t.Fatalf("forget kept moved copy: %v", err)
		}
		if _, err := os.Stat(filepath.Join(f.data, "polymux.db")); err != nil {
			t.Fatalf("forget removed live data: %v", err)
		}
		if launchdPIDOf(t, f) != pid {
			t.Fatal("forget changed the running job")
		}

		if err := os.MkdirAll(f.data+".moved-delete", 0o700); err != nil {
			t.Fatal(err)
		}
		mustRun(t, f, "delete")
		if _, err := os.Lstat(f.data); !os.IsNotExist(err) {
			t.Fatalf("delete kept data: %v", err)
		}
		if copies, _ := filepath.Glob(f.data + ".moved-*"); len(copies) != 0 {
			t.Fatalf("delete kept moved copies: %v", copies)
		}
		if _, err := os.Lstat(plist); !os.IsNotExist(err) {
			t.Fatalf("delete kept plist: %v", err)
		}
		if err := exec.CommandContext(t.Context(), "/bin/launchctl", "print", f.target).Run(); err == nil {
			t.Fatal("delete kept the launchd job loaded")
		}
		awaitJobExit(t, pid, time.Now().Add(3*time.Second))
		t.Log("Rust production host installed, kept same-build PID, forgot moved data, and deleted job/data")
	})

	t.Run("rust update takes over Go helper", func(t *testing.T) {
		f := setup(t, "upgrade")
		copyExecutable(t, goBin, f.helper)
		mustRun(t, f, "install")
		pid, _ := awaitServeJob(t, f.target, filepath.Join(f.logs, "launchd.log"), 0, 1)
		goBody := health(t, f)
		goVersion := version(t, f)
		if goBody["runtime"] != "PiG" || goBody["buildSHA"] != goVersion {
			t.Fatalf("Go incumbent health = %+v, want PiG build %s", goBody, goVersion)
		}
		staged := f.helper + ".next"
		copyExecutable(t, rustBin, staged)
		if err := os.Rename(staged, f.helper); err != nil {
			t.Fatal(err)
		}
		copyExecutable(t, worker, filepath.Join(filepath.Dir(f.helper), "polymux-runtime"))
		rustVersion := version(t, f)
		if rustVersion == goVersion {
			// Same build stamp: move the Rust helper to a new app path so the
			// plist still names the old helper and update must install the new path.
			updated := filepath.Join(f.home, "Polymux Updated.app", "Contents", "Helpers", "Polymux Server.app", "Contents", "MacOS", "polymux")
			if err := os.MkdirAll(filepath.Dir(updated), 0o700); err != nil {
				t.Fatal(err)
			}
			copyExecutable(t, rustBin, updated)
			copyExecutable(t, worker, filepath.Join(filepath.Dir(updated), "polymux-runtime"))
			ctx, cancel := context.WithTimeout(t.Context(), 70*time.Second)
			cmd := exec.CommandContext(ctx, updated, "host", "update")
			cmd.Env = f.env
			out, err := cmd.CombinedOutput()
			cancel()
			if err != nil {
				t.Fatalf("host update to a new helper path: %v: %s", err, out)
			}
			program := hostCommand(t, "/usr/bin/plutil", "-extract", "ProgramArguments.0", "raw", "-o", "-", filepath.Join(f.agents, f.label+".plist"))
			if program != updated {
				t.Fatalf("update kept program %q, want %q", program, updated)
			}
		} else {
			mustRun(t, f, "update")
		}
		if newPID := launchdPIDOf(t, f); newPID == pid {
			t.Fatal("update did not restart the helper")
		}
		body := health(t, f)
		if body["runtime"] != "Octet" || body["buildSHA"] != rustVersion {
			t.Fatalf("updated health = %+v, want Octet build %s", body, rustVersion)
		}
		if maintenance, _ := body["maintenance"].(map[string]any); maintenance["state"] != "running" {
			t.Fatalf("update did not resume admission: %+v", body)
		}
		if _, err := os.Stat(filepath.Join(f.data, "maintenance")); !os.IsNotExist(err) {
			t.Fatalf("update left the maintenance marker: %v", err)
		}
		mustRun(t, f, "remove")
		if _, err := os.Lstat(filepath.Join(f.agents, f.label+".plist")); !os.IsNotExist(err) {
			t.Fatalf("remove kept plist: %v", err)
		}
		t.Logf("Rust production host update replaced Go build %s with %s and resumed admission", goVersion, rustVersion)
	})
}
