//go:build unix

package evals

import (
	"bufio"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"
)

// TestRustServeProduction starts the Rust binary the way Go's production
// `serve` is started: no fixture arguments, a data folder that is not a
// disposable profile, and the device listener derived from the API port.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeProduction$' .
func TestRustServeProduction(t *testing.T) {
	rustBin := os.Getenv("POLYMUX_RUST_SERVER")
	if rustBin == "" {
		t.Skip("set POLYMUX_RUST_SERVER")
	}
	binary := absoluteOctetPath(t, rustBin)
	home := t.TempDir()
	// Not named "data": only a disposable profile may look like that.
	data := filepath.Join(home, "server-data")
	port := freePortPair(t)

	cmd := exec.Command(binary, "serve", "--listen", fmt.Sprintf("127.0.0.1:%d", port), "--no-tunnel")
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.Env = []string{
		"PATH=" + os.Getenv("PATH"),
		"HOME=" + home,
		"POLYMUX_DATA_DIR=" + data,
		"POLYMUX_LOG_DIR=" + filepath.Join(home, "logs"),
	}
	cmd.Env = append(cmd.Env, guardEnv()...)
	stderr, err := cmd.StderrPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	ready := make(chan []string, 1)
	go func() {
		var seen []string
		announced := false
		scan := bufio.NewScanner(stderr)
		for scan.Scan() {
			line := scan.Text()
			seen = append(seen, line)
			if !announced && strings.Contains(line, "public HTTP listener ready") {
				announced = true
				ready <- seen
			}
		}
		done <- cmd.Wait()
		close(done)
	}()
	t.Cleanup(func() {
		select {
		case <-done:
			return
		default:
		}
		_ = syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL)
		select {
		case <-done:
		case <-time.After(9 * time.Second):
			t.Log("production serve did not exit after SIGKILL")
		}
	})
	var startup []string
	select {
	case startup = <-ready:
	case err := <-done:
		t.Fatalf("production serve exited before readiness: %v\n%s", err, strings.Join(startup, "\n"))
	case <-time.After(25 * time.Second):
		t.Fatalf("production serve did not start: %s", strings.Join(startup, "\n"))
	}
	joined := strings.Join(startup, "\n")
	// A binary with its worker beside it starts the roster; a lone binary serves reads.
	mode := "bootstrap"
	if _, err := os.Stat(filepath.Join(filepath.Dir(binary), "polymux-runtime")); err == nil {
		mode = "octet"
	}
	for _, want := range []string{
		fmt.Sprintf("msg=\"Polymux is listening\" address=127.0.0.1:%d", port),
		"mode=" + mode,
		fmt.Sprintf("device TLS listener ready\" address=0.0.0.0:%d", port+2),
		"public HTTP listener ready\" address=127.0.0.1:",
	} {
		if !strings.Contains(joined, want) {
			t.Fatalf("startup lacks %q:\n%s", want, joined)
		}
	}

	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 5 * time.Second}
	base := fmt.Sprintf("http://127.0.0.1:%d", port)
	serveRequest(t, client, "GET", base+"/health", "", "", 401)
	serveRequest(t, client, "GET", base+"/health", owner, "", 200)

	if err := cmd.Process.Signal(syscall.SIGTERM); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("SIGTERM did not exit cleanly: %v", err)
		}
	case <-time.After(9 * time.Second):
		t.Fatal("production serve did not stop within the shutdown bound")
	}
}

// freePortPair reserves a port whose device port (port + 2) is also free.
func freePortPair(t *testing.T) int {
	t.Helper()
	for attempt := 0; attempt < 20; attempt++ {
		first, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			t.Fatal(err)
		}
		port := first.Addr().(*net.TCPAddr).Port
		second, err := net.Listen("tcp", fmt.Sprintf("0.0.0.0:%d", port+2))
		first.Close()
		if err != nil {
			continue
		}
		second.Close()
		return port
	}
	t.Fatal("no free adjacent port pair")
	return 0
}
