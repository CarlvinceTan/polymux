package store

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	osexec "os/exec"
	"path/filepath"
	"slices"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	pmruntime "github.com/CarlvinceTan/polymux/packages/runtime"
)

func TestRustResumeReadinessParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_RESUME")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_RESUME to the Rust resume_fixture executable")
	}
	ctx := t.Context()
	dir := t.TempDir()
	file := filepath.Join(dir, "polymux.db")
	s, err := Open(ctx, file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	saved, empty := filepath.Join(dir, "saved.jsonl"), filepath.Join(dir, "empty.jsonl")
	for name, content := range map[string]string{saved: "{\"kind\":\"fixture\"}\n", empty: ""} {
		if err := os.WriteFile(name, []byte(content), 0600); err != nil {
			t.Fatal(err)
		}
	}
	cases := []struct {
		name, path string
		edit       func(*contract.Run)
		ready      bool
	}{
		{name: "octet-saved", path: "octet:" + saved, ready: true},
		{name: "octet-empty", path: "octet:" + empty},
		{name: "octet-missing", path: "octet:" + filepath.Join(dir, "missing")},
		{name: "second-crash", path: "octet:" + saved, edit: func(r *contract.Run) { r.Attempt = 2 }},
		{name: "tool-pointer", path: "octet:" + saved, edit: func(r *contract.Run) { r.ToolID = new("") }},
		{name: "tool-running", path: "octet:" + saved, edit: func(r *contract.Run) {
			r.Tools = []contract.ToolActivity{{Status: "running"}}
		}},
		{name: "routine", path: "octet:" + saved, ready: true, edit: func(r *contract.Run) { r.Trigger = "routine" }},
		{name: "queued", path: "octet:" + saved, ready: true, edit: func(r *contract.Run) { r.Status = "queued" }},
		{name: "no-group-session"},
		{name: "unknown-format", path: "transcript:1"},
		{name: "malformed-id", path: "durable:1x"},
		{name: "tool-result", path: "durable:1", ready: true},
		{name: "tool-error", path: "durable:2"},
		{name: "live-tool", path: "durable:3"},
		{name: "unanswered", path: "durable:4", ready: true},
		{name: "prior-tool", path: "durable:4", edit: func(r *contract.Run) {
			r.Tools = []contract.ToolActivity{{Status: "completed"}}
		}},
		{name: "latest-wins", path: "durable:5"},
		{name: "empty-history", path: "durable:99"},
		{name: "direct", path: "durable:+1", ready: true},
		{name: "zero-text", path: "durable:6", ready: true},
		{name: "zero-real", path: "durable:7", ready: true},
		{name: "invalid-error", path: "durable:8"},
	}
	var runs []contract.Run
	var wanted []bool
	bots := []contract.Agent{{ID: "actor"}}
	for _, row := range cases {
		bots = append(bots, contract.Agent{ID: row.name})
	}
	if err := s.Register(ctx, bots); err != nil {
		t.Fatal(err)
	}
	if err := s.SaveSession(ctx, "actor", "octet:"+saved); err != nil {
		t.Fatal(err)
	}
	for _, row := range cases {
		run := contract.Run{ID: row.name, JobID: row.name, ConversationID: row.name,
			AgentID: "actor", Trigger: "message", Status: "running", Attempt: 1}
		if row.edit != nil {
			row.edit(&run)
		}
		switch {
		case row.name == "direct":
			run.AgentID = row.name
			err = s.SaveSession(ctx, run.AgentID, row.path)
		case row.path != "":
			err = s.SaveGroupSession(ctx, run.ConversationID, run.AgentID, row.path)
		}
		if err != nil {
			t.Fatal(err)
		}
		if _, err := s.DB.Exec(`INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES(?,?,?,?,?,?)`,
			run.ID, run.JobID, run.ConversationID, run.AgentID, run.Status, inboxJSON(t, run)); err != nil {
			t.Fatal(err)
		}
		runs, wanted = append(runs, run), append(wanted, row.ready)
	}
	t.Run("missing-durable", func(t *testing.T) {
		want := append([]bool(nil), wanted...)
		for i, row := range cases {
			if row.name == "tool-result" || row.name == "unanswered" || row.name == "direct" ||
				row.name == "zero-text" || row.name == "zero-real" {
				want[i] = false
			}
		}
		checkRustReadiness(t, s, probe, file, runs, want)
		if _, err := os.Stat(filepath.Join(dir, "durable.db")); !os.IsNotExist(err) {
			t.Fatalf("readiness created a missing durable store: %v", err)
		}
	})
	t.Run("durable-and-octet", func(t *testing.T) {
		writer, durable := seedDurableReadiness(t, dir)
		defer writer.Close()
		if wal, err := os.Stat(durable + "-wal"); err != nil || wal.Size() == 0 {
			t.Fatalf("expected committed durable WAL: %v", err)
		}
		before, err := os.ReadFile(durable)
		if err != nil {
			t.Fatal(err)
		}
		checkRustReadiness(t, s, probe, file, runs, wanted)
		after, err := os.ReadFile(durable)
		if err != nil || !bytes.Equal(before, after) {
			t.Fatalf("readiness changed durable database bytes: %v", err)
		}
		if _, err := writer.Exec(`INSERT INTO entries(id,conversation_id,commit_seq,record) VALUES(20,100,20,'{"kind":"pi.user"}')`); err != nil {
			t.Fatalf("durable writer could not commit after the readers: %v", err)
		}
		t.Run("null-attempt", func(t *testing.T) {
			if _, err := s.DB.Exec(`UPDATE runs SET data=json_set(data,'$.attempt',NULL) WHERE id='octet-saved'`); err != nil {
				t.Fatal(err)
			}
			checkRustReadiness(t, s, probe, file, runs, wanted)
		})
	})
	t.Run("malformed-running-row", func(t *testing.T) {
		if _, err := s.DB.Exec(`UPDATE runs SET data='<' WHERE id='tool-result'`); err != nil {
			t.Fatal(err)
		}
		var syntax *json.SyntaxError
		if _, err := s.resumingRuns(t.Context()); !errors.As(err, &syntax) {
			t.Fatalf("Go batch did not reject malformed run data: %v", err)
		}
		cmd := osexec.CommandContext(t.Context(), probe, file)
		cmd.Stdin = bytes.NewBufferString("[]")
		out, err := cmd.CombinedOutput()
		if err != nil || string(bytes.TrimSpace(out)) != `[[],"decode"]` {
			t.Fatalf("Rust batch did not reject malformed run data: %v\n%s", err, out)
		}
	})
}

func checkRustReadiness(t *testing.T, s *Store, probe, file string, runs []contract.Run, want []bool) {
	t.Helper()
	var ids []string
	for i, run := range runs {
		if got := s.ResumeReady(t.Context(), run); got != want[i] {
			t.Fatalf("Go readiness %s = %v, want %v", run.ID, got, want[i])
		}
		if want[i] && run.Status == "running" && run.Trigger != "routine" {
			ids = append(ids, run.ID)
		}
	}
	slices.Sort(ids)
	goSet, err := s.resumingRuns(t.Context())
	if err != nil {
		t.Fatal(err)
	}
	goIDs := make([]string, 0, len(goSet))
	for id := range goSet {
		goIDs = append(goIDs, id)
	}
	slices.Sort(goIDs)
	if !slices.Equal(ids, goIDs) {
		t.Fatalf("Go resuming IDs %v, want %v", goIDs, ids)
	}
	cmd := osexec.CommandContext(t.Context(), probe, file)
	cmd.Stdin = bytes.NewBufferString(inboxJSON(t, runs))
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("Rust readiness probe: %v\n%s", err, out)
	}
	if expected := inboxJSON(t, [2]any{want, ids}); expected != string(bytes.TrimSpace(out)) {
		t.Fatalf("Go readiness %s; Rust %s", expected, out)
	}
	t.Logf("matched %d readiness decisions and resuming set %v", len(want), ids)
}

func seedDurableReadiness(t *testing.T, dir string) (*sql.DB, string) {
	t.Helper()
	_, release, err := pmruntime.NewDurableStorage(dir)
	if err != nil {
		t.Fatal(err)
	}
	if err := release(); err != nil {
		t.Fatal(err)
	}
	file := filepath.Join(dir, "durable.db")
	db, err := sql.Open("sqlite", file)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { db.Close() })
	db.SetMaxOpenConns(1)
	if _, err := db.Exec(`PRAGMA wal_autocheckpoint=0`); err != nil {
		t.Fatal(err)
	}
	for i, entry := range []struct {
		conversation int
		record       string
	}{
		{1, `{"kind":"pi.tool-result","model":[{"isError":false}]}`},
		{2, `{"kind":"pi.tool-result","model":[{"isError":true}]}`},
		{3, `{"kind":"pi.tool-result"}`},
		{4, `{"kind":"pi.user"}`},
		{5, `{"kind":"pi.tool-result"}`},
		{5, `{"kind":"pi.assistant"}`},
		{6, `{"kind":"pi.tool-result","model":[{"isError":"0"}]}`},
		{7, `{"kind":"pi.tool-result","model":[{"isError":0.0}]}`},
		{8, `{"kind":"pi.user","model":[{"isError":"false"}]}`},
	} {
		if _, err := db.Exec(`INSERT INTO entries(id,conversation_id,commit_seq,record) VALUES(?,?,?,?)`,
			i+1, entry.conversation, i+1, entry.record); err != nil {
			t.Fatal(fmt.Errorf("seed durable entry: %w", err))
		}
	}
	if _, err := db.Exec(`INSERT INTO tasks(id,conversation_id,kind,status,abort_requested,background,record) VALUES
(1,1,'pi.tool','terminal',0,0,'{}'),(2,1,'pi.other','running',0,0,'{}'),(3,3,'pi.tool','waiting',0,0,'{}')`); err != nil {
		t.Fatal(err)
	}
	return db, file
}
