package store

import (
	"database/sql"
	"errors"
	"os"
	osexec "os/exec"
	"path/filepath"
	"slices"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/mattn/go-sqlite3"
)

func TestRustJobRecoveryParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_RESUME")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_RESUME to the Rust resume_fixture executable")
	}
	saved := filepath.Join(t.TempDir(), "saved.jsonl")
	if err := os.WriteFile(saved, []byte("{}\n"), 0600); err != nil {
		t.Fatal(err)
	}
	goDB := openRaw(t, seedCrashedReplies(t, saved), "rw")
	rustFile := seedCrashedReplies(t, saved)
	rustDB := openRaw(t, rustFile, "rw")
	defer goDB.Close()
	defer rustDB.Close()
	for _, db := range []*sql.DB{goDB, rustDB} {
		seedJobRecovery(t, db)
	}
	start := time.Now()
	var committed []string
	for _, phase := range []string{"write-rollback", "retry", "repeat"} {
		t.Run(phase, func(t *testing.T) {
			if phase == "retry" {
				for _, db := range []*sql.DB{goDB, rustDB} {
					if _, err := db.Exec(`DROP TRIGGER fail_job_recovery`); err != nil {
						t.Fatal(err)
					}
				}
			}
			err := (&Store{DB: goDB}).recoverJobs(t.Context())
			outcome := "recovered\n"
			if phase == "write-rollback" {
				outcome = "trigger\n"
				var sqliteErr sqlite3.Error
				if !errors.As(err, &sqliteErr) || sqliteErr.ExtendedCode != sqlite3.ErrConstraintTrigger {
					t.Fatalf("Go job recovery error: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			out, err := osexec.CommandContext(t.Context(), probe, rustFile, "recover-jobs").CombinedOutput()
			end := time.Now()
			if err != nil || string(out) != outcome {
				t.Fatalf("Rust job recovery: %v\n%s", err, out)
			}
			want, got := jobRecoveryState(t, goDB), jobRecoveryState(t, rustDB)
			for i := range want {
				if normalizeRecoveryClocks(t, want[i], start, end) != normalizeRecoveryClocks(t, got[i], start, end) {
					t.Fatalf("state %d:\nGo %s\nRust %s", i, want[i], got[i])
				}
			}
			var jobs, tasks, reply, runs string
			if err := rustDB.QueryRow(`SELECT
				(SELECT json_group_array(json_array(id,state)) FROM (SELECT * FROM jobs ORDER BY id)),
				(SELECT json_group_array(json_array(id,status,next_at)) FROM (SELECT * FROM tasks ORDER BY id)),
				(SELECT status FROM messages WHERE id='job-reply'),
				(SELECT json_group_array(json_array(id,status)) FROM
				 (SELECT * FROM runs WHERE id IN ('first-run','second-run','resume-run','wait-run') ORDER BY id))`).Scan(&jobs, &tasks, &reply, &runs); err != nil {
				t.Fatal(err)
			}
			if phase == "write-rollback" {
				if jobs != `[["first","done"],["peer-job","running"],["resume","running"],["second","running"]]` ||
					tasks != `[["first-task","needs_review",null],["second-task","ready",34],["sleeping-task","sleeping",35]]` ||
					reply != "streaming" || got[7] != `[["a","run.done"]]` || got[6] != `[["a",6],["b",2]]` ||
					runs != `[["first-run","cancelled"],["resume-run","running"],["second-run","running"],["wait-run","waiting_input"]]` {
					t.Fatalf("rollback jobs=%s tasks=%s reply=%s runs=%s events=%s", jobs, tasks, reply, runs, got[7])
				}
			} else {
				var receipt string
				if err := rustDB.QueryRow(`SELECT json_extract(data,'$.parts[0].text') FROM messages WHERE id='receipt:old-peer'`).Scan(&receipt); err != nil {
					t.Fatal(err)
				}
				if jobs != `[["first","done"],["peer-job","done"],["resume","queued"],["second","done"]]` ||
					tasks != `[["first-task","needs_review",null],["second-task","needs_review",null],["sleeping-task","sleeping",35]]` ||
					reply != "error" || receipt != "Recovered result" || got[8] != `[["old-handoff","cancelled",null],["old-peer","completed",0]]` ||
					runs != `[["first-run","cancelled"],["resume-run","running"],["second-run","interrupted"],["wait-run","waiting_input"]]` {
					t.Fatalf("recovery jobs=%s tasks=%s reply=%s runs=%s receipt=%s deliveries=%s", jobs, tasks, reply, runs, receipt, got[8])
				}
				if phase == "retry" {
					committed = got
				} else if !slices.Equal(committed, got) {
					t.Fatal("repeating recovery changed persisted rows")
				}
			}
			t.Logf("matched persisted jobs, runs, tasks, messages and events: %s", got[7])
		})
	}
}

func seedJobRecovery(t *testing.T, db *sql.DB) {
	t.Helper()
	s := &Store{DB: db}
	if err := s.Register(t.Context(), []contract.Agent{{ID: "b", Name: "Worker"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec(`DROP TRIGGER fail_reply_recovery;
INSERT INTO jobs(id,thread_id,request,state,input) VALUES
 ('first','a','{}','running',NULL),
 ('second','b','{}','running','{}'),
 ('resume','a','{}','running','{}'),
 ('peer-job','b','{}','running','{"trigger":"peer","deliveryID":"old-peer"}');
INSERT INTO tasks(id,agent_id,thread_id,status,next_at,data) VALUES
 ('first-task','a','a','running',33,'{"jobID":"first"}'),
 ('second-task','b','b','ready',34,'{"jobID":"second"}'),
 ('sleeping-task','b','b','sleeping',35,'{"jobID":"second"}');
UPDATE runs SET status='completed',data=json_set(data,'$.status','completed') WHERE id='message';
UPDATE threads SET last_seq=2 WHERE id='b';
CREATE TRIGGER fail_job_recovery BEFORE INSERT ON events
 WHEN json_extract(NEW.data,'$.type')='run.done' AND json_extract(NEW.data,'$.runID')='second-run'
 BEGIN SELECT RAISE(ABORT,'fixture job recovery write failure'); END;`); err != nil {
		t.Fatal(err)
	}
	for _, m := range []contract.Message{
		{ID: "job-reply", ThreadID: "b", RunID: new("second-run"), Role: "assistant", Seq: 1, Status: "streaming"},
		{ID: "peer-result", ThreadID: "b", RunID: new("peer-run"), Role: "assistant", Seq: 2, Status: "done",
			Parts: []contract.Part{{Kind: "text", Text: new("Recovered result")}}},
	} {
		m.CreatedAt = publicationTime
		if _, err := db.Exec(`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES(?,?,?,?,?,?)`,
			m.ID, m.ThreadID, m.Seq, m.Role, m.Status, inboxJSON(t, m)); err != nil {
			t.Fatal(err)
		}
	}
	for _, run := range []contract.Run{
		{ID: "first-run", JobID: "first", ConversationID: "a", AgentID: "a", Trigger: "message", Status: "queued"},
		{ID: "second-run", JobID: "second", ConversationID: "b", AgentID: "b", Trigger: "message", Status: "running",
			MessageID: new("job-reply"), Tools: []contract.ToolActivity{{ID: "live", RunID: "second-run", Name: "fixture", Status: "running"}}},
		{ID: "resume-run", JobID: "resume", ConversationID: "a", AgentID: "a", Trigger: "message", Status: "running", Attempt: 1},
		{ID: "wait-run", JobID: "second", ConversationID: "b", AgentID: "b", Trigger: "message", Status: "waiting_input"},
		{ID: "peer-run", JobID: "peer-job", ConversationID: "b", AgentID: "b", Trigger: "peer", Status: "completed", MessageID: new("peer-result")},
	} {
		if _, err := db.Exec(`INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES(?,?,?,?,?,?)`,
			run.ID, run.JobID, run.ConversationID, run.AgentID, run.Status, inboxJSON(t, run)); err != nil {
			t.Fatal(err)
		}
	}
	handoff := NewRun("handoff-job", "b", "b", "handoff")
	for _, d := range []contract.PeerDelivery{
		{ID: "old-peer", RunID: new("peer-run"), Intent: "request"},
		{ID: "old-handoff", RunID: &handoff.ID, Intent: "handoff"},
	} {
		d.SourceAgentID, d.TargetAgentID, d.ConversationID, d.ParentRunID = "a", "b", "a", "message"
		d.Status, d.CreatedAt = "queued", publicationTime
		w := Work{Trigger: d.Intent, Message: contract.Message{ID: "handoff-job", ThreadID: "b", ReplyToID: new("second")}}
		if _, err := db.Exec(`INSERT INTO deliveries(id,source_agent,target_agent,thread_id,data,input) VALUES(?,'a','b','a',?,?)`,
			d.ID, inboxJSON(t, d), inboxJSON(t, w)); err != nil {
			t.Fatal(err)
		}
	}
}

func jobRecoveryState(t *testing.T, db *sql.DB) []string {
	t.Helper()
	state := peerRecoveryState(t, db)
	var tasks string
	if err := db.QueryRow(`SELECT json_group_array(json_array(id,agent_id,thread_id,status,next_at,data)) FROM (SELECT * FROM tasks ORDER BY id)`).Scan(&tasks); err != nil {
		t.Fatal(err)
	}
	return append(state, tasks)
}
