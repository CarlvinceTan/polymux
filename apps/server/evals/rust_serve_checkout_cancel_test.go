//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

// TestRustServeCheckoutCancel compares a Stop that arrives while a turn's
// checkout is still being prepared: the workspace's origin is a command that
// never answers, so `git fetch origin` hangs until the turn is cancelled.
// Go's context cancel kills git and ends the turn at once.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeCheckoutCancel$' .
func TestRustServeCheckoutCancel(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			respond := func(req *ChatRequest) Response {
				if len(declaredTools(t, req)) == 1 {
					return TextReply("Orchard here.")
				}
				return TextReply("Never reached.")
			}
			steps := make([]Step, 16)
			for i := range steps {
				steps[i] = Step{Response: respond}
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			repo := workspaceRepo(t, home)
			// A remote that hangs: git runs this in place of ssh.
			// The script execs sleep, so the process is told apart by its own duration.
			slow := filepath.Join(home, "slow-ssh")
			hang := fmt.Sprintf("20.%06d", time.Now().UnixNano()%1_000_000)
			if err := os.WriteFile(slow, []byte("#!/bin/sh\nexec sleep "+hang+"\n"), 0o755); err != nil {
				t.Fatal(err)
			}
			if out, err := exec.Command("git", "-C", repo, "remote", "set-url", "origin", "ssh://slow.invalid/repo.git").CombinedOutput(); err != nil {
				t.Fatalf("%v %s", err, out)
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey,
				"POLYMUX_KEYCHAIN_BACKEND=file", "POLYMUX_VAULT_TEST_KEYS="+filepath.Join(home, "vaultkeys"), "GIT_SSH_COMMAND="+slow)
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			call := func(label, method, path, body string, want int) []byte {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, want)
				defer resp.Body.Close()
				page, _ := io.ReadAll(resp.Body)
				return page
			}
			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			call("configure", "PATCH", "/agents/"+bot.ID+"/configuration",
				fmt.Sprintf(`{"workspace":%q,"tools":["read","write","edit","bash"]}`, repo), 200)
			call("send", "POST", "/threads/"+bot.ID+"/messages", `{"id":"hang","text":"Look around."}`, 202)
			// Wait for the fetch to be running before stopping.
			for end := time.Now().Add(10 * time.Second); ; time.Sleep(50 * time.Millisecond) {
				if out, _ := exec.Command("pgrep", "-f", "sleep "+hang).Output(); len(out) > 0 {
					break
				}
				if time.Now().After(end) {
					t.Fatal("the checkout never started fetching")
				}
			}
			stopped := time.Now()
			call("stop", "POST", "/threads/"+bot.ID+"/stop", "", 200)
			var status, code, reply, replyStatus string
			for end := time.Now().Add(15 * time.Second); ; time.Sleep(25 * time.Millisecond) {
				var jobState string
				err := db.QueryRow(`SELECT j.state,r.status,COALESCE(json_extract(r.data,'$.error.code'),''),
					COALESCE(m.status,''),COALESCE(json_extract(m.data,'$.parts[0].text'),'')
					FROM jobs j JOIN runs r ON r.job_id=j.id LEFT JOIN messages m ON m.id=json_extract(r.data,'$.messageID')
					WHERE j.id='hang'`).Scan(&jobState, &status, &code, &replyStatus, &reply)
				if err == nil && jobState == "done" {
					break
				}
				if time.Now().After(end) {
					t.Fatalf("the stopped turn never ended: %v", err)
				}
			}
			took := time.Since(stopped)
			seen = append(seen, fmt.Sprintf("run: %s %q reply: %s %q", status, code, replyStatus, masked(strings.ReplaceAll(reply, home, "HOME"))))
			seen = append(seen, fmt.Sprintf("ended within 5s of Stop: %t", took < 5*time.Second))
			process.stop(t)
			compared := normalizeWorkspaceSeen(seen, home, bot.ID, "\x00none")
			t.Logf("%s (%s): %s", bin.runtime, took, strings.Join(compared, " | "))
			if reference == nil {
				reference = compared
			} else if !reflect.DeepEqual(compared, reference) {
				t.Fatalf("Rust:\n%s\n\nGo:\n%s", strings.Join(compared, "\n"), strings.Join(reference, "\n"))
			}
		}) {
			return
		}
	}
}
