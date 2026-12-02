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

func TestRustSteerRecoveryParity(t *testing.T) {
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
		seedActiveRecovery(t, db, "")
		if _, err := db.Exec(`
UPDATE runs SET status='queued' WHERE id!='routine';
CREATE TRIGGER fail_steer_start BEFORE INSERT ON events
 WHEN json_extract(NEW.data,'$.type')='run.start' AND json_extract(NEW.data,'$.run.jobID')='steer-two'
 BEGIN SELECT RAISE(ABORT,'fixture steer release failure'); END;`); err != nil {
			t.Fatal(err)
		}
		for _, job := range []struct {
			id, parent string
			order      any
			targets    []string
		}{
			{"steer-two", "routine", 3, []string{"beta"}},
			{"steer-one", "routine", nil, []string{"beta", "a"}},
			{"steer-none", "routine", nil, nil},
			{"steer-other", "message", 4, []string{"a"}},
		} {
			work := Work{
				Trigger: "message", ParentRunID: &job.parent, Routing: "explicit", Targets: job.targets,
				Message: contract.Message{ID: job.id, ThreadID: "a", Role: "user", Status: "done",
					Parts: []contract.Part{{Kind: "text", Text: new("Steer <&>")}}},
			}
			if _, err := db.Exec(`INSERT INTO jobs(id,thread_id,request,state,input,delivery,enqueued_seq)
				VALUES(?,'a','{}','steer',?,'steer',?)`, job.id, inboxJSON(t, work), job.order); err != nil {
				t.Fatal(err)
			}
		}
	}
	before := activeRecoveryState(t, goDB)
	start := time.Now()
	for _, phase := range []struct {
		name, outcome, events string
	}{
		{"rollback", "trigger", `[["tool.done","routine","a"]]`},
		{"retry", "recovered", `[["tool.done","routine","a"],["tool.done","routine","a"],["run.done","routine","a"],["run.start","steer-one","beta"],["run.start","steer-one","a"],["run.start","steer-two","beta"]]`},
		{"repeat", "recovered", `[["tool.done","routine","a"],["tool.done","routine","a"],["run.done","routine","a"],["run.start","steer-one","beta"],["run.start","steer-one","a"],["run.start","steer-two","beta"]]`},
	} {
		t.Run(phase.name, func(t *testing.T) {
			if phase.name == "retry" {
				for _, db := range []*sql.DB{goDB, rustDB} {
					if _, err := db.Exec(`DROP TRIGGER fail_steer_start`); err != nil {
						t.Fatal(err)
					}
				}
			}
			err := (&Store{DB: goDB}).recoverActiveRuns(t.Context())
			if phase.outcome == "trigger" {
				var sqlErr sqlite3.Error
				if !errors.As(err, &sqlErr) || sqlErr.ExtendedCode != sqlite3.ErrConstraintTrigger {
					t.Fatalf("wanted Go steer release failure: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			out, err := osexec.CommandContext(t.Context(), probe, rustFile, "recover-active-runs").CombinedOutput()
			end := time.Now()
			if err != nil || string(out) != phase.outcome+"\n" {
				t.Fatalf("Rust steer recovery: %v\n%s", err, out)
			}
			goState, rustState := activeRecoveryState(t, goDB), activeRecoveryState(t, rustDB)
			for i := range goState {
				if normalizeRecoveryClocks(t, goState[i], start, end) != normalizeRecoveryClocks(t, rustState[i], start, end) {
					t.Fatalf("state %d:\nGo %s\nRust %s", i, goState[i], rustState[i])
				}
			}
			if !slices.Equal(before[4:], rustState[4:]) {
				t.Fatal("releasing steers changed messages or notices")
			}
			var events, jobs string
			if err := rustDB.QueryRow(`SELECT json_group_array(json_array(
				json_extract(data,'$.type'),COALESCE(json_extract(data,'$.run.jobID'),json_extract(data,'$.runID')),json_extract(data,'$.agentID')))
				FROM (SELECT data FROM events ORDER BY seq)`).Scan(&events); err != nil || events != phase.events {
				t.Fatalf("persisted events %s: %v", events, err)
			}
			if phase.outcome == "trigger" {
				if !slices.Equal(before[:3], rustState[:3]) {
					t.Fatal("failed release committed a run or job change")
				}
			} else {
				if err := rustDB.QueryRow(`SELECT json_group_array(json_array(id,state,delivery,json_extract(input,'$.parentRunID'),enqueued_seq))
					FROM (SELECT * FROM jobs WHERE id LIKE 'steer-%' ORDER BY id)`).Scan(&jobs); err != nil ||
					jobs != `[["steer-none","queued","queue",null,null],["steer-one","queued","queue",null,null],["steer-other","steer","steer","message",4],["steer-two","queued","queue",null,3]]` {
					t.Fatalf("persisted steer jobs %s: %v", jobs, err)
				}
			}
			t.Logf("matched persisted runs, jobs, messages and events: %s", events)
		})
	}
}
