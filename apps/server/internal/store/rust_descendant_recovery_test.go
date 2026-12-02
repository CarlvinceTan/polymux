package store

import (
	"database/sql"
	"errors"
	"os"
	osexec "os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/mattn/go-sqlite3"
)

func TestRustDescendantRecoveryParity(t *testing.T) {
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
		seedDescendantRecovery(t, db)
	}
	before := descendantState(t, goDB)
	start := time.Now()
	for _, phase := range []string{"rollback", "retry", "repeat"} {
		t.Run(phase, func(t *testing.T) {
			if phase == "retry" {
				for _, db := range []*sql.DB{goDB, rustDB} {
					if _, err := db.Exec(`DROP TRIGGER fail_child_event`); err != nil {
						t.Fatal(err)
					}
				}
			}
			outcome := "recovered\n"
			err := (&Store{DB: goDB}).recoverActiveRuns(t.Context())
			if phase == "rollback" {
				outcome = "trigger\n"
				var dbErr sqlite3.Error
				if !errors.As(err, &dbErr) || dbErr.ExtendedCode != sqlite3.ErrConstraintTrigger {
					t.Fatalf("Go did not hit child event trigger: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			out, err := osexec.CommandContext(t.Context(), probe, rustFile, "recover-active-runs").CombinedOutput()
			end := time.Now()
			if err != nil || string(out) != outcome {
				t.Fatalf("Rust recovery: %v\n%s", err, out)
			}
			goState, rustState := descendantState(t, goDB), descendantState(t, rustDB)
			for i := range goState {
				if normalizeRecoveryClocks(t, goState[i], start, end) != normalizeRecoveryClocks(t, rustState[i], start, end) {
					t.Fatalf("state %d:\nGo %s\nRust %s", i, goState[i], rustState[i])
				}
			}
			if phase == "rollback" {
				if !slices.Equal(before[:3], rustState[:3]) || rustState[4] != `[["a",7],["b",1]]` ||
					rustState[5] != `[["a","tool.done","routine"]]` {
					t.Fatalf("failed child event left partial state: %q", rustState)
				}
			} else {
				const journal = `[["a","tool.done","routine"],["a","tool.done","routine"],["a","run.done","routine"],["a","activity","child"],["a","run.done","grandchild"],["b","tool.done","child"],["b","message.error","child"],["b","run.done","child"],["b","activity","child"],["b","tool.done","nested"],["b","run.done","nested"],["b","tool.done","nested"]]`
				if rustState[5] != journal ||
					rustState[6] != `[["child","cancelled","done"],["follow","queued","queued"],["grandchild","cancelled","done"],["nested","cancelled","done"],["other","queued","queued"],["terminal","completed","done"]]` ||
					!strings.Contains(rustState[2], `["child-reply",1,"error","pending",`) {
					t.Fatalf("unexpected descendant state: %q", rustState)
				}
			}
			t.Logf("matched Go runs, jobs, messages and events: %s", rustState[5])
		})
	}
}

func seedDescendantRecovery(t *testing.T, db *sql.DB) {
	t.Helper()
	seedActiveRecovery(t, db, "")
	if err := (&Store{DB: db}).Register(t.Context(), []contract.Agent{{ID: "b", Name: "\tChild\u00a0agent  <&>"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec(`UPDATE runs SET status='queued' WHERE id!='routine'; UPDATE threads SET last_seq=1 WHERE id='b';`); err != nil {
		t.Fatal(err)
	}
	reply := contract.Message{ID: "child-reply", ThreadID: "b", AgentID: new("b"), RunID: new("child"),
		Role: "assistant", Status: "streaming", Seq: 1, CreatedAt: publicationTime,
		Parts: []contract.Part{{Kind: "text", Text: new("Unfinished child reply")}}}
	if _, err := db.Exec(`INSERT INTO messages(id,thread_id,seq,role,status,indexing_state,data)
		VALUES('child-reply','b',1,'assistant','streaming','ready',?)`, inboxJSON(t, reply)); err != nil {
		t.Fatal(err)
	}
	for _, run := range []contract.Run{
		{ID: "child", ConversationID: "b", AgentID: "b", ParentRunID: new("routine"), Status: "waiting_input", Trigger: "child",
			MessageID: new("child-reply"), ToolID: new("live"), Tools: []contract.ToolActivity{{ID: "live", RunID: "child", Name: "fixture", Status: "running"}}},
		{ID: "follow", ConversationID: "a", AgentID: "a", ParentRunID: new("routine"), Status: "queued", Trigger: "follow_up"},
		{ID: "grandchild", ConversationID: "a", AgentID: "a", ParentRunID: new("follow"), Status: "queued", Trigger: "message"},
		{ID: "nested", ConversationID: "b", AgentID: "b", ParentRunID: new("child"), Status: "queued", Trigger: "message",
			Tools: []contract.ToolActivity{{ID: "nested-tool", RunID: "nested", Name: "fixture", Status: "running"}}},
		{ID: "terminal", ConversationID: "a", AgentID: "a", ParentRunID: new("routine"), Status: "completed", Trigger: "message"},
		{ID: "other", ConversationID: "a", AgentID: "a", Status: "queued", Trigger: "message"},
	} {
		run.JobID = run.ID
		jobStatus := "running"
		if run.Status == "queued" {
			jobStatus = "queued"
		}
		if _, err := db.Exec(`INSERT INTO jobs(id,thread_id,request,state,input) VALUES(?,?,'{}',?,'{}');
			INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES(?,?,?,?,?,?)`,
			run.ID, run.ConversationID, jobStatus,
			run.ID, run.JobID, run.ConversationID, run.AgentID, run.Status, inboxJSON(t, run)); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := db.Exec(`CREATE TRIGGER fail_child_event BEFORE INSERT ON events
 WHEN json_extract(NEW.data,'$.type')='run.done' AND json_extract(NEW.data,'$.runID')='child'
 BEGIN SELECT RAISE(ABORT,'fixture child event failure'); END;`); err != nil {
		t.Fatal(err)
	}
}

func descendantState(t *testing.T, db *sql.DB) []string {
	t.Helper()
	var state []string
	for _, query := range []string{
		`SELECT json_group_array(json_array(id,job_id,thread_id,agent_id,status,json(data))) FROM (SELECT * FROM runs ORDER BY id)`,
		`SELECT json_group_array(json_array(id,thread_id,request,state,input,delivery,enqueued_seq)) FROM (SELECT * FROM jobs ORDER BY id)`,
		`SELECT json_group_array(json_array(id,seq,status,indexing_state,data)) FROM (SELECT * FROM messages ORDER BY id)`,
		`SELECT json_group_array(json_array(thread_id,seq,json(data))) FROM (SELECT * FROM events ORDER BY thread_id,seq)`,
		`SELECT json_group_array(json_array(id,last_seq)) FROM (SELECT * FROM threads ORDER BY id)`,
		`SELECT json_group_array(json_array(thread_id,json_extract(data,'$.type'),COALESCE(json_extract(data,'$.runID'),json_extract(data,'$.payload.objectID'))))
			FROM (SELECT * FROM events ORDER BY thread_id,seq)`,
		`SELECT json_group_array(json_array(id,status,state)) FROM (SELECT runs.id,runs.status,jobs.state FROM runs
			JOIN jobs ON runs.job_id=jobs.id WHERE runs.id IN ('child','follow','grandchild','nested','other','terminal') ORDER BY runs.id)`,
	} {
		var value string
		if err := db.QueryRow(query).Scan(&value); err != nil {
			t.Fatal(err)
		}
		state = append(state, value)
	}
	return state
}
