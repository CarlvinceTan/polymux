package store

import (
	"database/sql"
	"encoding/json"
	"errors"
	"os"
	osexec "os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/mattn/go-sqlite3"
)

type transcriptState struct {
	Direct       string      `json:"direct"`
	Group        string      `json:"group"`
	SharedGroup  string      `json:"sharedGroup"`
	Unregistered string      `json:"unregistered"`
	Paths        []string    `json:"paths"`
	Cleanups     [][2]string `json:"cleanups"`
}

func TestRustTranscriptParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_TRANSCRIPTS")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_TRANSCRIPTS to the Rust transcript_fixture executable")
	}
	goFile, rustFile := seedTranscripts(t), seedTranscripts(t)
	writeGoTranscripts(t, goFile)
	want := readGoTranscripts(t, goFile)
	got := runTranscripts(t, probe, rustFile, "write")
	goReopen := readGoTranscripts(t, rustFile)
	rustReopen := runTranscripts(t, probe, goFile, "read")
	for _, state := range []transcriptState{got, goReopen, rustReopen} {
		if !reflect.DeepEqual(want, state) {
			t.Fatalf("Go %+v\nRust interoperability %+v", want, state)
		}
	}
	t.Logf("both implementations reopened %d unique paths and %d ordered cleanup tasks", len(got.Paths), len(got.Cleanups))
}

func seedTranscripts(t *testing.T) string {
	t.Helper()
	file := filepath.Join(t.TempDir(), "transcripts.db")
	s := openTranscriptDB(t, file)
	defer s.Close()
	ctx := t.Context()
	if err := s.Register(ctx, []contract.Agent{{ID: "a", Name: "A"}, {ID: "b", Name: "B"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := s.CreateThread(ctx, "group", contract.CreateThreadRequest{AgentIDs: []string{"a", "b"}}); err != nil {
		t.Fatal(err)
	}
	for _, err := range []error{
		s.SaveSession(ctx, "a", "old-a.jsonl"),
		s.SaveSession(ctx, "b", "shared.jsonl"),
		s.SaveGroupSession(ctx, "group", "a", "old-group-a.jsonl"),
		s.AddCleanup(ctx, Cleanup{Kind: "draft", Target: "old-draft"}),
	} {
		if err != nil {
			t.Fatal(err)
		}
	}
	return file
}

func writeGoTranscripts(t *testing.T, file string) {
	t.Helper()
	s := openTranscriptDB(t, file)
	defer s.Close()
	ctx := t.Context()
	for _, err := range []error{
		s.SaveSession(ctx, "a", "new-a.jsonl"),
		s.SaveSession(ctx, "unregistered", "legacy.jsonl"),
		s.SaveGroupSession(ctx, "group", "a", "new-group-a.jsonl"),
		s.SaveGroupSession(ctx, "group", "b", "shared.jsonl"),
	} {
		if err != nil {
			t.Fatal(err)
		}
	}
	err := s.SaveGroupSession(ctx, "group", "missing", "rejected.jsonl")
	var sqliteErr sqlite3.Error
	if !errors.As(err, &sqliteErr) || sqliteErr.ExtendedCode != sqlite3.ErrConstraintForeignKey {
		t.Fatalf("Go did not refuse the missing group agent: %v", err)
	}
	for _, err := range []error{
		s.AddCleanup(ctx, Cleanup{"transcript", "z.jsonl"}),
		s.AddCleanup(ctx, Cleanup{"group", "z.jsonl"}),
		s.AddCleanup(ctx, Cleanup{"transcript", "a.jsonl"}),
		s.AddCleanup(ctx, Cleanup{"transcript", "z.jsonl"}),
		s.Cleaned(ctx, Cleanup{"group", "z.jsonl"}),
		s.Cleaned(ctx, Cleanup{"group", "z.jsonl"}),
	} {
		if err != nil {
			t.Fatal(err)
		}
	}
}

func readGoTranscripts(t *testing.T, file string) transcriptState {
	t.Helper()
	s := openTranscriptDB(t, file)
	defer s.Close()
	ctx := t.Context()
	direct, err := s.Session(ctx, "a")
	if err != nil {
		t.Fatal(err)
	}
	group, err := s.GroupSession(ctx, "group", "a")
	if err != nil {
		t.Fatal(err)
	}
	shared, err := s.GroupSession(ctx, "group", "b")
	if err != nil {
		t.Fatal(err)
	}
	unregistered, err := s.Session(ctx, "unregistered")
	if err != nil {
		t.Fatal(err)
	}
	_, one := s.Session(ctx, "missing")
	_, two := s.GroupSession(ctx, "group", "missing")
	if !errors.Is(one, sql.ErrNoRows) || !errors.Is(two, sql.ErrNoRows) {
		t.Fatalf("missing Go sessions: %v, %v", one, two)
	}
	paths, err := s.SavedSessions(ctx)
	if err != nil {
		t.Fatal(err)
	}
	slices.Sort(paths)
	work, err := s.Cleanups(ctx)
	if err != nil {
		t.Fatal(err)
	}
	cleanups := make([][2]string, 0, len(work))
	for _, entry := range work {
		cleanups = append(cleanups, [2]string{entry.Kind, entry.Target})
	}
	return transcriptState{
		Direct: direct, Group: group, SharedGroup: shared,
		Unregistered: unregistered, Paths: paths, Cleanups: cleanups,
	}
}

func openTranscriptDB(t *testing.T, file string) *Store {
	t.Helper()
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	return s
}

func runTranscripts(t *testing.T, probe, file, mode string) transcriptState {
	t.Helper()
	out, err := osexec.CommandContext(t.Context(), probe, mode, file).CombinedOutput()
	if err != nil {
		t.Fatalf("Rust transcript probe: %v\n%s", err, out)
	}
	var state transcriptState
	if err := json.Unmarshal(out, &state); err != nil {
		t.Fatalf("decode Rust transcript state: %v\n%s", err, out)
	}
	slices.Sort(state.Paths)
	return state
}
