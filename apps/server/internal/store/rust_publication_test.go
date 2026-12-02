package store

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"errors"
	"os"
	osexec "os/exec"
	"path/filepath"
	"reflect"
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
