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

func TestRustQueuedPeerRecoveryParity(t *testing.T) {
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
		seedPeerRecovery(t, db)
	}
	before := peerRecoveryState(t, goDB)
	start := time.Now()
	var recovered []string
	for _, phase := range []string{"receipt-rollback", "retry", "repeat"} {
		t.Run(phase, func(t *testing.T) {
			if phase == "retry" {
				for _, db := range []*sql.DB{goDB, rustDB} {
					if _, err := db.Exec(`DROP TRIGGER fail_peer_receipt`); err != nil {
						t.Fatal(err)
					}
				}
			}
			outcome := "recovered\n"
			err := (&Store{DB: goDB}).recoverActiveRuns(t.Context())
			if phase == "receipt-rollback" {
				outcome = "trigger\n"
				var sqliteErr sqlite3.Error
				if !errors.As(err, &sqliteErr) || sqliteErr.ExtendedCode != sqlite3.ErrConstraintTrigger {
					t.Fatalf("Go receipt failure: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			out, err := osexec.CommandContext(t.Context(), probe, rustFile, "recover-active-runs").CombinedOutput()
			end := time.Now()
			if err != nil || string(out) != outcome {
				t.Fatalf("Rust peer recovery: %v\n%s", err, out)
			}
			want, got := peerRecoveryState(t, goDB), peerRecoveryState(t, rustDB)
			for i := range want {
				if normalizeRecoveryClocks(t, want[i], start, end) != normalizeRecoveryClocks(t, got[i], start, end) {
					t.Fatalf("state %d:\nGo %s\nRust %s", i, want[i], got[i])
				}
			}
			switch phase {
			case "receipt-rollback":
				if !slices.Equal(before[:5], got[:5]) || got[6] != `[["a",7],["b",0]]` ||
					got[7] != `[["a","tool.done"]]` || before[11] != got[11] {
					t.Fatalf("failed receipt left partial state: %q", got)
				}
			case "retry":
				recovered = got
				if got[8] != `[["direct","cancelled",3],["handoff","cancelled",1],["settled","completed",2],["timeout","failed",1]]` ||
					got[9] != `[["job-direct","done"],["job-handoff","running"],["job-settled","done"],["job-timeout","done"]]` ||
					got[10] != `[["receipt:direct","original"],["receipt:settled",null],["timeout:timeout",null]]` ||
					got[11] != `[["enabled","receipt:direct"],["enabled","receipt:settled"],["enabled","timeout:timeout"]]` {
					t.Fatalf("unexpected delivery/job/receipt state: %q", got[8:])
				}
			case "repeat":
				if !slices.Equal(recovered, got) {
					t.Fatal("repeated recovery changed persisted state")
				}
			}
			t.Logf("matched delivery, run, job, message, notice and event rows: %s", got[7])
		})
	}
}

func seedPeerRecovery(t *testing.T, db *sql.DB) {
	t.Helper()
	seedActiveRecovery(t, db, "")
	if err := (&Store{DB: db}).Register(t.Context(), []contract.Agent{{ID: "b", Name: "Peer <&>"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec(`UPDATE runs SET status='queued' WHERE id!='routine';
UPDATE runs SET data=json_set(data,'$.sourceMessageID','original') WHERE id='routine';
INSERT INTO push_devices(id,token,environment,server,enabled,muted) VALUES('enabled','fixture','sandbox','server',1,'[]');
CREATE TRIGGER fail_peer_receipt BEFORE UPDATE ON deliveries
 WHEN NEW.id='direct' BEGIN SELECT RAISE(ABORT,'fixture peer receipt write'); END;`); err != nil {
		t.Fatal(err)
	}
	for _, run := range []contract.Run{
		{ID: "peer-direct", JobID: "job-direct", AgentID: "b", ConversationID: "b", Trigger: "peer", Status: "queued"},
		{ID: "peer-settled", JobID: "job-settled", AgentID: "b", ConversationID: "b", Trigger: "peer", Status: "completed"},
		{ID: "settled-parent", JobID: "old-parent", AgentID: "b", ConversationID: "a", Trigger: "message", Status: "completed", ParentRunID: new("routine")},
		{ID: "peer-timeout", JobID: "job-timeout", AgentID: "b", ConversationID: "b", Trigger: "peer", Status: "failed",
			Error: &contract.Error{Code: "timeout", Message: "Fixture timeout"}},
	} {
		if _, err := db.Exec(`INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES(?,?,?,?,?,?)`,
			run.ID, run.JobID, run.ConversationID, run.AgentID, run.Status, inboxJSON(t, run)); err != nil {
			t.Fatal(err)
		}
	}
	for _, delivery := range []contract.PeerDelivery{
		{ID: "direct", RunID: new("peer-direct"), ParentRunID: "routine", Intent: "request", Hops: new(int64(1))},
		{ID: "handoff", RunID: new("peer-handoff"), ParentRunID: "routine", Intent: "handoff"},
		{ID: "settled", RunID: new("peer-settled"), ParentRunID: "settled-parent", Intent: "request", Hops: new(int64(2))},
		{ID: "timeout", RunID: new("peer-timeout"), ParentRunID: "settled-parent", Intent: "request"},
	} {
		delivery.ConversationID, delivery.SourceAgentID, delivery.TargetAgentID = "a", "a", "b"
		delivery.Status, delivery.CreatedAt = "queued", publicationTime
		hops := 1
		if delivery.ID == "direct" {
			hops = 3
		}
		work := Work{Trigger: "peer", Message: contract.Message{ID: "job-" + delivery.ID, ThreadID: "b"}, Hops: hops}
		if _, err := db.Exec(`INSERT INTO jobs(id,thread_id,request,state,input) VALUES(?,'b','{}','running',?);
INSERT INTO deliveries(id,source_agent,target_agent,thread_id,data,input) VALUES(?,'a','b','a',?,?)`,
			work.Message.ID, inboxJSON(t, work), delivery.ID, inboxJSON(t, delivery), inboxJSON(t, work)); err != nil {
			t.Fatal(err)
		}
	}
}

func peerRecoveryState(t *testing.T, db *sql.DB) []string {
	t.Helper()
	queries := []string{
		`SELECT json_group_array(json_array(id,source_agent,target_agent,thread_id,json(data),input)) FROM (SELECT * FROM deliveries ORDER BY id)`,
		`SELECT json_group_array(json_array(id,job_id,thread_id,agent_id,status,json(data))) FROM (SELECT * FROM runs ORDER BY id)`,
		`SELECT json_group_array(json_array(id,thread_id,request,state,input,delivery,enqueued_seq)) FROM (SELECT * FROM jobs ORDER BY id)`,
		`SELECT json_group_array(json_array(id,seq,status,indexing_state,json(data))) FROM (SELECT * FROM messages ORDER BY id)`,
		`SELECT json_group_array(json_array(seq,thread_id,notice_key,json(data))) FROM (SELECT * FROM notices ORDER BY seq)`,
		`SELECT json_group_array(json_array(thread_id,seq,json(data))) FROM (SELECT * FROM events ORDER BY thread_id,seq)`,
		`SELECT json_group_array(json_array(id,last_seq)) FROM (SELECT * FROM threads ORDER BY id)`,
		`SELECT json_group_array(json_array(thread_id,json_extract(data,'$.type'))) FROM (SELECT * FROM events ORDER BY thread_id,seq)`,
		`SELECT json_group_array(json_array(id,json_extract(data,'$.status'),json_extract(data,'$.hops'))) FROM (SELECT * FROM deliveries ORDER BY id)`,
		`SELECT json_group_array(json_array(id,state)) FROM (SELECT * FROM jobs WHERE id LIKE 'job-%' ORDER BY id)`,
		`SELECT json_group_array(json_array(id,json_extract(data,'$.replyToID'))) FROM (SELECT * FROM messages WHERE id LIKE 'receipt:%' OR id LIKE 'timeout:%' ORDER BY id)`,
		`SELECT json_group_array(json_array(device_id,notice_key)) FROM (SELECT push_queue.device_id,notices.notice_key
			FROM push_queue JOIN notices ON notices.seq=push_queue.notice_seq ORDER BY notices.seq)`,
	}
	state := make([]string, len(queries))
	for i, query := range queries {
		if err := db.QueryRow(query).Scan(&state[i]); err != nil {
			t.Fatalf("query %d: %v", i, err)
		}
	}
	return state
}
