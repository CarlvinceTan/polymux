//go:build unix && integration

package evals

import (
	"database/sql"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"
)

// The Rust-only case needs no reference executable.
func TestRustServeMoverInterop(t *testing.T) {
	for _, test := range []struct {
		name, from, to string
		merge          bool
	}{
		{"RustToRust", "Octet", "Octet", false},
		{"GoToRust", "PiG", "Octet", false},
		{"GoToRustMerge", "PiG", "Octet", true},
		{"RustToGoBareAck", "Octet", "PiG", false},
	} {
		t.Run(test.name, func(t *testing.T) {
			from, to := moverBinary(t, test.from), moverBinary(t, test.to)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			source := newMover(t, client, from, "mvsrc", test.to == "PiG")
			target := newMover(t, client, to, "mvdst", false)
			if !test.merge {
				forgetMoverBots(t, target.data)
			}
			peer := linkMoverPeers(t, client, source.url, source.token, target.url, target.token)
			if peer != target.id || peer == source.id {
				t.Fatal("linked the wrong destination")
			}
			body := fmt.Sprintf(`{"target":%q,"merge":%t}`, peer, test.merge)
			moverCall(t, client, "POST", source.url+"/network/move", source.token, body, 202)
			if test.to == "PiG" {
				checkBareAck(t, client, source, target)
				return
			}
			waitMoverExit(t, source.serveProcess, "source")
			waitRetirement(t, source)
			if test.from == "Octet" {
				record, err := os.ReadFile(source.data + ".retired")
				if err != nil || len(record) == 0 {
					t.Fatalf("missing Rust retirement record: %v", err)
				}
			}
			waitMoverExit(t, target.serveProcess, "destination")
			want := source
			if test.merge {
				want = target
			}
			for restart := 1; restart <= 2; restart++ {
				t.Logf("destination restart %d", restart)
				server := startMover(t, to, filepath.Dir(target.data), target.data, want.bot)
				checkMoverOwner(t, client, server.url, target.data, want, target.bot)
				checkMoverContents(t, target.data, test.merge)
				checkNoStage(t, target.data)
				server.stop(t)
			}
		})
	}
}

func moverBinary(t *testing.T, runtime string) serveBinary {
	t.Helper()
	bin := serveBinary{runtime: runtime,
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
		env: []string{"INVOCATION_ID=move-eval", "XPC_SERVICE_NAME=", "POLYMUX_MODEL_URL=http://127.0.0.1:1",
			"POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}}
	path := func(key string) string {
		if os.Getenv(key) == "" {
			t.Skipf("set %s for %s", key, runtime)
		}
		return absoluteOctetPath(t, os.Getenv(key))
	}
	if runtime == "Octet" {
		bin.file = path("POLYMUX_RUST_SERVER")
		bin.flags = append(bin.flags, "--octet-worker", path("POLYMUX_OCTET_HOST"))
	} else {
		bin.file = path("POLYMUX_GO_SERVER")
	}
	return bin
}

type moveHost struct {
	serveProcess
	data, bot, token, id string
}

func newMover(t *testing.T, client *http.Client, bin serveBinary, bot string, capture bool) moveHost {
	t.Helper()
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedMoverServer(t, data, bot, "Mover")
	if bot == "mvsrc" {
		seedMoverChat(t, data, bot, 2)
	}
	var server serveProcess
	if capture {
		server = loggedMover(t, bin, home, data, bot)
	} else {
		server = startMover(t, bin, home, data, bot)
	}
	token := serveOwner(t, data)
	moverCall(t, client, "PATCH", server.url+"/network/devices/self", token, `{"name":"Mover","client":"`+bot+`"}`, 204)
	doc := moverDoc(t, client, server.url, token)
	self, _ := doc["server"].(map[string]any)
	id, _ := self["id"].(string)
	if id == "" {
		t.Fatal("missing server identity")
	}
	host := moveHost{server, data, bot, token, id}
	checkMoverOwner(t, client, server.url, data, host, bot)
	return host
}

// The public move issue is generic. Save stderr to distinguish a missing
// staging receipt from failures that never reached the Go receiver.
func loggedMover(t *testing.T, bin serveBinary, home, data, bot string) serveProcess {
	t.Helper()
	address := moverAddr(t)
	bin.flags = append(bin.flags, "--listen", address, "--octet-agent", bot)
	bin.env = append(bin.env, "POLYMUX_VAULT_TEST_KEYS="+filepath.Join(home, "vaultkeys"))
	cmd := bin.command(t.Context(), home, data)
	log := filepath.Join(home, "source.log")
	file, err := os.OpenFile(log, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	cmd.Stderr = file
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- cmd.Wait(); close(done) }()
	t.Cleanup(func() {
		select {
		case <-done:
		default:
			_ = syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL)
			<-done
		}
	})
	for deadline := time.Now().Add(25 * time.Second); time.Now().Before(deadline); {
		raw, err := os.ReadFile(log)
		if err != nil {
			t.Fatal(err)
		}
		if strings.Contains(string(raw), "Polymux is listening") {
			return serveProcess{"http://" + address, cmd.Process, done}
		}
		select {
		case err := <-done:
			t.Fatalf("source exited before startup: %v: %s", err, raw)
		case <-time.After(50 * time.Millisecond):
		}
	}
	t.Fatal("source did not start")
	return serveProcess{}
}

func checkMoverOwner(t *testing.T, client *http.Client, url, data string, want moveHost, owner string) {
	t.Helper()
	if serveOwner(t, data) != want.token {
		t.Fatal("local token changed")
	}
	doc := moverDoc(t, client, url, want.token)
	server, _ := doc["server"].(map[string]any)
	host, _ := doc["host"].(string)
	if server["id"] != want.id || host == "" || host != doc["current"] {
		t.Fatalf("wrong server or local host: server=%v host=%q current=%v", server["id"], host, doc["current"])
	}
	devices, _ := doc["devices"].([]any)
	for _, item := range devices {
		row, _ := item.(map[string]any)
		if row["id"] == host && row["client"] == owner && row["revoked"] == false {
			return
		}
	}
	t.Fatalf("host not owned by %q", owner)
}

// Go exits before its detached worker commits. The rename and release of
// the move lock must both happen before the temporary home can be removed.
func waitRetirement(t *testing.T, source moveHost) {
	t.Helper()
	for deadline := time.Now().Add(2 * time.Minute); time.Now().Before(deadline); {
		moved, err := filepath.Glob(source.data + ".moved-*")
		if err != nil || len(moved) > 1 {
			t.Fatalf("retired folders: %v (%v)", moved, err)
		}
		if len(moved) == 1 {
			if _, err := os.Lstat(source.data); !os.IsNotExist(err) || serveOwner(t, moved[0]) != source.token {
				t.Fatal("source was not retired intact")
			}
			file, err := os.Open(filepath.Join(moved[0], ".move.lock"))
			if err != nil {
				t.Fatal(err)
			}
			err = syscall.Flock(int(file.Fd()), syscall.LOCK_EX|syscall.LOCK_NB)
			file.Close()
			if err == nil {
				return
			}
			if err != syscall.EWOULDBLOCK {
				t.Fatal(err)
			}
		}
		time.Sleep(100 * time.Millisecond)
	}
	t.Fatal("source never retired or worker still owns it")
}

func checkBareAck(t *testing.T, client *http.Client, source, target moveHost) {
	t.Helper()
	for deadline := time.Now().Add(time.Minute); ; {
		if _, err := os.Stat(filepath.Join(source.data, "move-issue")); err == nil {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("source failed to report rejection")
		}
		time.Sleep(100 * time.Millisecond)
	}
	log, err := os.ReadFile(filepath.Join(filepath.Dir(source.data), "source.log"))
	if err != nil || !strings.Contains(string(log), "move failed: the destination did not acknowledge the staged transfer") {
		t.Fatalf("expected rejection of bare staging response: %v: %s", err, log)
	}
	for _, host := range []moveHost{source, target} {
		checkNoStage(t, host.data)
		checkMoverOwner(t, client, host.url, host.data, host, host.bot)
		moverCall(t, client, "PATCH", host.url+"/network/devices/self", host.token, `{"name":"Still writable"}`, 204)
		doc := moverDoc(t, client, host.url, host.token)
		if host.bot == source.bot && doc["moveIssue"] != "Couldn't move this server." {
			t.Fatalf("missing move issue: %v", doc["moveIssue"])
		}
		if doc["moving"] != nil || doc["empty"] != (host.bot == target.bot) {
			t.Fatalf("%s moving=%v empty=%v", host.bot, doc["moving"], doc["empty"])
		}
	}
	checkMoverContents(t, source.data, false)
	source.stop(t)
	target.stop(t)
}

func checkNoStage(t *testing.T, data string) {
	t.Helper()
	for _, path := range []string{data + ".incoming", data + ".retired", filepath.Join(data, ".ready"),
		filepath.Join(data, ".move-seal"), filepath.Join(data, ".move-unknown"), filepath.Join(data, ".move-keys.json"), filepath.Join(data, "maintenance")} {
		if _, err := os.Lstat(path); !os.IsNotExist(err) {
			t.Fatalf("expected no %s: %v", path, err)
		}
	}
}

func checkMoverContents(t *testing.T, data string, merge bool) {
	t.Helper()
	db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=5000")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	agents := "mvsrc"
	if merge {
		agents = "mvdst,mvsrc"
	}
	for _, check := range []struct{ query, want string }{
		{`SELECT group_concat(id,',') FROM (SELECT id FROM agents ORDER BY id)`, agents},
		{`SELECT group_concat(id||':'||seq||':'||json_extract(data,'$.parts[0].text'),'|') FROM
			(SELECT * FROM messages WHERE thread_id='mvsrc-chat' ORDER BY seq)`, "mvsrc-chat-m1:1:moved message 1|mvsrc-chat-m2:2:moved message 2"},
		{`SELECT path FROM attachments WHERE id='att1'`, filepath.Join(data, "attachments", "att1")},
	} {
		var got string
		if err := db.QueryRow(check.query).Scan(&got); err != nil || got != check.want {
			t.Fatalf("%s: got %q, want %q (%v)", check.query, got, check.want, err)
		}
	}
	raw, err := os.ReadFile(filepath.Join(data, "attachments", "att1"))
	if err != nil || string(raw) != "attached bytes\n" {
		t.Fatalf("wrong attachment: %q (%v)", raw, err)
	}
	if moverCredential(t, data, "mvsrc") != "from-the-source" {
		t.Fatal("wrong or unreadable source credential")
	}
}
