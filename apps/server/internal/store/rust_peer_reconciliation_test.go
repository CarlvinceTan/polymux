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

func TestRustPeerReconciliationParity(t *testing.T) {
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
		seedPeerReconciliation(t, db)
	}
	initial := peerRecoveryState(t, rustDB)
	start := time.Now()
	var committed []string
	for _, phase := range []string{"receipt-failure", "retry", "repeat"} {
		t.Run(phase, func(t *testing.T) {
			if phase == "retry" {
				for _, db := range []*sql.DB{goDB, rustDB} {
					if _, err := db.Exec(`DROP TRIGGER fail_reconcile_receipt`); err != nil {
						t.Fatal(err)
					}
				}
			}
			err := (&Store{DB: goDB}).reconcilePeers(t.Context())
			outcome := "recovered\n"
			if phase == "receipt-failure" {
				outcome = "trigger\n"
				var sqlErr sqlite3.Error
				if !errors.As(err, &sqlErr) || sqlErr.ExtendedCode != sqlite3.ErrConstraintTrigger {
					t.Fatalf("Go receipt write error: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			out, err := osexec.CommandContext(t.Context(), probe, rustFile, "reconcile-peers").CombinedOutput()
			end := time.Now()
			if err != nil || string(out) != outcome {
				t.Fatalf("Rust peer reconciliation: %v\n%s", err, out)
			}
			want, got := peerRecoveryState(t, goDB), peerRecoveryState(t, rustDB)
			for i := range want {
				if normalizeRecoveryClocks(t, want[i], start, end) != normalizeRecoveryClocks(t, got[i], start, end) {
					t.Fatalf("state %d:\nGo %s\nRust %s", i, want[i], got[i])
				}
			}
			if got[2] != initial[2] {
				t.Fatal("reconciliation changed existing jobs")
			}
			var synthesized, summary, result string
			var terminalEvents int
			if err := rustDB.QueryRow(`SELECT status,json_extract(data,'$.summary'),
				(SELECT count(*) FROM events WHERE json_extract(data,'$.runID')='missing-run'
				AND json_extract(data,'$.type')='run.done'),
				(SELECT json_extract(data,'$.parts[0].text') FROM messages WHERE id='receipt:terminal')
				FROM runs WHERE id='missing-run'`).Scan(&synthesized, &summary, &terminalEvents, &result); err != nil {
				t.Fatal(err)
			}
			if synthesized != "interrupted" || summary != "Handoff interrupted before dispatch" ||
				terminalEvents != 1 || result != "Persisted peer answer" {
				t.Fatalf("synthetic run=%s summary=%s events=%d terminal receipt=%s", synthesized, summary, terminalEvents, result)
			}
			if phase == "receipt-failure" {
				if got[8] != `[["active","queued",null],["missing","queued",null],["terminal","completed",2]]` ||
					got[10] != `[["receipt:terminal","source"]]` ||
					got[11] != `[["enabled","receipt:terminal"]]` {
					t.Fatalf("failed receipt left partial state: %q", got[8:])
				}
			} else {
				if got[8] != `[["active","queued",null],["missing","interrupted",0],["terminal","completed",2]]` ||
					got[10] != `[["receipt:missing","source"],["receipt:terminal","source"]]` ||
					got[11] != `[["enabled","receipt:terminal"],["enabled","receipt:missing"]]` {
					t.Fatalf("unexpected delivery state: %q", got[8:])
				}
				if phase == "retry" {
					committed = got
				} else if !slices.Equal(committed, got) {
					t.Fatal("reconciliation replay changed persisted rows")
				}
			}
			t.Logf("matched deliveries, runs, jobs, receipts and events: %s", got[8])
		})
	}
	t.Run("missing-run-id", func(t *testing.T) {
		goDB := openRaw(t, seedCrashedReplies(t, saved), "rw")
		rustFile := seedCrashedReplies(t, saved)
		rustDB := openRaw(t, rustFile, "rw")
		defer goDB.Close()
		defer rustDB.Close()
		id := NewRun("job-missing", "b", "b", "peer").ID
		for _, db := range []*sql.DB{goDB, rustDB} {
			seedPeerReconciliation(t, db)
			if _, err := db.Exec(`DROP TRIGGER fail_reconcile_receipt;
DELETE FROM deliveries WHERE id!='missing';
UPDATE deliveries SET data=json_remove(data,'$.runID') WHERE id='missing';`); err != nil {
				t.Fatal(err)
			}
		}
		start := time.Now()
		var failed []string
		for _, repair := range []bool{false, false, true} {
			outcome := "conflict\n"
			if repair {
				outcome = "recovered\n"
				for _, db := range []*sql.DB{goDB, rustDB} {
					if _, err := db.Exec(`UPDATE deliveries SET data=json_set(data,'$.runID',?) WHERE id='missing'`, id); err != nil {
						t.Fatal(err)
					}
				}
			}
			err := (&Store{DB: goDB}).reconcilePeers(t.Context())
			if (repair && err != nil) || (!repair && !errors.Is(err, ErrConflict)) {
				t.Fatalf("Go reconciliation with repaired=%v: %v", repair, err)
			}
			out, err := osexec.CommandContext(t.Context(), probe, rustFile, "reconcile-peers").CombinedOutput()
			end := time.Now()
			if err != nil || string(out) != outcome {
				t.Fatalf("Rust reconciliation with repaired=%v: %v\n%s", repair, err, out)
			}
			want, got := peerRecoveryState(t, goDB), peerRecoveryState(t, rustDB)
			for i := range want {
				if normalizeRecoveryClocks(t, want[i], start, end) != normalizeRecoveryClocks(t, got[i], start, end) {
					t.Fatalf("state %d:\nGo %s\nRust %s", i, want[i], got[i])
				}
			}
			var syntheticEvents int
			if err := rustDB.QueryRow(`SELECT count(*) FROM events WHERE json_extract(data,'$.runID')=?
				AND json_extract(data,'$.type')='run.done'`, id).Scan(&syntheticEvents); err != nil || syntheticEvents != 1 {
				t.Fatalf("expected one synthetic run event, got %d: %v", syntheticEvents, err)
			}
			if !repair {
				if got[8] != `[["missing","queued",null]]` || (failed != nil && !slices.Equal(failed, got)) {
					t.Fatal("receipt conflict advanced the queued delivery or repeated a committed write")
				}
				failed = got
			} else if got[8] != `[["missing","interrupted",0]]` || got[10] != `[["receipt:missing","source"]]` {
				t.Fatalf("repaired delivery did not receive its terminal outcome: %q", got[8:])
			}
		}
		t.Log("missing delivery run ID matched Go conflict; retry neither duplicated the synthetic event nor lost it after repair")
	})
}

func seedPeerReconciliation(t *testing.T, db *sql.DB) {
	t.Helper()
	s := &Store{DB: db}
	if err := s.Register(t.Context(), []contract.Agent{{ID: "b", Name: "Peer"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec(`DROP TRIGGER fail_reply_recovery;
UPDATE runs SET status='completed',data=json_set(data,'$.status','completed','$.sourceMessageID','source') WHERE id='message';
INSERT INTO push_devices(id,token,environment,server,enabled,muted) VALUES('enabled','fixture','sandbox','server',1,'[]');
CREATE TRIGGER fail_reconcile_receipt BEFORE UPDATE ON deliveries WHEN NEW.id='missing'
 BEGIN SELECT RAISE(ABORT,'fixture reconciliation receipt failure'); END;`); err != nil {
		t.Fatal(err)
	}
	result := contract.Message{ID: "terminal-result", ThreadID: "b", Status: "done", Role: "assistant",
		Seq: 1, CreatedAt: publicationTime, Parts: []contract.Part{{Kind: "text", Text: new("Persisted peer answer")}}}
	if _, err := db.Exec(`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('terminal-result','b',1,'assistant','done',?);
UPDATE threads SET last_seq=1 WHERE id='b';`, inboxJSON(t, result)); err != nil {
		t.Fatal(err)
	}
	active := NewRun("job-active", "b", "b", "peer")
	active.CreatedAt, active.UpdatedAt = publicationTime, publicationTime
	for _, run := range []contract.Run{
		active,
		{ID: "terminal-run", JobID: "job-terminal", ConversationID: "b", AgentID: "b", Trigger: "peer",
			Status: "completed", MessageID: new(result.ID)},
	} {
		if _, err := db.Exec(`INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES(?,?,?,?,?,?)`,
			run.ID, run.JobID, run.ConversationID, run.AgentID, run.Status, inboxJSON(t, run)); err != nil {
			t.Fatal(err)
		}
	}
	for _, d := range []contract.PeerDelivery{
		{ID: "active"},
		{ID: "terminal", RunID: new("terminal-run")},
		{ID: "missing", RunID: new("missing-run")},
	} {
		d.SourceAgentID, d.TargetAgentID, d.ConversationID, d.ParentRunID = "a", "b", "a", "message"
		d.Status, d.CreatedAt, d.Intent = "queued", publicationTime, "request"
		work := Work{Trigger: "peer", Message: contract.Message{ID: "job-" + d.ID, ThreadID: "b"}}
		if d.ID == "terminal" {
			work.Hops = 2
		}
		if _, err := db.Exec(`INSERT INTO jobs(id,thread_id,request,state,input) VALUES(?,'b','{}','queued',?);
INSERT INTO deliveries(id,source_agent,target_agent,thread_id,data,input) VALUES(?,'a','b','a',?,?)`,
			work.Message.ID, inboxJSON(t, work), d.ID, inboxJSON(t, d), inboxJSON(t, work)); err != nil {
			t.Fatal(err)
		}
	}
}
