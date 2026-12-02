package store

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	osexec "os/exec"
	"path/filepath"
	"slices"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustStartupCrashRestartParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_RESUME")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_RESUME to the Rust resume_fixture executable")
	}
	goFile := killStartupWriter(t)
	rustFile := killStartupWriter(t)
	ctx := t.Context()
	oracle, err := Open(ctx, goFile)
	if err != nil {
		t.Fatal(err)
	}
	defer oracle.Close()
	events := oracle.ThreadChanged("a")
	second := oracle.ThreadChanged("a")
	jobs := oracle.JobQueued("a")
	idle := oracle.ThreadChanged("idle")
	start := time.Now()
	if err := oracle.Recover(ctx); err != nil {
		t.Fatal(err)
	}
	ready := func(signal <-chan struct{}) bool {
		select {
		case <-signal:
			return true
		default:
			return false
		}
	}
	if !ready(events) || !ready(second) || !ready(jobs) || ready(idle) {
		t.Fatal("Go startup did not wake only the affected thread's observers")
	}
	replay, err := oracle.Events(ctx, "a", 5, 100)
	if err != nil {
		t.Fatal(err)
	}
	var wantEvents []string
	var kinds []string
	for _, event := range replay {
		wantEvents = append(wantEvents, inboxJSON(t, event))
		kinds = append(kinds, event.Type)
	}
	if want := []string{"message.error", "message.error", "message.error", "run.update", "run.done", "run.done", "message.start", "activity", "peer.delivery"}; !slices.Equal(kinds, want) {
		t.Fatalf("Go startup did not exercise all requested phases: %v", kinds)
	}
	job, err := oracle.Job(ctx, "a")
	if err != nil || job != "message" {
		t.Fatalf("Go woke but did not deliver resumed job: %q %v", job, err)
	}

	out, err := osexec.CommandContext(ctx, probe, rustFile, "startup").CombinedOutput()
	end := time.Now()
	if err != nil {
		t.Fatalf("Rust startup: %v\n%s", err, out)
	}
	var gotWakes [3]bool
	var gotIdle bool
	var gotEvents []string
	var gotJob string
	fields := []any{&gotWakes, &gotIdle, &gotEvents, &gotJob}
	if err := json.Unmarshal(out, &fields); err != nil || gotWakes != [3]bool{true, true, true} || gotIdle || gotJob != job {
		t.Fatalf("Rust startup did not deliver event/job wakes and claimed work: %v\n%s", err, out)
	}
	if len(gotEvents) != len(wantEvents) {
		t.Fatalf("event replay length Go=%d Rust=%d", len(wantEvents), len(gotEvents))
	}
	for i := range wantEvents {
		if normalizeRecoveryClocks(t, wantEvents[i], start, end) != normalizeRecoveryClocks(t, gotEvents[i], start, end) {
			t.Fatalf("replayed event %d:\nGo %s\nRust %s", i, wantEvents[i], gotEvents[i])
		}
	}
	rustDB := openRaw(t, rustFile, "ro")
	defer rustDB.Close()
	want, got := jobRecoveryState(t, oracle.DB), jobRecoveryState(t, rustDB)
	for i := range want {
		if normalizeRecoveryClocks(t, want[i], start, end) != normalizeRecoveryClocks(t, got[i], start, end) {
			t.Fatalf("persisted state %d:\nGo %s\nRust %s", i, want[i], got[i])
		}
	}
	for _, db := range []*Store{oracle, {DB: rustDB}} {
		var push, reply, task, run string
		if err := db.DB.QueryRow(`SELECT
			(SELECT state FROM push_queue WHERE notice_seq=1),
			(SELECT status FROM messages WHERE id='resumable'),
			(SELECT status FROM tasks WHERE id='crash-task'),
			(SELECT status FROM runs WHERE id='message')`).Scan(&push, &reply, &task, &run); err != nil {
			t.Fatal(err)
		}
		if push != "unknown" || reply != "streaming" || task != "needs_review" || run != "resuming" {
			t.Fatalf("startup effects push=%s reply=%s task=%s run=%s", push, reply, task, run)
		}
	}
	t.Logf("killed both writers with WAL present; matching persisted state, 9 replayed events, event/job wakeups, and claimed job %q", job)
}

func killStartupWriter(t *testing.T) string {
	t.Helper()
	file := filepath.Join(t.TempDir(), "crash.db")
	cmd := osexec.CommandContext(t.Context(), os.Args[0], "-test.run=^TestRustStartupWriter$")
	cmd.Env = append(os.Environ(), "POLYMUX_STARTUP_CRASH_DB="+file)
	out, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	in, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	defer in.Close()
	cmd.Stderr = os.Stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if cmd.ProcessState == nil {
			_ = cmd.Process.Kill()
			_ = cmd.Wait()
		}
	})
	if line, err := bufio.NewReader(out).ReadString('\n'); err != nil || line != "crash-ready\n" {
		t.Fatalf("crash writer did not arm: %v %q", err, line)
	}
	if info, err := os.Stat(file + "-wal"); err != nil || info.Size() == 0 {
		t.Fatalf("crash fixture did not leave committed WAL before kill: %v", err)
	}
	if err := cmd.Process.Kill(); err != nil {
		t.Fatal(err)
	}
	if err := cmd.Wait(); err == nil {
		t.Fatal("crash writer unexpectedly exited normally")
	}
	return file
}

func TestRustStartupWriter(t *testing.T) {
	file := os.Getenv("POLYMUX_STARTUP_CRASH_DB")
	if file == "" {
		t.Skip("startup crash fixture writer only")
	}
	saved := filepath.Join(filepath.Dir(file), "saved.jsonl")
	if err := os.WriteFile(saved, []byte("{}\n"), 0600); err != nil {
		t.Fatal(err)
	}
	seedCrashedRepliesAt(t, file, saved)
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.Register(t.Context(), []contract.Agent{{ID: "b", Name: "Peer"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := s.DB.Exec(`PRAGMA wal_autocheckpoint=0;
DROP TRIGGER fail_reply_recovery;
INSERT INTO jobs(id,thread_id,request,state,input,enqueued_seq) VALUES
 ('message','a','{}','running','{}',1),('routine','a','{}','running','{}',2),('leftover','a','{}','running','{}',3);
INSERT INTO tasks(id,agent_id,thread_id,status,next_at,data) VALUES('crash-task','a','a','running',99,'{"jobID":"routine"}');
INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('routine-failed:routine','a',5,'assistant','done','{}');
INSERT INTO notices(seq,thread_id,notice_key,data) VALUES(1,'a','sending','{}');
INSERT INTO push_devices(id,token,environment,server,enabled,muted) VALUES('enabled','fixture','sandbox','server',1,'[]');
INSERT INTO push_queue(notice_seq,device_id,state) VALUES(1,'enabled','sending');`); err != nil {
		t.Fatal(err)
	}
	for _, run := range []contract.Run{
		{ID: "leftover-run", JobID: "leftover", ConversationID: "a", AgentID: "a", Trigger: "message", Status: "queued"},
		{ID: "settled", JobID: "settled", ConversationID: "a", AgentID: "a", Trigger: "message", Status: "completed"},
	} {
		if _, err := s.DB.Exec(`INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES(?,?,?,?,?,?)`,
			run.ID, run.JobID, run.ConversationID, run.AgentID, run.Status, inboxJSON(t, run)); err != nil {
			t.Fatal(err)
		}
	}
	d := contract.PeerDelivery{ID: "orphan", ParentRunID: "settled", RunID: new("orphan-run"),
		SourceAgentID: "a", TargetAgentID: "b", ConversationID: "a", Status: "queued", Intent: "request", CreatedAt: publicationTime}
	work := Work{Trigger: "peer", Message: contract.Message{ID: "orphan-job", ThreadID: "b"}}
	if _, err := s.DB.Exec(`INSERT INTO deliveries(id,source_agent,target_agent,thread_id,data,input) VALUES('orphan','a','b','a',?,?)`,
		inboxJSON(t, d), inboxJSON(t, work)); err != nil {
		t.Fatal(err)
	}
	fmt.Println("crash-ready")
	var buf [1]byte
	_, _ = os.Stdin.Read(buf[:])
	t.Fatal("writer was not killed")
}
