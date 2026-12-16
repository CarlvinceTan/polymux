//go:build darwin

package evals

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/host"
)

func TestRustServeLaunchd(t *testing.T) {
	if os.Getenv("POLYMUX_TEST_LAUNCHD") != "1" {
		t.Skip("set POLYMUX_TEST_LAUNCHD=1 to install disposable launchd jobs")
	}
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Fatal("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	domain := "gui/" + strconv.Itoa(os.Getuid())
	launchctl(t, "print", domain)
	for _, bin := range []serveBinary{
		{file: goBin, runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: rustBin, runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}},
	} {
		t.Run(bin.runtime, func(t *testing.T) {
			bin.file = absoluteOctetPath(t, bin.file)
			// Go's serve loop gives open connections a five second grace before it closes them, and
			// net/http counts a connection that never sent a request as open until it is that old (the
			// client's speculative extra dial), so the PiG job may take that long to leave. Rust closes at once.
			bound := 3 * time.Second
			if bin.runtime == "PiG" {
				bound = 8 * time.Second
			}
			home := t.TempDir()
			data, logs := filepath.Join(home, "data"), filepath.Join(home, "logs")
			seedServeAgent(t, data)
			seedServeStream(t, data)
			provider := StartEmulator(nil)
			t.Cleanup(provider.Close)
			target, log := startServeJob(t, domain, serveJobLabel(bin.runtime), bin, home, data, logs, provider.URL)

			client := &http.Client{Timeout: 20 * time.Second}
			defer client.CloseIdleConnections()
			pid, endpoint := awaitServeJob(t, target, log, 0, 1)
			owner := serveOwner(t, data)
			checkServe(t, client, endpoint, owner, bin)
			t.Logf("launchd PID %d ready: authenticated health and port-bound local proof matched", pid)

			stream := openJobStream(t, client, endpoint, owner)
			start := time.Now()
			launchctl(t, "kill", "SIGTERM", target)
			awaitJobStreamEnd(t, stream)
			awaitJobExit(t, pid, start.Add(bound))
			elapsed := time.Since(start)
			restarted, newEndpoint := awaitServeJob(t, target, log, pid, 2)
			if serveOwner(t, data) != owner {
				t.Fatal("launchd restart rotated the owner credential")
			}
			checkServe(t, client, newEndpoint, owner, bin)
			t.Logf("SIGTERM closed SSE and stopped PID %d in %.2fs; launchd recorded exit code 0 and restarted as PID %d", pid, elapsed.Seconds(), restarted)

			stream = openJobStream(t, client, newEndpoint, owner)
			start = time.Now()
			removeServeJob(t, target)
			awaitJobStreamEnd(t, stream)
			awaitJobExit(t, restarted, start.Add(bound))
			host := strings.TrimPrefix(newEndpoint, "http://")
			for deadline := time.Now().Add(8 * time.Second); ; time.Sleep(50 * time.Millisecond) {
				conn, err := net.DialTimeout("tcp", host, 200*time.Millisecond)
				if err != nil {
					break
				}
				conn.Close()
				if time.Now().After(deadline) {
					t.Fatal("listener survived bootout")
				}
			}
			t.Logf("bootout closed SSE, stopped the job and released its listener in %.2fs", time.Since(start).Seconds())
		})
	}
}

func serveJobLabel(name string) string {
	return fmt.Sprintf("com.flarehq.polymux.server.test.launchd.%d.%s.%d", os.Getpid(), name, time.Now().UnixNano())
}

func startServeJob(t *testing.T, domain, label string, bin serveBinary, home, data, logs, provider string) (string, string) {
	t.Helper()
	if err := os.Mkdir(logs, 0700); err != nil {
		t.Fatal(err)
	}
	target, log := domain+"/"+label, filepath.Join(logs, "launchd.log")
	env := map[string]string{
		"HOME": home, "POLYMUX_DATA_DIR": data, "POLYMUX_LOG_DIR": logs,
		"POLYMUX_HOST_DIR": home, "POLYMUX_HOST_LABEL": label, "POLYMUX_DEV": "1",
		"POLYMUX_LISTEN": "127.0.0.1:0", "POLYMUX_NO_MDNS": "1", "POLYMUX_TUNNEL": "0",
		"POLYMUX_MODEL_URL": provider, "POLYMUX_MODEL": evalModel, "POLYMUX_MODEL_KEY": evalKey,
	}
	for _, entry := range guardEnv() {
		key, value, _ := strings.Cut(entry, "=")
		env[key] = value
	}
	if bin.runtime == "PiG" {
		env["POLYMUX_AGENTS"] = filepath.Join(data, "agents.json")
	}
	for _, entry := range bin.env {
		key, value, _ := strings.Cut(entry, "=")
		env[key] = value
	}
	unit, err := host.Unit(label, bin.file, log, env)
	if err != nil {
		t.Fatal(err)
	}
	plist := filepath.Join(home, label+".plist")
	if err := os.WriteFile(plist, unit, 0600); err != nil {
		t.Fatal(err)
	}
	for i, arg := range bin.flags {
		cmd := exec.Command("/usr/bin/plutil", "-insert", fmt.Sprintf("ProgramArguments.%d", i+2), "-string", arg, plist)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("add disposable serve arguments: %v: %s", err, out)
		}
	}
	t.Cleanup(func() { removeServeJob(t, target) })
	launchctl(t, "bootstrap", domain, plist)
	return target, log
}

func openJobStream(t *testing.T, client *http.Client, endpoint, owner string) *bufio.Reader {
	t.Helper()
	stream := serveRequest(t, client, "GET", endpoint+"/threads/hello/stream", owner, "", 200)
	t.Cleanup(func() { stream.Body.Close() })
	reader := bufio.NewReader(stream.Body)
	for {
		line, err := reader.ReadString('\n')
		if err != nil {
			t.Fatalf("SSE did not replay seeded event: %v", err)
		}
		if line == "id: 1\n" {
			return reader
		}
	}
}

func awaitJobStreamEnd(t *testing.T, stream io.Reader) {
	t.Helper()
	if _, err := io.Copy(io.Discard, stream); err != nil {
		t.Fatalf("SSE did not close at shutdown: %v", err)
	}
}

var launchdPID = regexp.MustCompile(`(?m)^\s*pid = ([0-9]+)\s*$`)
var launchdRuns = regexp.MustCompile(`(?m)^\s*runs = ([0-9]+)\s*$`)
var launchdReady = regexp.MustCompile(`(?m)msg="Polymux is listening" address=(127\.0\.0\.1:[0-9]+)`)
var launchdCleanExit = regexp.MustCompile(`(?m)^\s*last exit code = 0\s*$`)

func awaitServeJob(t *testing.T, target, log string, previous, launches int) (int, string) {
	t.Helper()
	var state, logs []byte
	for deadline := time.Now().Add(30 * time.Second); time.Now().Before(deadline); time.Sleep(100 * time.Millisecond) {
		state, _ = exec.Command("/bin/launchctl", "print", target).CombinedOutput()
		logs, _ = os.ReadFile(log)
		pid := launchdPID.FindSubmatch(state)
		runs := launchdRuns.FindSubmatch(state)
		ready := launchdReady.FindAllSubmatch(logs, -1)
		if len(pid) == 0 || len(runs) == 0 || string(runs[1]) != strconv.Itoa(launches) || len(ready) != launches {
			continue
		}
		number, _ := strconv.Atoi(string(pid[1]))
		if number == previous || launches > 1 && !launchdCleanExit.Match(state) {
			continue
		}
		return number, "http://" + string(ready[len(ready)-1][1])
	}
	t.Fatalf("launchd job did not become ready (previous PID %d):\n%s\n%s", previous, launchdStatus.FindAllString(string(state), -1), logs)
	return 0, ""
}

var launchdStatus = regexp.MustCompile(`(?m)^\t(?:state|pid|runs|last exit (?:code|reason)|exit timeout) = [^\n]+`)

func awaitJobExit(t *testing.T, pid int, deadline time.Time) {
	t.Helper()
	for time.Now().Before(deadline) {
		if errors.Is(syscall.Kill(pid, 0), syscall.ESRCH) {
			return
		}
		time.Sleep(50 * time.Millisecond)
	}
	t.Fatalf("launchd PID %d did not exit within the shutdown bound", pid)
}

func launchctl(t *testing.T, args ...string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
	defer cancel()
	if out, err := exec.CommandContext(ctx, "/bin/launchctl", args...).CombinedOutput(); err != nil {
		t.Fatalf("launchctl %v: %v: %s", args, err, out)
	}
}

func removeServeJob(t *testing.T, target string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	out, err := exec.CommandContext(ctx, "/bin/launchctl", "bootout", target).CombinedOutput()
	for ctx.Err() == nil {
		state, inspect := exec.CommandContext(ctx, "/bin/launchctl", "print", target).CombinedOutput()
		if inspect != nil {
			if strings.Contains(string(state), "Could not find service") {
				return
			}
			break
		}
		time.Sleep(50 * time.Millisecond)
	}
	t.Errorf("could not confirm removal of launchd job %s: bootout %v (%s)", target, err, out)
}
