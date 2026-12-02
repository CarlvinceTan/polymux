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
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

type runReadQuery struct {
	Mode   string `json:"mode"`
	ID     string `json:"id"`
	Before int64  `json:"before"`
	Limit  int    `json:"limit"`
}

func TestRustRunReadParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_RUN_READS")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_RUN_READS to the Rust run_reads_fixture executable")
	}
	file := filepath.Join(t.TempDir(), "runs.db")
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	seedRunReads(t, s)

	queries := []runReadQuery{
		{Mode: "run", ID: "latest"}, {Mode: "run", ID: "missing"},
		{Mode: "runs", ID: "a"}, {Mode: "runs", ID: "empty"}, {Mode: "runs"},
		{Mode: "all"},
		{Mode: "page", ID: "a", Limit: 6}, {Mode: "page", ID: "a", Before: 4, Limit: 6},
		{Mode: "page", ID: "a", Before: -1, Limit: 1}, {Mode: "page", ID: "a", Limit: 0},
		{Mode: "page", ID: "b", Limit: 4}, {Mode: "page", ID: "b", Before: 7, Limit: 1},
		{Mode: "page", ID: "a", Before: 5, Limit: 1},
	}
	got := compareRunReads(t, s, probe, file, queries)
	if got[1] != "missing" || got[3] != "[]" || got[4] != "[]" || got[6] != "missing" || got[9] != "[]" {
		t.Fatalf("did not exercise missing and empty run reads: %q", got)
	}
	for pos, want := range map[int][]string{
		2:  {"waiting-peer", "waiting-input", "running", "queued", "latest"},
		7:  {"running", "latest"},
		10: {"other-thread", "running"},
		11: {"other-thread"},
		12: {"running"},
	} {
		var runs []contract.Run
		if err := json.Unmarshal([]byte(got[pos]), &runs); err != nil {
			t.Fatal(err)
		}
		var ids []string
		for _, run := range runs {
			ids = append(ids, run.ID)
			if pos == 2 && len(run.Tools) != 0 {
				t.Fatal("run summary retained tool output")
			}
		}
		if !slices.Equal(ids, want) {
			t.Fatalf("query %d run IDs %v, want %v", pos, ids, want)
		}
		if pos == 7 && len(runs[1].Tools) != 1 {
			t.Fatal("paged run dropped tool output")
		}
	}
	if got[8] != "missing" {
		t.Fatal("negative before did not include the dangling run")
	}

	if _, err := s.DB.Exec(`UPDATE runs SET data=json_set(data,'$.attempt',NULL,'$.summary',NULL,
		'$.tools[0].name',NULL,'$.external.name',NULL) WHERE id='latest'`); err != nil {
		t.Fatal(err)
	}
	compareRunReads(t, s, probe, file, []runReadQuery{
		{Mode: "run", ID: "latest"}, {Mode: "page", ID: "a", Before: 4, Limit: -1},
	})
	t.Run("external-args", func(t *testing.T) {
		queries := []runReadQuery{{Mode: "run", ID: "latest"}, {Mode: "page", ID: "a", Before: 4, Limit: -1}}
		for _, tc := range []struct{ name, raw string }{
			{"null-array", `null`}, {"empty-array", `[]`},
			{"null-elements", `[null,"<&>",null,""]`}, {"non-string", `["ok",42]`},
		} {
			t.Run(tc.name, func(t *testing.T) {
				if _, err := s.DB.Exec(`UPDATE runs SET data=json_set(data,'$.external.args',json(?)) WHERE id='latest'`, tc.raw); err != nil {
					t.Fatal(err)
				}
				compareRunReads(t, s, probe, file, queries)
			})
		}
		if _, err := s.DB.Exec(`UPDATE runs SET data=json_remove(data,'$.external.args') WHERE id='latest'`); err != nil {
			t.Fatal(err)
		}
	})
	if _, err := s.DB.Exec(`UPDATE runs SET data=json_set(data,'$.tools[0].output',42) WHERE id='latest'`); err != nil {
		t.Fatal(err)
	}
	for _, result := range compareRunReads(t, s, probe, file, []runReadQuery{
		{Mode: "run", ID: "latest"}, {Mode: "runs", ID: "a"}, {Mode: "runs"}, {Mode: "page", ID: "a", Before: 4, Limit: -1},
	}) {
		if result != "decode" {
			t.Fatal("malformed typed run was not rejected")
		}
	}
	if _, err := s.DB.Exec(`UPDATE messages SET data=json_set(data,'$.runID',42) WHERE id='running:done:cross';
INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('dangling','b',1,'assistant','done','{"runID":"missing"}');`); err != nil {
		t.Fatal(err)
	}
	if result := compareRunReads(t, s, probe, file, []runReadQuery{{Mode: "page", ID: "b", Limit: -1}}); result[0] != "decode" {
		t.Fatal("a dangling run lookup preceded decoding the full message page")
	}
	t.Log("matched active run order, latest-per-agent, paged first occurrence, rich tool fields, and missing or malformed links")
}

func compareRunReads(t *testing.T, s *Store, probe, file string, queries []runReadQuery) []string {
	t.Helper()
	ctx := t.Context()
	want := make([]string, 0, len(queries))
	for _, query := range queries {
		var value any
		var err error
		switch query.Mode {
		case "run":
			value, err = s.Run(ctx, query.ID)
		case "runs":
			value, err = s.Runs(ctx, query.ID)
		case "all":
			value, err = s.threadRuns(ctx, query.ID)
		case "page":
			value, err = s.PageRuns(ctx, query.ID, query.Before, query.Limit)
		}
		var badType *json.UnmarshalTypeError
		switch {
		case errors.Is(err, sql.ErrNoRows):
			want = append(want, "missing")
		case errors.As(err, &badType):
			want = append(want, "decode")
		case err != nil:
			t.Fatal(err)
		default:
			raw, err := json.Marshal(value)
			if err != nil {
				t.Fatal(err)
			}
			want = append(want, string(raw))
		}
	}
	input, err := json.Marshal(queries)
	if err != nil {
		t.Fatal(err)
	}
	cmd := osexec.CommandContext(ctx, probe, file)
	cmd.Stdin = bytes.NewReader(input)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("Rust run reads: %v\n%s", err, out)
	}
	var got []string
	if err := json.Unmarshal(out, &got); err != nil || !slices.Equal(want, got) {
		t.Fatalf("Go run reads %q\nRust run reads %s: %v", want, out, err)
	}
	return got
}

func seedRunReads(t *testing.T, s *Store) {
	t.Helper()
	ctx := t.Context()
	if err := s.Register(ctx, []contract.Agent{{ID: "a"}, {ID: "b"}}); err != nil {
		t.Fatal(err)
	}
	put := func(id, thread, agent, status, at string, seq int64) {
		t.Helper()
		run := contract.Run{ID: id, JobID: "job", ConversationID: thread, AgentID: agent, Trigger: "message",
			Status: status, CreatedAt: at, Seq: seq, Attempt: 1}
		if id == "latest" {
			empty := ""
			run.TaskID, run.SourceMessageID, run.ParentRunID, run.RoutineID = &empty, &empty, &empty, &empty
			run.MessageID, run.ToolID, run.FinishedAt, run.Outcome = &empty, &empty, &empty, &empty
			run.StartedAt, run.StatusText, run.Notice = &empty, &empty, &empty
			run.Error = &contract.Error{Code: "fixture", Message: "<&>\u2028"}
			run.Tools = []contract.ToolActivity{{ID: "tool", RunID: id, Name: "Fixture", Status: "completed", Output: &empty}}
			run.External = &contract.ExternalAgent{Name: "Fixture", Agent: "fixture", Command: "fixture", Args: []string{"<&>"}}
		}
		data, err := json.Marshal(run)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := s.DB.Exec(`INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES(?,?,?,?,?,?)`,
			id, run.JobID, thread, agent, status, string(data)); err != nil {
			t.Fatal(err)
		}
	}
	put("running", "a", "a", "running", "2026-01-01", 1)
	put("waiting-input", "a", "a", "waiting_input", "2026-01-02", 2)
	put("waiting-peer", "a", "a", "waiting_peer", "2026-01-03", 3)
	put("tie-lower", "a", "a", "completed", "2026-01-05", 4)
	put("latest", "a", "a", "completed", "2026-01-05", 5)
	put("queued", "a", "b", "queued", "2026-01-04", 6)
	put("other-thread", "b", "b", "completed", "2026-01-06", 1)
	for i, item := range []struct{ thread, run, status string }{
		{"a", "running", "done"}, {"a", "latest", "done"}, {"a", "running", "done"},
		{"a", "tie-lower", "silent"}, {"a", "missing", "done"}, {"b", "other-thread", "done"},
		{"b", "running", "done"},
	} {
		m := contract.Message{ID: item.run + ":" + item.status, ThreadID: item.thread,
			RunID: &item.run, Role: "assistant", Status: item.status, Seq: int64(i + 1)}
		if i == 2 {
			m.ID += ":duplicate"
		}
		if item.thread == "b" && item.run == "running" {
			m.ID += ":cross"
		}
		data, err := json.Marshal(m)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := s.DB.Exec(`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES(?,?,?,?,?,?)`,
			m.ID, m.ThreadID, m.Seq, m.Role, m.Status, string(data)); err != nil {
			t.Fatal(err)
		}
	}
}
