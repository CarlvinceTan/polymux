package store

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"os"
	osexec "os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/mattn/go-sqlite3"
)

const publicationTime = "2026-01-02T03:04:05Z"

type publishStep struct {
	Attachment contract.Attachment `json:"attachment"`
	Path       string              `json:"path"`
	Event      contract.Event      `json:"event"`
	Message    *contract.Message   `json:"message"`
}

func TestRustPublicationParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_PUBLICATION")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_PUBLICATION to the Rust publication_fixture executable")
	}
	goFile, rustFile := seedPublication(t), seedPublication(t)
	steps := publicationSteps()
	start := time.Now()
	expected := publishGo(t, goFile, steps)
	actual := publishRust(t, probe, rustFile, publicationSteps())
	end := time.Now()
	if len(expected) != len(actual) {
		t.Fatalf("Go returned %d steps; Rust %d", len(expected), len(actual))
	}
	for i, want := range expected {
		got := actual[i]
		if strings.HasPrefix(want, "{") {
			want, got = clockJSON(t, want, start, end), clockJSON(t, got, start, end)
		}
		if want != got {
			t.Fatalf("step %d: Go %s\nRust %s", i, want, got)
		}
	}
	if !reflect.DeepEqual(actual[4:], []string{"conflict", "trigger", "missing"}) {
		t.Fatalf("publication failure cases not exercised: %q", actual[4:])
	}
	want, got := publicationState(t, goFile, start, end), publicationState(t, rustFile, start, end)
	if !reflect.DeepEqual(want, got) {
		t.Fatalf("Go persisted rows %q\nRust persisted rows %q", want, got)
	}
	t.Log("matched four committed events, one immutable attachment path, one notice, push filtering, and three transactional rollbacks")
}

func TestRustRunLinkedPublicationParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_PUBLICATION")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_PUBLICATION to the Rust publication_fixture executable")
	}
	seed := func() string {
		file := seedPublication(t)
		db := openRaw(t, file, "rw")
		defer db.Close()
		if _, err := db.Exec(`
INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES
 ('live','job','a','a','running','{"trigger":"message"}'),
 ('completed','job','a','a','completed','{"trigger":"created"}'),
 ('failed','job','a','a','failed','{"trigger":"routine"}'),
 ('cancelled','job','a','a','cancelled','{"trigger":"peer"}'),
 ('interrupted','job','a','a','interrupted','{"trigger":"message"}');`); err != nil {
			t.Fatal(err)
		}
		return file
	}
	steps := func() []publishStep {
		var result []publishStep
		add := func(id, status, eventRun, messageRun string, embedded bool) {
			step := publicationSteps()[0]
			step.Attachment.ID, step.Path = id, id
			step.Message.ID, step.Message.Status, step.Message.RunID = id, status, &messageRun
			step.Event.Attachment = &step.Attachment
			step.Message.Parts[0].Attachment = &step.Attachment
			step.Event.MessageID, step.Event.RunID = new(id), &eventRun
			step.Event.Type = "message.attachment"
			if status == "done" {
				step.Event.Type = "message.done"
			}
			if embedded {
				step.Event.Message = step.Message
				step.Message = nil
			}
			result = append(result, step)
		}
		add("live", "streaming", "live", "failed", false)
		add("unknown-run", "streaming", "not-found", "failed", false)
		for _, terminal := range []string{"completed", "failed", "cancelled", "interrupted"} {
			add("reject-"+terminal, "streaming", terminal, "live", false)
		}
		add("embedded", "streaming", "completed", "completed", true)
		add("created", "done", "failed", "completed", false)
		add("peer", "done", "failed", "cancelled", false)
		add("message", "done", "failed", "interrupted", false)
		add("routine", "done", "completed", "failed", false)
		add("unknown-notice", "done", "completed", "missing", false)
		add("push-fail", "done", "completed", "failed", false)
		add("routine", "done", "completed", "failed", false)
		return result
	}
	goFile, rustFile := seed(), seed()
	start := time.Now()
	want := publishGo(t, goFile, steps())
	got := publishRust(t, probe, rustFile, steps())
	end := time.Now()
	if !slices.Equal(want, got) || len(got) != 14 {
		t.Fatalf("Go events %q\nRust events %q", want, got)
	}
	if !slices.Equal(got[2:6], []string{"cancelled", "cancelled", "cancelled", "cancelled"}) || got[12] != "trigger" {
		t.Fatal("terminal run or notice rollback was not exercised")
	}
	state := func(file string) []string {
		db := openRaw(t, file, "ro")
		defer db.Close()
		var snapshot []string
		for _, entry := range []struct{ query, want string }{
			{`SELECT last_seq FROM threads WHERE id='a'`, "9"},
			{`SELECT count(*) FROM attachments`, "8"},
			{`SELECT count(*) FROM messages`, "7"},
			{`SELECT json_group_array(notice_key) FROM (SELECT notice_key FROM notices ORDER BY seq)`, `["routine","unknown-notice"]`},
			{`SELECT json_group_array(device_id) FROM (SELECT device_id FROM push_queue ORDER BY notice_seq)`, `["enabled","enabled"]`},
			{`SELECT json_group_array(json_array(id,status,data)) FROM (SELECT * FROM runs ORDER BY id)`, ""},
			{`SELECT json_group_array(data) FROM (SELECT data FROM events ORDER BY seq)`, ""},
			{`SELECT json_group_array(json_array(id,path,data)) FROM (SELECT * FROM attachments ORDER BY id)`, ""},
			{`SELECT json_group_array(data) FROM (SELECT data FROM messages ORDER BY id)`, ""},
		} {
			var data string
			if err := db.QueryRow(entry.query).Scan(&data); err != nil || entry.want != "" && data != entry.want {
				t.Fatalf("%s: got %q, want %q: %v", entry.query, data, entry.want, err)
			}
			snapshot = append(snapshot, data)
		}
		rows, err := db.Query(`SELECT data FROM notices ORDER BY seq`)
		if err != nil {
			t.Fatal(err)
		}
		defer rows.Close()
		for rows.Next() {
			var data string
			if err := rows.Scan(&data); err != nil {
				t.Fatal(err)
			}
			snapshot = append(snapshot, clockJSON(t, data, start, end))
		}
		if err := rows.Err(); err != nil {
			t.Fatal(err)
		}
		return snapshot
	}
	if want, got := state(goFile), state(rustFile); !slices.Equal(want, got) {
		t.Fatalf("Go rows %q\nRust rows %q", want, got)
	}
	t.Log("matched terminal streaming rejection, done-card notices, run links, and rollback without changing run state")
}

func seedPublication(t *testing.T) string {
	t.Helper()
	file := filepath.Join(t.TempDir(), "publication.db")
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.Register(t.Context(), []contract.Agent{{ID: "a", Name: "A <&>"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := s.DB.ExecContext(t.Context(), `
INSERT INTO push_devices(id,token,environment,server,enabled,muted) VALUES
 ('enabled','fixture','sandbox','server',1,'[]'),
 ('muted','fixture','sandbox','server',1,'["a"]'),
 ('disabled','fixture','sandbox','server',0,'[]');
CREATE TRIGGER fixture_indexed AFTER INSERT ON events
 WHEN NEW.thread_id='a' AND NEW.seq=1
 BEGIN UPDATE messages SET indexing_state='ready' WHERE id='reply'; END;
CREATE TRIGGER fixture_push_failure BEFORE INSERT ON push_queue
 WHEN (SELECT notice_key FROM notices WHERE seq=NEW.notice_seq)='push-fail'
 BEGIN SELECT RAISE(ABORT,'fixture push failure'); END;`); err != nil {
		t.Fatal(err)
	}
	return file
}

func publicationSteps() []publishStep {
	attachment := contract.Attachment{ID: "file", Name: "Card <&>", Kind: "file", MimeType: "text/plain",
		URL: "/attachments/file/content", IndexingState: "ready", Size: 9, Width: new(320.0)}
	makeStep := func(thread, id, role, status, event, path string, item contract.Attachment) publishStep {
		return publishStep{
			Attachment: item, Path: path,
			Event: contract.Event{ConversationID: thread, MessageID: &id, AgentID: new("a"),
				Type: event, Attachment: &item, CreatedAt: publicationTime},
			Message: &contract.Message{ID: id, ThreadID: thread, AgentID: new("a"),
				Role: role, Status: status, CreatedAt: publicationTime,
				Parts: []contract.Part{{Kind: "attachment", Attachment: &item}}},
		}
	}
	first := makeStep("a", "reply", "assistant", "streaming", "message.start", "original-file", attachment)
	attachment.Name = "Changed card"
	done := makeStep("a", "reply", "assistant", "done", "message.done", "never-replace", attachment)
	repeat := makeStep("a", "reply", "assistant", "done", "message.done", "never-replace", attachment)
	embedded := makeStep("a", "event-only", "assistant", "done", "message.done", "never-replace", attachment)
	eventOnly := publishStep{
		Attachment: attachment, Path: "never-replace",
		Event: contract.Event{ConversationID: "a", Type: "message.done", Attachment: &attachment, Message: embedded.Message},
	}
	attachment.ID = "conflicted-file"
	conflict := makeStep("a", "reply", "user", "done", "message.done", "rollback-one", attachment)
	attachment.ID = "failed-push-file"
	push := makeStep("a", "push-fail", "assistant", "done", "message.done", "rollback-two", attachment)
	attachment.ID = "missing-thread-file"
	missing := makeStep("missing", "missing-reply", "assistant", "done", "message.done", "rollback-three", attachment)
	return []publishStep{first, done, repeat, eventOnly, conflict, push, missing}
}

func publishGo(t *testing.T, file string, steps []publishStep) []string {
	t.Helper()
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	var result []string
	for _, step := range steps {
		event, err := s.PublishAttachment(t.Context(), step.Attachment, step.Path, step.Event, step.Message)
		var sqliteErr sqlite3.Error
		switch {
		case err == nil:
			raw, err := json.Marshal(event)
			if err != nil {
				t.Fatal(err)
			}
			result = append(result, string(raw))
		case errors.Is(err, sql.ErrNoRows):
			result = append(result, "missing")
		case errors.Is(err, context.Canceled):
			result = append(result, "cancelled")
		case strings.Contains(err.Error(), "belongs to another chat"):
			result = append(result, "conflict")
		case errors.As(err, &sqliteErr) && sqliteErr.ExtendedCode == sqlite3.ErrConstraintTrigger:
			result = append(result, "trigger")
		default:
			t.Fatal(err)
		}
	}
	return result
}

func publishRust(t *testing.T, probe, file string, steps []publishStep) []string {
	t.Helper()
	input, err := json.Marshal(steps)
	if err != nil {
		t.Fatal(err)
	}
	cmd := osexec.CommandContext(t.Context(), probe, file)
	cmd.Stdin = bytes.NewReader(input)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("Rust publication probe: %v\n%s", err, out)
	}
	var result []string
	if err := json.Unmarshal(out, &result); err != nil {
		t.Fatalf("invalid Rust publication results: %v\n%s", err, out)
	}
	return result
}

func clockJSON(t *testing.T, data string, start, end time.Time) string {
	t.Helper()
	var record struct {
		CreatedAt string `json:"createdAt"`
	}
	if err := json.Unmarshal([]byte(data), &record); err != nil {
		t.Fatal(err)
	}
	if record.CreatedAt == publicationTime {
		return data
	}
	stamp, err := time.Parse(time.RFC3339Nano, record.CreatedAt)
	if err != nil || stamp.Before(start) || stamp.After(end) || stamp.Format(time.RFC3339Nano) != record.CreatedAt ||
		!strings.HasSuffix(record.CreatedAt, "Z") {
		t.Fatalf("invalid publication clock %q", record.CreatedAt)
	}
	old := `"createdAt":"` + record.CreatedAt + `"`
	return strings.Replace(data, old, `"createdAt":"<clock>"`, 1)
}

func publicationState(t *testing.T, file string, start, end time.Time) []string {
	t.Helper()
	db := openRaw(t, file, "ro")
	defer db.Close()
	scalars := []struct{ query, expected string }{
		{`SELECT last_seq FROM threads WHERE id='a'`, "4"},
		{`SELECT json_group_array(json_array(id,path)) FROM attachments`, `[["file","original-file"]]`},
		{`SELECT json_group_array(json_array(id,seq,indexing_state)) FROM messages`, `[["reply",1,"pending"]]`},
		{`SELECT json_group_array(device_id) FROM push_queue`, `["enabled"]`},
		{`SELECT json_group_array(json_array(name,seq)) FROM (SELECT * FROM sqlite_sequence ORDER BY name)`, ""},
		{`SELECT data FROM attachments WHERE id='file'`, ""},
		{`SELECT data FROM messages WHERE id='reply'`, ""},
	}
	var state []string
	for _, item := range scalars {
		var value string
		if err := db.QueryRowContext(t.Context(), item.query).Scan(&value); err != nil {
			t.Fatal(err)
		}
		if item.expected != "" && value != item.expected {
			t.Fatalf("%s: got %q, want %q", item.query, value, item.expected)
		}
		state = append(state, value)
	}
	for _, seq := range []int{1, 2, 3, 4} {
		var data string
		if err := db.QueryRowContext(t.Context(), `SELECT data FROM events WHERE thread_id='a' AND seq=?`, seq).Scan(&data); err != nil {
			t.Fatal(err)
		}
		state = append(state, clockJSON(t, data, start, end))
	}
	var notice string
	if err := db.QueryRowContext(t.Context(), `SELECT data FROM notices WHERE notice_key='reply'`).Scan(&notice); err != nil {
		t.Fatal(err)
	}
	var count int
	if err := db.QueryRowContext(t.Context(), `SELECT count(*) FROM notices`).Scan(&count); err != nil || count != 1 {
		t.Fatalf("notice count %d: %v", count, err)
	}
	state = append(state, clockJSON(t, notice, start, end))
	return state
}
