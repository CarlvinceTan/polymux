package store

import (
	"bytes"
	"database/sql"
	"encoding/json"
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

type inboxStep struct {
	Mode    string `json:"mode"`
	ID      string `json:"id"`
	Thread  string `json:"thread"`
	Agent   string `json:"agent"`
	Trigger string `json:"trigger"`
}

func TestRustInboxParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_INBOX")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_INBOX to the Rust inbox_fixture executable")
	}
	goFile, rustFile := seedInbox(t), seedInbox(t)
	s, err := Open(t.Context(), goFile)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	steps := []inboxStep{
		{Mode: "work", ID: "rich"}, {Mode: "work", ID: "legacy"},
		{Mode: "work", ID: "null-json"}, {Mode: "work", ID: "missing-message"},
		{Mode: "work", ID: "absent"}, {Mode: "work", ID: "bad-json"},
		{Mode: "job", Thread: "a"}, {Mode: "child", Thread: "a"},
		{Mode: "job", Thread: "a"}, {Mode: "job", Thread: "a"},
		{Mode: "job", Thread: "a"}, {Mode: "child", Thread: "a"},
		{Mode: "job", Thread: "b"}, {Mode: "job", Thread: "bad"},
		{Mode: "child", Thread: "bad"}, {Mode: "job", Thread: "missing"},
		{Mode: "work", ID: "null-fields"},
		{Mode: "new", ID: "a<&>\x00\u2028\u2029", Thread: "a/\\\"b", Agent: "世界", Trigger: "message"},
		{Mode: "new", ID: "a<&>\x00\u2028\u2029", Thread: "a/\\\"b", Agent: "世界", Trigger: "child"},
		{Mode: "new", ID: "a<&>\x00\u2028\u2029", Thread: "a/\\\"b", Agent: "替", Trigger: "message"},
		{Mode: "new"},
	}
	start := time.Now()
	expected := make([]string, 0, len(steps))
	runIDs := make([]string, 0, 4)
	for _, step := range steps {
		var value string
		var err error
		switch step.Mode {
		case "work":
			var work Work
			work, err = s.Work(t.Context(), step.ID)
			if err == nil {
				value = inboxJSON(t, work)
			}
		case "job":
			value, err = s.Job(t.Context(), step.Thread)
		case "child":
			value, err = s.ChildJob(t.Context(), step.Thread)
		case "new":
			run := NewRun(step.ID, step.Thread, step.Agent, step.Trigger)
			runIDs = append(runIDs, run.ID)
			value = inboxJSON(t, run)
		}
		var syntax *json.SyntaxError
		var sqliteErr sqlite3.Error
		switch {
		case errors.Is(err, sql.ErrNoRows):
			value = "missing"
		case errors.As(err, &syntax):
			value = "decode"
		case errors.As(err, &sqliteErr):
			value = "sql-error"
		case err != nil:
			t.Fatal(err)
		}
		expected = append(expected, value)
	}
	if runIDs[0] != runIDs[1] || runIDs[0] == runIDs[2] {
		t.Fatal("fixture did not exercise stable run identity")
	}
	cmd := osexec.CommandContext(t.Context(), probe, rustFile)
	cmd.Stdin = strings.NewReader(inboxJSON(t, steps))
	out, err := cmd.CombinedOutput()
	end := time.Now()
	if err != nil {
		t.Fatalf("Rust inbox: %v\n%s", err, out)
	}
	var actual []string
	if err := json.Unmarshal(out, &actual); err != nil || len(actual) != len(expected) {
		t.Fatalf("invalid Rust inbox results: %v", err)
	}
	for i, step := range steps {
		want, got := expected[i], actual[i]
		if step.Mode == "new" {
			want, got = normalizeRunClock(t, want, start, end), normalizeRunClock(t, got, start, end)
		}
		if want != got {
			t.Fatalf("step %d: Go %s; Rust %s", i, want, got)
		}
	}
	if !slices.Equal(actual[3:16], []string{"missing", "missing", "decode", "legacy", "child", "null-json", "rich", "missing", "missing", "other", "sql-error", "sql-error", "missing"}) {
		t.Fatalf("inbox fixture did not exercise intended claims: %q", actual[3:16])
	}
	for _, file := range []string{goFile, rustFile} {
		db := openRaw(t, file, "ro")
		var data string
		err := db.QueryRow(`SELECT json_group_array(json_array(id,state)) FROM (SELECT * FROM jobs ORDER BY id)`).Scan(&data)
		db.Close()
		if err != nil || data != `[["bad-json","queued"],["child","running"],["legacy","running"],["missing-message","done"],["null-fields","done"],["null-json","running"],["other","running"],["rich","running"],["steer","steer"]]` {
			t.Fatalf("inbox claim state %s: %v", data, err)
		}
	}
	t.Log("matched inbox claim order and persisted state, legacy work reads, malformed jobs, and exact run IDs")
}

func seedInbox(t *testing.T) string {
	t.Helper()
	file := filepath.Join(t.TempDir(), "inbox.db")
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.Register(t.Context(), []contract.Agent{{ID: "a"}}); err != nil {
		t.Fatal(err)
	}
	m := contract.Message{ID: "legacy", ThreadID: "a", Role: "user", Status: "done", Seq: 1}
	work := Work{Trigger: "message", Message: m, ParentRunID: new(""), DeliveryID: "delivery",
		Task: "Task <&>", Targets: []string{"a", "b"}, Routing: "explicit", RoutineID: new("routine"),
		TaskID: "task", Hops: -1, Generation: 5, FromAgentID: "other", DeviceID: "phone",
		External: &contract.ExternalAgent{Name: "Fixture", Args: []string{"<>&", "\u2028"}}}
	if _, err := s.DB.Exec(`
INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('legacy','a',1,'user','done',?);
INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('bad-json','a',2,'user','done','{}');
INSERT INTO jobs(id,thread_id,request,state,input,enqueued_seq) VALUES
 ('rich','a','{}','queued',?,3),
 ('null-json','a','{}','queued','null',null),
 ('child','a','{}','queued','{"trigger":"child"}',1),
 ('legacy','a','{}','queued',null,null),
 ('other','b','{}','queued','{}',1),
 ('steer','a','{}','steer','{}',2),
 ('missing-message','a','{}','done',null,4),
 ('bad-json','bad','{}','queued','<',1),
 ('null-fields','a','{}','done','{"message":null,"generation":null,"deliveryID":""}',5);`, inboxJSON(t, m), inboxJSON(t, work)); err != nil {
		t.Fatal(err)
	}
	// Null enqueue positions sort first and then retain insertion order.
	if _, err := s.DB.Exec(`UPDATE jobs SET rowid=0 WHERE id='legacy'`); err != nil {
		t.Fatal(err)
	}
	return file
}

func inboxJSON(t *testing.T, value any) string {
	t.Helper()
	data, err := json.Marshal(value)
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

func normalizeRunClock(t *testing.T, raw string, start, end time.Time) string {
	t.Helper()
	var run contract.Run
	layout := "2006-01-02T15:04:05.000000000Z"
	if err := json.Unmarshal([]byte(raw), &run); err != nil {
		t.Fatal(err)
	}
	stamp, err := time.Parse(layout, run.CreatedAt)
	if err != nil || stamp.Before(start) || stamp.After(end) || run.UpdatedAt != run.CreatedAt {
		t.Fatalf("bad run clock %q, updated %q", run.CreatedAt, run.UpdatedAt)
	}
	return string(bytes.ReplaceAll([]byte(raw), []byte(run.CreatedAt), []byte("<clock>")))
}
