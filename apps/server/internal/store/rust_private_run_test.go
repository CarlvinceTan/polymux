package store

import (
	"bytes"
	"encoding/json"
	"errors"
	"math"
	"os"
	osexec "os/exec"
	"path/filepath"
	"slices"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/mattn/go-sqlite3"
)

func TestRustPrivateRunParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_PRIVATE_RUN")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_PRIVATE_RUN to the Rust private_run_fixture executable")
	}
	seed := func() (*Store, string) {
		file := filepath.Join(t.TempDir(), "voice.db")
		s, err := Open(t.Context(), file)
		if err != nil {
			t.Fatal(err)
		}
		if err := s.Register(t.Context(), []contract.Agent{{ID: "a"}, {ID: "b"}}); err != nil {
			t.Fatal(err)
		}
		if _, err := s.DB.Exec(`
INSERT INTO jobs(id,thread_id,request,state,input,delivery,enqueued_seq) VALUES
 ('existing','a','{"prior":true}','queued','{"old":"input"}','steer',1),
 ('failed-existing','a','{}','queued','{"keep":true}','queue',2);
INSERT INTO run_submissions VALUES ('malformed','not an integer'),('numeric-blob',x'3432'),('invalid-blob',x'7878');
CREATE TRIGGER fixture_private_failure BEFORE INSERT ON runs
 WHEN NEW.id IN ('fail-new','fail-existing') BEGIN SELECT RAISE(ABORT,'fixture run failure'); END;`); err != nil {
			t.Fatal(err)
		}
		return s, file
	}
	goStore, goFile := seed()
	rustStore, rustFile := seed()
	if err := rustStore.Close(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { goStore.Close() })
	runs := []contract.Run{
		{ID: "voice", JobID: "existing", ConversationID: "a", AgentID: "a", Trigger: "message", Status: "running"},
		{ID: "voice", JobID: "new-job", ConversationID: "b", AgentID: "b", Trigger: "message", Status: "completed",
			Seq: 19, Summary: "Voice <&>", Tools: []contract.ToolActivity{{ID: "tool", RunID: "voice", Name: "Note", Status: "completed"}}},
		{ID: "fail-new", JobID: "failed-new", ConversationID: "a", Status: "failed"},
		{ID: "fail-existing", JobID: "failed-existing", ConversationID: "a", Status: "failed"},
		{JobID: "invalid", ConversationID: "a"},
		{ID: "missing-job", ConversationID: "a"},
		{ID: "missing-thread", JobID: "invalid"},
	}
	want := []string{"saved", "saved", "rollback", "rollback", "invalid", "invalid", "invalid"}
	for i, run := range runs {
		err := goStore.PutPrivateRun(t.Context(), run)
		var sqlErr sqlite3.Error
		got := "saved"
		switch {
		case errors.Is(err, ErrConflict):
			got = "invalid"
		case errors.As(err, &sqlErr) && sqlErr.ExtendedCode == sqlite3.ErrConstraintTrigger:
			got = "rollback"
		case err != nil:
			t.Fatal(err)
		}
		if got != want[i] {
			t.Fatalf("Go private run step %d: got %s, want %s", i, got, want[i])
		}
	}
	lookup := func(s *Store, run string) *int64 {
		id, ok := s.Submission(t.Context(), run)
		if !ok {
			return nil
		}
		return &id
	}
	checkpoint := [6]*int64{lookup(goStore, "unpublished"), nil, nil, lookup(goStore, "malformed"),
		lookup(goStore, "numeric-blob"), lookup(goStore, "invalid-blob")}
	if err := goStore.SaveSubmission(t.Context(), "unpublished", math.MinInt64); err != nil {
		t.Fatal(err)
	}
	checkpoint[1] = lookup(goStore, "unpublished")
	if err := goStore.SaveSubmission(t.Context(), "unpublished", math.MaxInt64); err != nil {
		t.Fatal(err)
	}
	if err := goStore.Close(); err != nil {
		t.Fatal(err)
	}
	goStore, err := Open(t.Context(), goFile)
	if err != nil {
		t.Fatal(err)
	}
	checkpoint[2] = lookup(goStore, "unpublished")
	if checkpoint[0] != nil || checkpoint[3] != nil || checkpoint[1] == nil || *checkpoint[1] != math.MinInt64 ||
		checkpoint[2] == nil || *checkpoint[2] != math.MaxInt64 || checkpoint[4] == nil || *checkpoint[4] != 42 || checkpoint[5] != nil {
		t.Fatal("Go did not exercise absent, malformed, and overwritten submission IDs")
	}
	input, err := json.Marshal(runs)
	if err != nil {
		t.Fatal(err)
	}
	cmd := osexec.CommandContext(t.Context(), probe, rustFile)
	cmd.Stdin = bytes.NewReader(input)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("Rust private run probe: %v\n%s", err, out)
	}
	expected, err := json.Marshal([2]any{want, checkpoint})
	if err != nil || !bytes.Equal(expected, bytes.TrimSpace(out)) {
		t.Fatalf("Go private run outcomes %s, Rust %s: %v", expected, out, err)
	}
	if want, got := privateRunRows(t, goFile), privateRunRows(t, rustFile); !slices.Equal(want, got) {
		t.Fatalf("Go private run rows %q\nRust rows %q", want, got)
	}
	t.Log("matched private run bytes, preserved existing job metadata, verified rollback, and reopened the overwritten submission without public events")
}

func privateRunRows(t *testing.T, file string) []string {
	t.Helper()
	db := openRaw(t, file, "ro")
	defer db.Close()
	var result []string
	for _, query := range []struct{ sql, expected string }{
		{`SELECT json_group_array(json_array(id,thread_id,request,state,input,delivery,enqueued_seq)) FROM (SELECT * FROM jobs ORDER BY id)`,
			`[["existing","a","{\"prior\":true}","done","{\"old\":\"input\"}","steer",1],["failed-existing","a","{}","queued","{\"keep\":true}","queue",2],["new-job","b","{}","done","{}","queue",null]]`},
		{`SELECT json_group_array(json_array(id,job_id,thread_id,agent_id,status)) FROM runs`, `[["voice","existing","a","a","completed"]]`},
		{`SELECT data FROM runs WHERE id='voice'`, ""},
		{`SELECT json_group_array(json_array(run_id,quote(submission_id))) FROM (SELECT * FROM run_submissions ORDER BY run_id)`,
			`[["invalid-blob","X'7878'"],["malformed","'not an integer'"],["numeric-blob","X'3432'"],["unpublished","9223372036854775807"]]`},
		{`SELECT count(*) FROM events`, "0"},
		{`SELECT count(*) FROM notices`, "0"},
		{`SELECT sum(last_seq) FROM threads`, "0"},
	} {
		var data string
		if err := db.QueryRow(query.sql).Scan(&data); err != nil || query.expected != "" && data != query.expected {
			t.Fatalf("%s: got %q, want %q: %v", query.sql, data, query.expected, err)
		}
		result = append(result, data)
	}
	return result
}
