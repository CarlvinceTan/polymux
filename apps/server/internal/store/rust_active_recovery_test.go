package store

import (
	"database/sql"
	"errors"
	"os"
	osexec "os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/mattn/go-sqlite3"
)

func TestRustActiveRunRecoveryParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_RESUME")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_RESUME to the Rust resume_fixture executable")
	}
	saved := filepath.Join(t.TempDir(), "saved.jsonl")
	if err := os.WriteFile(saved, []byte("{}\n"), 0600); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct{ name, trigger, result string }{
		{"mixed-crash", "", "recovered"},
		{"requeue-failure", `CREATE TRIGGER fail_requeue BEFORE UPDATE ON jobs WHEN NEW.state='queued'
			BEGIN SELECT RAISE(ABORT,'fixture requeue failure'); END;`, "trigger"},
		{"terminal-event-failure", `CREATE TRIGGER fail_terminal BEFORE INSERT ON events
			WHEN json_extract(NEW.data,'$.type')='run.done' BEGIN SELECT RAISE(ABORT,'fixture terminal failure'); END;`, "trigger"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			goFile, rustFile := seedCrashedReplies(t, saved), seedCrashedReplies(t, saved)
			goDB, rustDB := openRaw(t, goFile, "rw"), openRaw(t, rustFile, "rw")
			defer goDB.Close()
			defer rustDB.Close()
			for _, db := range []*sql.DB{goDB, rustDB} {
				seedActiveRecovery(t, db, tc.trigger)
			}
			before := activeRecoveryState(t, goDB)
			start := time.Now()
			err := (&Store{DB: goDB}).recoverActiveRuns(t.Context())
			if tc.result == "trigger" {
				var sqlErr sqlite3.Error
				if !errors.As(err, &sqlErr) || sqlErr.ExtendedCode != sqlite3.ErrConstraintTrigger {
					t.Fatalf("Go did not hit crash fixture trigger: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			out, err := osexec.CommandContext(t.Context(), probe, rustFile, "recover-active-runs").CombinedOutput()
			end := time.Now()
			if err != nil || string(out) != tc.result+"\n" {
				t.Fatalf("Rust active run recovery: %v\n%s", err, out)
			}
			goState, rustState := activeRecoveryState(t, goDB), activeRecoveryState(t, rustDB)
			for i := range goState {
				if normalizeRecoveryClocks(t, goState[i], start, end) != normalizeRecoveryClocks(t, rustState[i], start, end) {
					t.Fatalf("state %d:\nGo %s\nRust %s", i, goState[i], rustState[i])
				}
			}
			if !slices.Equal(before[4:], rustState[4:]) {
				t.Fatal("active run recovery modified messages or notices")
			}
			var resumed, job string
			if err := rustDB.QueryRow(`SELECT runs.status,jobs.state FROM runs JOIN jobs ON jobs.id=runs.job_id WHERE runs.id='message'`).Scan(&resumed, &job); err != nil {
				t.Fatal(err)
			}
			if resumed != "resuming" || (job == "running") != (tc.name == "requeue-failure") {
				t.Fatalf("resume run=%s job=%s", resumed, job)
			}
			if tc.result == "recovered" {
				if got := rustState[0]; got != `[["legacy","interrupted"],["message","resuming"],["peer","waiting_peer"],["peer-missing","interrupted"],["pending","interrupted"],["queued","queued"],["retry","interrupted"],["routine","failed"],["routine-marker","failed"]]` {
					t.Fatalf("unexpected recovered statuses: %s", got)
				}
				var marker string
				if err := rustDB.QueryRow(`SELECT json_array(
					json_extract(data,'$.error.message'),json_type(data,'$.toolID'),json_type(data,'$.tools'),
					(SELECT count(*) FROM events WHERE json_extract(events.data,'$.runID')='routine-marker'
						AND json_extract(events.data,'$.type')='tool.done'))
					FROM runs WHERE id='routine-marker'`).Scan(&marker); err != nil || marker != `["Original provider error",null,null,0]` {
					t.Fatalf("marker-only routine recovery = %s: %v", marker, err)
				}
			}
			var events string
			if err := rustDB.QueryRow(`SELECT json_group_array(json_extract(data,'$.type')) FROM (SELECT data FROM events ORDER BY seq)`).Scan(&events); err != nil {
				t.Fatal(err)
			}
			switch tc.name {
			case "requeue-failure":
				if events != `["run.update"]` {
					t.Fatal("resume event did not commit before job requeue", events)
				}
			case "terminal-event-failure":
				if events != `["run.update","tool.done"]` {
					t.Fatal("tool event did not survive terminal event failure", events)
				}
			}
			t.Logf("matched run, job, message and event rows (%s): %s", tc.result, events)
		})
	}
	t.Run("unported-coordination", func(t *testing.T) {
		file := seedCrashedReplies(t, saved)
		db := openRaw(t, file, "rw")
		defer db.Close()
		seedActiveRecovery(t, db, "")
		if _, err := db.Exec(`UPDATE runs SET status='queued' WHERE id!='routine';
UPDATE runs SET data=json_set(data,'$.parentRunID','routine') WHERE id='queued';
INSERT INTO deliveries(id,source_agent,target_agent,thread_id,data,input)
 VALUES('peer','a','a','a','{"parentRunID":"queued","status":"queued"}','{}');`); err != nil {
			t.Fatal(err)
		}
		before := activeRecoveryState(t, db)
		for range 2 {
			out, err := osexec.CommandContext(t.Context(), probe, file, "recover-active-runs").CombinedOutput()
			if err != nil || string(out) != "coordination\n" {
				t.Fatalf("coordination refusal: %v\n%s", err, out)
			}
			if !slices.Equal(before, activeRecoveryState(t, db)) {
				t.Fatal("refusal changed persisted state")
			}
		}
	})
}

func seedActiveRecovery(t *testing.T, db *sql.DB, trigger string) {
	t.Helper()
	if _, err := db.Exec(`
DROP TRIGGER fail_reply_recovery;
INSERT INTO jobs(id,thread_id,request,state,input) VALUES ('message','a','{}','running','{}'),('routine','a','{}','running','{}');
INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES ('routine-failed:routine','a',6,'assistant','done','{}');
INSERT INTO proactivity(agent_id,data,recent_notices) VALUES ('a','{}','["routine:routine-marker"]');
UPDATE threads SET last_seq=6 WHERE id='a';`); err != nil {
		t.Fatal(err)
	}
	for _, item := range []contract.Run{
		{ID: "routine", Trigger: "routine", Status: "running", ToolID: new("routine-tool"),
			Tools: []contract.ToolActivity{{ID: "routine-tool", RunID: "routine", Name: "fixture", Status: "running"}}},
		{ID: "legacy", Trigger: "message", Status: "running", ToolID: new("legacy-tool")},
		{ID: "retry", Trigger: "message", Status: "resuming", Attempt: 2},
		{ID: "peer", Trigger: "message", Status: "waiting_peer", MessageID: new("done")},
		{ID: "peer-missing", Trigger: "message", Status: "waiting_peer", MessageID: new("absent")},
		{ID: "pending", Trigger: "message", Status: "waiting_input"},
		{ID: "queued", Trigger: "message", Status: "queued"},
		{ID: "routine-marker", Trigger: "routine", Status: "running", ToolID: new("legacy-routine-tool"),
			Error: &contract.Error{Code: "provider", Message: "Original provider error"}},
	} {
		item.JobID, item.ConversationID, item.AgentID = item.ID, "a", "a"
		if _, err := db.Exec(`INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES(?,?,?,?,?,?)
			ON CONFLICT(id) DO UPDATE SET data=excluded.data`, item.ID, item.JobID, item.ConversationID, item.AgentID, item.Status, inboxJSON(t, item)); err != nil {
			t.Fatal(err)
		}
	}
	if trigger != "" {
		if _, err := db.Exec(trigger); err != nil {
			t.Fatal(err)
		}
	}
}

func activeRecoveryState(t *testing.T, db *sql.DB) []string {
	t.Helper()
	var state []string
	for _, query := range []string{
		`SELECT json_group_array(json_array(id,status)) FROM (SELECT * FROM runs ORDER BY id)`,
		`SELECT json_group_array(json_array(id,job_id,thread_id,agent_id,status,json(data))) FROM (SELECT * FROM runs ORDER BY id)`,
		`SELECT json_group_array(json_array(id,thread_id,request,state,input,delivery,enqueued_seq)) FROM (SELECT * FROM jobs ORDER BY id)`,
		`SELECT json_array((SELECT last_seq FROM threads WHERE id='a'),json_group_array(json_array(thread_id,seq,json(data)))) FROM (SELECT * FROM events ORDER BY seq)`,
		`SELECT json_group_array(json_array(id,seq,status,indexing_state,data)) FROM (SELECT * FROM messages ORDER BY seq)`,
		`SELECT count(*) FROM notices`,
	} {
		var data string
		if err := db.QueryRow(query).Scan(&data); err != nil {
			t.Fatal(err)
		}
		state = append(state, data)
	}
	return state
}

var generatedRecoveryClock = regexp.MustCompile(`"(?:createdAt|updatedAt|finishedAt|at)":"([^"]+)"`)

func normalizeRecoveryClocks(t *testing.T, raw string, start, end time.Time) string {
	t.Helper()
	return generatedRecoveryClock.ReplaceAllStringFunc(raw, func(field string) string {
		match := generatedRecoveryClock.FindStringSubmatchIndex(field)
		stamp := field[match[2]:match[3]]
		if stamp == publicationTime {
			return field
		}
		parsed, err := time.Parse(time.RFC3339Nano, stamp)
		fixedRunStart := field[:match[2]] == `"createdAt":"` && parsed.UTC().Format("2006-01-02T15:04:05.000000000Z") == stamp
		if err != nil || parsed.Before(start) || parsed.After(end) || parsed.UTC().Format(time.RFC3339Nano) != stamp && !fixedRunStart {
			t.Fatalf("unexpected generated recovery timestamp %q", stamp)
		}
		return field[:match[2]] + "<clock>" + field[match[3]:]
	})
}
