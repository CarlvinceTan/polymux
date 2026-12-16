//go:build unix

package evals

import (
	"bufio"
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustPiGPublicationRestart(t *testing.T) {
	goBin := os.Getenv("POLYMUX_GO_SERVER")
	if goBin == "" {
		t.Skip("set POLYMUX_GO_SERVER for the disposable PiG incumbent")
	}
	rust, worker := reactionBinaries(t)
	rust, worker = absoluteOctetPath(t, rust), absoluteOctetPath(t, worker)
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)
	const oldText, oldReply = "Remember the orchard.", "The orchard is north."
	const nextText, nextReply = "Where is the orchard?", "North."
	provider := StartEmulator([]Step{
		Fixed(nil, TextReply(oldReply)),
		Fixed(func(req *ChatRequest) error {
			var history []string
			for _, msg := range req.Messages {
				for _, text := range []string{oldText, oldReply, nextText} {
					for range strings.Count(contentText(msg.Content), text) {
						history = append(history, msg.Role+":"+text)
					}
				}
			}
			if strings.Join(history, "\n") != "user:"+oldText+"\nassistant:"+oldReply+"\nuser:"+nextText {
				return fmt.Errorf("provider received incorrect post-crash context: %q", history)
			}
			return nil
		}, TextReply(nextReply)),
	})
	t.Cleanup(provider.Close)
	env := []string{"POLYMUX_MODEL_URL=" + provider.URL, "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}
	incumbent := startServe(t, serveBinary{
		file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
		env:   append(append([]string{}, env...), "POLYMUX_AGENTS="+filepath.Join(data, "agents.json")),
	}, home, data)
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	send := func(process serveProcess, id, text string) {
		t.Helper()
		body, _ := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", owner, string(body), 202).Body.Close()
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
		if err := db.QueryRow("SELECT path FROM sessions WHERE agent_id=?", agentID).Scan(&path); err != nil {
			t.Fatal(err)
		}
		return path
	}
	send(incumbent, "pig-before", oldText)
	first := awaitServeTurn(t, db, "pig-before", "completed", "done")
	incumbent.stop(t)
	original := pointer()
	dir := filepath.Join(data, "octet")
	if first.text != oldReply || !strings.HasPrefix(original, "durable:") {
		t.Fatalf("missing original PiG context: %s %+v", original, first)
	}
	if _, err := os.Lstat(dir); !os.IsNotExist(err) {
		t.Fatalf("expected first directory creation: %v", err)
	}
	if _, err := os.Lstat(filepath.Join(data, "maintenance")); !os.IsNotExist(err) {
		t.Fatalf("expected unsealed startup without the maintenance directory sync: %v", err)
	}

	// Stop after the real worker has created and checked its first transcript,
	// but before it reports success to the server or the pointer can commit.
	paused := filepath.Join(home, "paused-import")
	quote := func(s string) string { return "'" + strings.ReplaceAll(s, "'", "'\\''") + "'" }
	shim := "#!/bin/sh\nset -eu\n[ \"$1\" = --import-pig ]\n" + quote(worker) +
		" \"$@\"\n: > import-finished\nexec /bin/sleep 60\n"
	if err := os.WriteFile(paused, []byte(shim), 0700); err != nil {
		t.Fatal(err)
	}
	bin := serveBinary{file: rust, runtime: "Octet",
		flags: []string{"--octet-worker", paused, "--octet-agent", agentID, "--import-pig"}, env: env}
	cmd := bin.command(t.Context(), home, data)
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
	for end := time.Now().Add(6 * time.Second); ; time.Sleep(20 * time.Millisecond) {
		if _, err := os.Stat(filepath.Join(dir, "import-finished")); err == nil {
			break
		}
		if time.Now().After(end) {
			t.Fatal("real importer did not reach the prepublication boundary")
		}
	}
	staged, err := filepath.Glob(filepath.Join(dir, "pig-*.jsonl"))
	if err != nil || len(staged) != 1 || pointer() != original {
		t.Fatalf("unpublished import must leave its Go pointer intact: files=%v (%v)", staged, err)
	}
	crashServe(t, serveProcess{pid: cmd.Process, done: done})
	if pointer() != original || provider.Count() != 1 {
		t.Fatal("prepublication crash changed the pointer or reached the provider")
	}
	t.Log("SIGKILL before publication left the original PiG pointer authoritative")

	bin.flags[1] = worker
	process := startServe(t, bin, home, data)
	var saved, journal string
	for end := time.Now().Add(6 * time.Second); ; time.Sleep(20 * time.Millisecond) {
		saved = pointer()
		if path, ok := strings.CutPrefix(saved, "octet:"); ok {
			journal = path
			break
		}
		if saved != original || time.Now().After(end) {
			t.Fatalf("replacement did not publish a valid pointer: %q", saved)
		}
	}
	checkPublished := func() {
		t.Helper()
		info, err := os.Lstat(journal)
		if journal == staged[0] || err != nil || !info.Mode().IsRegular() || info.Size() == 0 ||
			pointer() != saved || provider.Count() != 1 {
			t.Fatalf("published pointer did not retain a new, complete transcript: %q (%v)", saved, err)
		}
	}
	checkPublished()
	crashServe(t, process)
	checkPublished()
	process = startServe(t, bin, home, data)
	checkPublished()
	t.Log("SIGKILL after publication retained the exact pointer and its regular transcript through restart")
	send(process, "pig-after", nextText)
	reply := awaitServeTurn(t, db, "pig-after", "completed", "done")
	if reply.text != nextReply || reply.attempt != 1 || pointer() != saved || provider.Count() != 2 || provider.Done() != nil {
		t.Fatalf("restarted server did not continue the migrated conversation: %+v", reply)
	}
	process.stop(t)
	t.Log("next provider request contained the pre-crash PiG user and assistant context once and in order")
}

func TestRustServeFirstTranscript(t *testing.T) {
	binary, worker := reactionBinaries(t)
	binary, worker = absoluteOctetPath(t, binary), absoluteOctetPath(t, worker)
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seedServeAgent(t, data)

	// Stop the child before it can receive a run frame or create any file.
	// The server saves the session pointer before launching the child.
	paused := filepath.Join(home, "paused-worker")
	const shim = "#!/bin/sh\n: > worker-started\nexec /bin/sleep 60\n"
	if err := os.WriteFile(paused, []byte(shim), 0700); err != nil {
		t.Fatal(err)
	}
	const answer = "First real reply after restart."
	provider := StartEmulator([]Step{Fixed(nil, TextReply(answer))})
	t.Cleanup(provider.Close)
	bin := serveBinary{
		file: binary, runtime: "Octet",
		flags: []string{"--octet-worker", paused, "--octet-agent", agentID},
		env:   []string{"POLYMUX_MODEL_URL=" + provider.URL, "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey},
	}
	process := startServe(t, bin, home, data)
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 5 * time.Second}
	defer client.CloseIdleConnections()
	file := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", file)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	send := func(p serveProcess, id, text string, want int) {
		t.Helper()
		wire, err := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		if err != nil {
			t.Fatal(err)
		}
		serveRequest(t, client, "POST", p.url+"/threads/"+agentID+"/messages", owner, string(wire), want).Body.Close()
	}
	send(process, "before-transcript", "This turn never reached the provider.", 202)
	marker := filepath.Join(data, "octet", "worker-started")
	for deadline := time.Now().Add(5 * time.Second); ; time.Sleep(20 * time.Millisecond) {
		if _, err := os.Stat(marker); err == nil {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("paused worker did not start")
		}
	}
	var initial string
	if err := db.QueryRow(`SELECT path FROM sessions WHERE agent_id=?`, agentID).Scan(&initial); err != nil {
		t.Fatal(err)
	}
	kind, first, known := strings.Cut(initial, ":")
	if !known || (kind != "octet" && kind != "octet-pending") || first == "" {
		t.Fatalf("expected saved session pointer, got %q", initial)
	}
	if _, err := os.Lstat(first); !os.IsNotExist(err) {
		t.Fatalf("did not reach the before-transcript boundary: %v", err)
	}
	crashServe(t, process)
	t.Logf("killed with a saved %s pointer and no transcript file", kind)

	bin.flags[1] = worker
	process = startServe(t, bin, home, data)
	if got := serveOwner(t, data); got != owner {
		t.Fatal("restart replaced the owner credential")
	}
	aborted := awaitServeTurn(t, db, "before-transcript", "interrupted", "done")
	if aborted.reply != "error" || aborted.attempt != 1 || provider.Count() != 0 {
		t.Fatalf("uncreated transcript replayed the first job: %+v; provider calls=%d", aborted, provider.Count())
	}
	if err := db.QueryRow(`SELECT path FROM sessions WHERE agent_id=?`, agentID).Scan(&initial); err != sql.ErrNoRows {
		t.Fatalf("startup did not clear the pending pointer: %v", err)
	}
	send(process, "before-transcript", "This turn never reached the provider.", 200)
	send(process, "after-transcript", "Start a new turn.", 202)
	fresh := awaitServeTurn(t, db, "after-transcript", "completed", "done")
	if fresh.text != answer || fresh.reply != "done" {
		t.Fatalf("fresh reply did not persist: %+v", fresh)
	}
	if err := provider.Done(); err != nil || provider.Count() != 1 {
		t.Fatalf("fresh turn: provider calls=%d (%v)", provider.Count(), err)
	}
	var established string
	if err := db.QueryRow(`SELECT path FROM sessions WHERE agent_id=?`, agentID).Scan(&established); err != nil {
		t.Fatal(err)
	}
	journal, ok := strings.CutPrefix(established, "octet:")
	if !ok || journal == first {
		t.Fatalf("new session reused the abandoned path: %q", established)
	}
	if info, err := os.Stat(journal); err != nil || info.Size() == 0 {
		t.Fatalf("expected a nonempty established transcript: %v (%v)", info, err)
	}
	process.stop(t)
	if err := os.Remove(journal); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	out, err := bin.command(ctx, home, data).CombinedOutput()
	if err == nil || ctx.Err() != nil || !strings.Contains(string(out), "established Octet transcript is missing") {
		t.Fatalf("startup accepted a lost established transcript: %v\n%s", err, out)
	}
	var kept string
	if err := db.QueryRow(`SELECT path FROM sessions WHERE agent_id=?`, agentID).Scan(&kept); err != nil || kept != established {
		t.Fatalf("startup changed the established pointer: %q (%v)", kept, err)
	}
	t.Log("restart settled the unsubmitted turn with zero provider calls; a fresh send completed; a later missing established transcript was refused without replacing its pointer")
}

func TestOctetSessionCommitEOF(t *testing.T) {
	_, worker := reactionBinaries(t)
	worker = absoluteOctetPath(t, worker)
	dir := absoluteOctetPath(t, t.TempDir())
	provider := StartEmulator(nil)
	defer provider.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 8*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, worker)
	cmd.Dir = dir
	cmd.Env = append([]string{"HOME=" + dir, "PATH=" + guardPath("/usr/bin:/bin"), "OCTET_CACHE_WARMING=off"}, guardEnv()...)
	cmd.Stderr = os.Stderr
	stdin, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() { _ = stdin.Close(); _ = cmd.Process.Kill(); _ = cmd.Wait() }()
	write := json.NewEncoder(stdin)
	read := bufio.NewScanner(stdout)
	if err := write.Encode(map[string]any{"protocol_version": 1, "request_id": "hi", "command": "hello"}); err != nil || !read.Scan() {
		t.Fatalf("worker handshake: %v", err)
	}
	var reply octetFrame
	if err := json.Unmarshal(read.Bytes(), &reply); err != nil || reply.Type != "hello" ||
		!strings.Contains(string(reply.Data), `"session_commit":true`) {
		t.Fatalf("invalid worker handshake: %s (%v)", read.Bytes(), err)
	}
	if err := write.Encode(map[string]any{
		"protocol_version": 1, "request_id": "run", "command": "run", "run_id": "run",
		"session_id": "paused", "dir": dir, "create": true, "resume": false, "wait_for_session_commit": true,
		"base_url": provider.URL, "model": evalModel, "api_key": evalKey, "context_window_tokens": 131072,
		"input_parts": []string{"Clock", "Do not submit this turn"}, "display_text": "Paused", "system_prompt": "",
	}); err != nil || !read.Scan() {
		t.Fatalf("worker did not accept a pending session: %v", err)
	}
	if err := json.Unmarshal(read.Bytes(), &reply); err != nil || reply.Type != "accepted" {
		t.Fatalf("expected accepted before commit: %s (%v)", read.Bytes(), err)
	}
	if _, err := os.Stat(filepath.Join(dir, "paused.jsonl")); err != nil {
		t.Fatalf("worker had not created a transcript at accepted: %v", err)
	}
	_ = stdin.Close()
	if !read.Scan() || !strings.Contains(read.Text(), "host closed before session commit") {
		t.Fatalf("worker did not abort on uncommitted EOF: %s", read.Text())
	}
	if err := cmd.Wait(); err != nil || provider.Count() != 0 || provider.Done() != nil {
		t.Fatalf("uncommitted worker called provider or did not exit: calls=%d (%v)", provider.Count(), err)
	}
	t.Log("real worker opened the transcript, then exited on EOF without a provider call")
}
