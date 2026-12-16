//go:build unix

package evals

import (
	"bufio"
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeMessagePages(t *testing.T) {
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER to locally built binaries")
	}
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seedServeStream(t, data)
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	for i, id := range []string{"first", "silent", "third", "fourth"} {
		msg := contract.Message{
			ID: id, ThreadID: "hello", Seq: int64(i + 1), Role: contract.MessageRoleAssistant,
			Status: contract.MessageStatusDone, Parts: []contract.Part{{Kind: "text", Text: &id}},
			CreatedAt: "2026-01-01T00:00:00Z",
		}
		if id == "silent" {
			msg.Status = contract.MessageStatusSilent
		}
		raw, err := json.Marshal(msg)
		if err != nil {
			t.Fatal(err)
		}
		if id == "first" {
			// Before the message payload always included role, parts and createdAt.
			raw = []byte(`{"id":"first","threadID":"hello","seq":1,"status":"done"}`)
		}
		_, err = db.DB.ExecContext(t.Context(),
			`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES(?,?,?,?,?,?)`,
			msg.ID, msg.ThreadID, msg.Seq, msg.Role, msg.Status, string(raw))
		if err != nil {
			t.Fatal(err)
		}
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	cases := []struct {
		name, method, path string
		status             int
	}{
		{"newest page", "GET", "/threads/hello/messages?limit=2", 200},
		{"exclusive cursor", "GET", "/threads/hello/messages?before=3", 200},
		{"empty page", "GET", "/threads/hello/messages?before=1", 200},
		{"default limit", "GET", "/threads/hello/messages?limit=-1", 200},
		{"ignored query pair", "GET", "/threads/hello/messages?before=1;ignored&limit=2", 200},
		{"malformed cursor", "GET", "/threads/hello/messages?before=-1", 400},
		{"missing chat", "GET", "/threads/missing/messages", 404},
		{"head", "HEAD", "/threads/hello/messages", 200},
	}
	client := &http.Client{Timeout: 5 * time.Second}
	defer client.CloseIdleConnections()
	read := func(t *testing.T, endpoint, owner string, i int) any {
		t.Helper()
		c := cases[i]
		reply := serveRequest(t, client, c.method, endpoint+c.path, owner, "", c.status)
		defer reply.Body.Close()
		if got := reply.Header.Get("Content-Type"); got != "application/json" {
			t.Fatalf("%s: content type = %q", c.name, got)
		}
		if c.method == "HEAD" {
			if body, err := io.ReadAll(reply.Body); err != nil || len(body) != 0 {
				t.Fatalf("HEAD returned %d bytes: %v", len(body), err)
			}
			return nil
		}
		var result any
		if err := json.NewDecoder(reply.Body).Decode(&result); err != nil {
			t.Fatal(err)
		}
		return result
	}
	goServer := startServe(t, serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}, home, data)
	owner := serveOwner(t, data)
	want := make([]any, len(cases))
	for i := range cases {
		want[i] = read(t, goServer.url, owner, i)
	}
	goServer.stop(t)
	rust := startServe(t, serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "bootstrap",
		flags: []string{"--bootstrap-only"}}, home, data)
	serveRequest(t, client, "GET", rust.url+cases[0].path, "", "", 401).Body.Close()
	for i, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			if got := read(t, rust.url, owner, i); !reflect.DeepEqual(got, want[i]) {
				t.Fatalf("Rust message page = %#v, Go = %#v", got, want[i])
			}
		})
	}
	rust.stop(t)
}

func TestRustServeLifecycle(t *testing.T) {
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER to locally built binaries")
	}
	goBin, rustBin = absoluteOctetPath(t, goBin), absoluteOctetPath(t, rustBin)
	goServer := serveBinary{file: goBin, runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	rustServer := serveBinary{file: rustBin, runtime: "bootstrap", flags: []string{"--bootstrap-only"}}
	for _, order := range [][2]serveBinary{{goServer, rustServer}, {rustServer, goServer}} {
		t.Run(order[0].runtime+"_then_"+order[1].runtime, func(t *testing.T) {
			home := t.TempDir()
			data := filepath.Join(home, "data")
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			first := startServe(t, order[0], home, data)
			owner := serveOwner(t, data)
			health := checkServe(t, client, first.url, owner, order[0])

			// A different binary and a free port must still respect the shared Go data lock.
			ctx, cancel := context.WithTimeout(t.Context(), 12*time.Second)
			out, err := order[1].command(ctx, home, data).CombinedOutput()
			cancel()
			if err == nil || !strings.Contains(string(out), "another Polymux process owns this data directory") {
				t.Fatalf("second server did not refuse the shared directory: %v\n%s", err, out)
			}

			// Compare the real shutdown path with a long-lived chat stream, not only an idle daemon.
			seedServeStream(t, data)
			shutdownServe(t, client, first, owner)

			second := startServe(t, order[1], home, data)
			if got := serveOwner(t, data); got != owner {
				t.Fatal("runtime handoff changed the valid owner credential")
			}
			if got := checkServe(t, client, second.url, owner, order[1]); !reflect.DeepEqual(health, got) {
				t.Fatalf("health differs apart from runtime: first=%v second=%v", health, got)
			}
			shutdownServe(t, client, second, owner)
			t.Logf("fresh %s → %s: shared lock, owner credential, health, proof and bounded SIGTERM with an open SSE stream", order[0].runtime, order[1].runtime)

			pairs, err := device.Open(t.Context(), data, "localhost")
			if err != nil {
				t.Fatal(err)
			}
			row, err := pairs.Authenticate(t.Context(), owner)
			if err == nil {
				err = pairs.Revoke(t.Context(), row.ID)
			}
			_ = pairs.Close()
			if err != nil {
				t.Fatal(err)
			}
			restart := startServe(t, order[1], home, data)
			replacement := serveOwner(t, data)
			if owner == replacement {
				t.Fatal("server reused a revoked owner credential")
			}
			serveRequest(t, client, "GET", restart.url+"/health", owner, "", 401)
			checkServe(t, client, restart.url, replacement, order[1])
			restart.stop(t)
		})
	}
	t.Run("refuses_pending_activation", func(t *testing.T) {
		home := t.TempDir()
		for i, marker := range []string{"maintenance", ".move-unknown", ".ready", ".relocated", ".incoming"} {
			data := filepath.Join(home, fmt.Sprintf("data-%d", i))
			if err := os.Mkdir(data, 0700); err != nil {
				t.Fatal(err)
			}
			file := filepath.Join(data, marker)
			if marker == ".incoming" {
				file = data + marker
			}
			if err := os.WriteFile(file, []byte("pending-serve-parity"), 0600); err != nil {
				t.Fatal(err)
			}
			ctx, cancel := context.WithTimeout(t.Context(), 8*time.Second)
			out, err := rustServer.command(ctx, home, data).CombinedOutput()
			cancel()
			if err == nil || !strings.Contains(string(out), "refuses pending maintenance or move state") {
				t.Fatalf("server accepted %s: %v\n%s", marker, err, out)
			}
			if _, err := os.Stat(filepath.Join(data, "polymux.db")); !os.IsNotExist(err) {
				t.Fatalf("%s did not block database startup: %v", marker, err)
			}
			if raw, err := os.ReadFile(file); err != nil || string(raw) != "pending-serve-parity" {
				t.Fatalf("%s was modified: %v", marker, err)
			}
		}
	})
	t.Run("refuses_database_symlink", func(t *testing.T) {
		home := t.TempDir()
		target := filepath.Join(home, "outside.db")
		// SQLite recognizes an empty file as an uninitialized database.
		if err := os.WriteFile(target, nil, 0600); err != nil {
			t.Fatal(err)
		}
		data := filepath.Join(home, "data")
		if err := os.Mkdir(data, 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(target, filepath.Join(data, "polymux.db")); err != nil {
			t.Fatal(err)
		}
		ctx, cancel := context.WithTimeout(t.Context(), 8*time.Second)
		defer cancel()
		out, err := rustServer.command(ctx, home, data).CombinedOutput()
		if err == nil || ctx.Err() != nil || strings.Contains(string(out), "Polymux is listening") {
			t.Fatalf("Rust did not reject the linked database at startup: %v\n%s", err, out)
		}
		info, err := os.Stat(target)
		if err != nil || info.Size() != 0 {
			t.Fatalf("linked database changed: %v (%v)", info, err)
		}
		for _, suffix := range []string{"-wal", "-shm"} {
			if _, err := os.Stat(target + suffix); !os.IsNotExist(err) {
				t.Fatalf("linked database acquired %s: %v", suffix, err)
			}
		}
		t.Log("Rust refused a linked database before creating schema or journal files")
	})
}

// reactionBinaries reports the experimental pair the reaction and serve
// families run against.
func reactionBinaries(t *testing.T) (string, string) {
	t.Helper()
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	return binary, worker
}

type serveBinary struct {
	file, runtime string
	flags         []string
	env           []string
}

func (b serveBinary) command(ctx context.Context, home, data string) *exec.Cmd {
	args := []string{"serve", "--listen", "127.0.0.1:0", "--no-mdns", "--no-tunnel"}
	cmd := exec.CommandContext(ctx, b.file, append(args, b.flags...)...)
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	for _, entry := range os.Environ() {
		if !strings.HasPrefix(entry, "POLYMUX_") && !strings.HasPrefix(entry, "HOME=") {
			cmd.Env = append(cmd.Env, entry)
		}
	}
	cmd.Env = append(cmd.Env, "HOME="+home, "POLYMUX_DATA_DIR="+data, "POLYMUX_LOG_DIR="+filepath.Join(home, "logs"))
	cmd.Env = append(cmd.Env, guardEnv()...)
	cmd.Env = append(cmd.Env, b.env...)
	return cmd
}

type serveProcess struct {
	url  string
	pid  *os.Process
	done <-chan error
}

func startServe(t *testing.T, bin serveBinary, home, data string) serveProcess {
	t.Helper()
	cmd := bin.command(t.Context(), home, data)
	logs, err := cmd.StderrPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	ready := make(chan string, 1)
	done := make(chan error, 1)
	go func() {
		var startup []string
		scan := bufio.NewScanner(logs)
		for scan.Scan() {
			line := scan.Text()
			if len(startup) < 30 {
				startup = append(startup, line)
			}
			if strings.Contains(line, "Polymux is listening") {
				for _, word := range strings.Fields(line) {
					if addr, ok := strings.CutPrefix(word, "address="); ok {
						ready <- "http://" + addr
					}
				}
			}
		}
		err := cmd.Wait()
		if err != nil {
			err = fmt.Errorf("%w\n%s", err, strings.Join(startup, "\n"))
		}
		done <- err
		close(done)
	}()
	t.Cleanup(func() {
		select {
		case <-done:
		default:
			_ = syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL)
			<-done
		}
	})
	select {
	case endpoint := <-ready:
		return serveProcess{endpoint, cmd.Process, done}
	case err := <-done:
		t.Fatalf("%s exited before startup: %v", bin.runtime, err)
	case <-time.After(25 * time.Second):
		t.Fatalf("%s did not start", bin.runtime)
	}
	return serveProcess{}
}

func (p serveProcess) stop(t *testing.T) time.Duration {
	t.Helper()
	start := time.Now()
	if err := p.pid.Signal(syscall.SIGTERM); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-p.done:
		if err != nil {
			t.Fatalf("SIGTERM did not exit cleanly: %v", err)
		}
	case <-time.After(9 * time.Second):
		t.Fatal("server did not exit within the shutdown bound")
	}
	return time.Since(start)
}

func serveOwner(t *testing.T, data string) string {
	t.Helper()
	file := filepath.Join(data, "devices", "local-token")
	info, err := os.Stat(file)
	if err != nil || info.Mode().Perm() != 0600 {
		t.Fatalf("expected owner-only local token, got %v (%v)", info, err)
	}
	token, err := os.ReadFile(file)
	if err != nil || len(token) != 43 {
		t.Fatalf("expected a 43-byte owner token: %v", err)
	}
	return string(token)
}

func serveRequest(t *testing.T, client *http.Client, method, endpoint, token, body string, status int) *http.Response {
	t.Helper()
	req, err := http.NewRequestWithContext(t.Context(), method, endpoint, strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = resp.Body.Close() })
	if resp.StatusCode != status {
		t.Fatalf("%s %s HTTP %d, want %d", method, endpoint, resp.StatusCode, status)
	}
	return resp
}

func checkServe(t *testing.T, client *http.Client, endpoint, token string, bin serveBinary) map[string]any {
	t.Helper()
	for _, bad := range []string{"", strings.Repeat("x", 43)} {
		serveRequest(t, client, "GET", endpoint+"/health", bad, "", 401).Body.Close()
	}
	// A turn that just finished may still be counted for a moment, so wait for the
	// server to report itself idle before comparing.
	var health map[string]any
	for end := time.Now().Add(5 * time.Second); ; time.Sleep(50 * time.Millisecond) {
		resp := serveRequest(t, client, "GET", endpoint+"/health", token, "", 200)
		health = nil
		err := json.NewDecoder(resp.Body).Decode(&health)
		resp.Body.Close()
		if err != nil {
			t.Fatal(err)
		}
		if maintenance, _ := health["maintenance"].(map[string]any); maintenance == nil || maintenance["active"] == float64(0) || time.Now().After(end) {
			break
		}
	}
	version, err := exec.Command(bin.file, "serve", "--version").Output()
	if err != nil || health["buildSHA"] != strings.TrimSpace(string(version)) || health["runtime"] != bin.runtime {
		t.Fatalf("invalid health build/runtime: %v, version %q (%v)", health, version, err)
	}
	delete(health, "runtime")
	delete(health, "buildSHA")
	want := map[string]any{"status": "ok", "semanticSearch": false, "maintenance": map[string]any{"active": float64(0), "blocked": float64(0), "state": "running"}}
	if !reflect.DeepEqual(health, want) {
		t.Fatalf("health=%v, want %v", health, want)
	}
	const nonce = "disposable-serve-parity-nonce"
	proof := serveRequest(t, client, "POST", endpoint+"/local/proof", "", `{"nonce":"`+nonce+`"}`, 200)
	defer proof.Body.Close()
	var body struct{ Proof string }
	addr, _ := url.Parse(endpoint)
	key := hmac.New(sha256.New, []byte(token))
	fmt.Fprintf(key, "polymux-local-proof:%s:%s", addr.Port(), nonce)
	if err := json.NewDecoder(proof.Body).Decode(&body); err != nil || proof.Header.Get("Cache-Control") != "no-store" || body.Proof != hex.EncodeToString(key.Sum(nil)) {
		t.Fatalf("invalid port-bound local proof: %v", err)
	}
	if bin.runtime == "bootstrap" {
		serveRequest(t, client, "POST", endpoint+"/maintenance", token, `{}`, 503).Body.Close()
		serveRequest(t, client, "POST", endpoint+"/threads/hello/messages", token, `{"id":"not-admitted","text":"Hello"}`, 503).Body.Close()
	}
	return health
}

func seedServeStream(t *testing.T, dir string) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(dir, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if err := db.Register(t.Context(), []contract.Agent{{ID: "hello", Name: "Serve probe"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Append(t.Context(), contract.Event{ConversationID: "hello", Type: contract.EventTypeMessageRead}, nil); err != nil {
		t.Fatal(err)
	}
}

func shutdownServe(t *testing.T, client *http.Client, server serveProcess, owner string) {
	t.Helper()
	stream := serveRequest(t, client, "GET", server.url+"/threads/hello/stream", owner, "", 200)
	defer stream.Body.Close()
	reader := bufio.NewReader(stream.Body)
	for {
		line, err := reader.ReadString('\n')
		if err != nil {
			t.Fatalf("SSE never replayed the seeded event: %v", err)
		}
		if line == "id: 1\n" {
			break
		}
	}
	elapsed := server.stop(t)
	// An open stream must be disconnected by the process, not by the client's timeout.
	if _, err := io.Copy(io.Discard, reader); err != nil && !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatalf("SSE did not close with EOF at shutdown: %v", err)
	}
	addr, _ := url.Parse(server.url)
	if conn, err := net.DialTimeout("tcp", addr.Host, time.Second); err == nil {
		conn.Close()
		t.Fatal("server listener survived shutdown")
	}
	t.Logf("SIGTERM closed active SSE and released listener in %.2fs", elapsed.Seconds())
}
