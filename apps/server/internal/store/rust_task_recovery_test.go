package store

import (
	"database/sql"
	"errors"
	"os"
	osexec "os/exec"
	"path/filepath"
	"slices"
	"testing"

	"github.com/mattn/go-sqlite3"
)

func TestRustTaskRecoveryParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_RESUME")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_RESUME to the Rust resume_fixture executable")
	}
	saved := filepath.Join(t.TempDir(), "saved.jsonl")
	if err := os.WriteFile(saved, []byte("{}\n"), 0600); err != nil {
		t.Fatal(err)
	}
	goFile, rustFile := seedCrashedReplies(t, saved), seedCrashedReplies(t, saved)
	goDB, rustDB := openRaw(t, goFile, "rw"), openRaw(t, rustFile, "rw")
	defer goDB.Close()
	defer rustDB.Close()
	for _, db := range []*sql.DB{goDB, rustDB} {
		if _, err := db.Exec(`
INSERT INTO jobs(id,thread_id,request,state,input,delivery,enqueued_seq) VALUES
 ('message','a','{}','running','{"trigger":"message"}','queue',1),
 ('routine','a','{}','queued','{"trigger":"routine"}','queue',2);
INSERT INTO events(thread_id,seq,data) VALUES
 ('a',5,'{"seq":5,"conversationID":"a","type":"message.delta","createdAt":"2026-01-02T03:04:05Z"}');
INSERT INTO tasks(id,agent_id,thread_id,status,next_at,data) VALUES
 ('active-a','a','a','running',11,'{"id":"active-a","status":"running","jobID":"message"}'),
 ('active-b','a','a','running',12,'{"id":"active-b","status":"running","jobID":"routine"}'),
 ('ready','a','a','ready',13,'{"id":"ready","status":"ready"}'),
 ('sleeping','a','a','sleeping',14,'{"id":"sleeping","status":"sleeping"}'),
 ('parked','a','a','parked',NULL,'{"id":"parked","status":"parked"}'),
 ('done','a','a','completed',NULL,'{"id":"done","status":"completed"}');
INSERT INTO effects(run_id,call_id,name,digest,status) VALUES
 ('message','a','fixture','digest','started'),
 ('message','b','fixture','digest','started'),
 ('message','c','fixture','digest','returned'),
 ('routine','d','fixture','digest','unknown');
CREATE TRIGGER abort_task_recovery BEFORE UPDATE ON tasks
 WHEN NEW.id='active-b' BEGIN SELECT RAISE(ABORT,'fixture task write'); END;`); err != nil {
			t.Fatal(err)
		}
	}
	initial := taskRecoveryState(t, goDB)
	if got := taskRecoveryState(t, rustDB); !slices.Equal(initial, got) {
		t.Fatalf("crash fixtures differ: Go %q\nRust %q", initial, got)
	}
	oracle := &Store{DB: goDB}
	for _, step := range []struct {
		name, setup, result, tasks, effects string
	}{
		{"task-write-failure", "", "trigger", `[["running",11],["running",12]]`, `["started","started","returned","unknown"]`},
		{"effect-write-failure", `DROP TRIGGER abort_task_recovery;
CREATE TRIGGER abort_effect_recovery BEFORE UPDATE ON effects
 WHEN NEW.call_id='b' BEGIN SELECT RAISE(ABORT,'fixture effect write'); END;`, "trigger", `[["needs_review",null],["needs_review",null]]`, `["started","started","returned","unknown"]`},
		{"retry", "DROP TRIGGER abort_effect_recovery", "recovered", `[["needs_review",null],["needs_review",null]]`, `["unknown","unknown","returned","unknown"]`},
		{"repeat", "", "recovered", `[["needs_review",null],["needs_review",null]]`, `["unknown","unknown","returned","unknown"]`},
	} {
		t.Run(step.name, func(t *testing.T) {
			if step.setup != "" {
				for _, db := range []*sql.DB{goDB, rustDB} {
					if _, err := db.Exec(step.setup); err != nil {
						t.Fatal(err)
					}
				}
			}
			err := oracle.RecoverTasks(t.Context())
			if step.result == "trigger" {
				var sqliteErr sqlite3.Error
				if !errors.As(err, &sqliteErr) || sqliteErr.ExtendedCode != sqlite3.ErrConstraintTrigger {
					t.Fatalf("Go recovery did not hit trigger: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			out, err := osexec.CommandContext(t.Context(), probe, rustFile, "recover-tasks").CombinedOutput()
			if err != nil || string(out) != step.result+"\n" {
				t.Fatalf("Rust task recovery: %v\n%s", err, out)
			}
			want, got := taskRecoveryState(t, goDB), taskRecoveryState(t, rustDB)
			if !slices.Equal(want, got) {
				t.Fatalf("Go state %q\nRust state %q", want, got)
			}
			if got[0] != step.tasks || got[1] != step.effects || !slices.Equal(got[2:], initial[2:]) {
				t.Fatalf("unexpected recovery changes: %q", got)
			}
			t.Logf("matched task status/deadlines and effect state; job, run, event and other rows unchanged (%s)", step.result)
		})
	}
}

func taskRecoveryState(t *testing.T, db *sql.DB) []string {
	t.Helper()
	var state []string
	for _, query := range []string{
		`SELECT json_group_array(json_array(status,next_at)) FROM (SELECT * FROM tasks WHERE id IN ('active-a','active-b') ORDER BY id)`,
		`SELECT json_group_array(status) FROM (SELECT * FROM effects ORDER BY call_id)`,
		`SELECT json_group_array(json_array(id,agent_id,thread_id,data)) FROM (SELECT * FROM tasks ORDER BY id)`,
		`SELECT json_group_array(json_array(id,status,next_at)) FROM (SELECT * FROM tasks WHERE id NOT IN ('active-a','active-b') ORDER BY id)`,
		`SELECT json_group_array(json_array(run_id,call_id,name,digest)) FROM (SELECT * FROM effects ORDER BY call_id)`,
		`SELECT json_group_array(json_array(id,thread_id,request,state,input,delivery,enqueued_seq)) FROM (SELECT * FROM jobs ORDER BY id)`,
		`SELECT json_group_array(json_array(id,job_id,thread_id,agent_id,status,data)) FROM (SELECT * FROM runs ORDER BY id)`,
		`SELECT json_group_array(json_array(thread_id,seq,data)) FROM (SELECT * FROM events ORDER BY thread_id,seq)`,
		`SELECT json_group_array(json_array(id,seq,status,indexing_state,data)) FROM (SELECT * FROM messages ORDER BY id)`,
		`SELECT last_seq FROM threads WHERE id='a'`,
	} {
		var data string
		if err := db.QueryRow(query).Scan(&data); err != nil {
			t.Fatalf("%s: %v", query, err)
		}
		state = append(state, data)
	}
	return state
}
