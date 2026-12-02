//go:build verifyfixture

package fixture

import (
	"bytes"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"reflect"
	"strings"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
	"github.com/mattn/go-sqlite3"
)

func TestRustHistoryParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_PROBE")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_PROBE to the Rust read_fixture executable")
	}
	file := seedReadFixture(t)
	db, err := store.Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	addHistoryRows(t, db)
	match := `"lighthouse"`
	steps := []struct {
		agent, thread, term string
		before              int64
		limit               int
		count               int
	}{
		{"t-fern", "t-fern", match, 0, 24, 2},
		{"t-fern", "t-fern", match, 2, 24, 1},
		{"t-fern", "t-fern", "", 0, 1, 1},
		{"t-fern", "t-fern", "", 2, 0, 1},
		{"t-fern", "t-chief", match, 0, 24, 0},
		{"t-chief", "t-fern", "", 0, 24, 0},
		{"t-nova", "grp-empty", "", 0, 24, 0},
		{"t-chief", "t-long", "", 0, 25, 24},
		{"t-aria", "t-long", "", 499, -10, 24},
		{"t-fern", "t-fern", `"`, 0, 24, -1},
	}
	var plan [][5]any
	var expected [][2]any
	for i, step := range steps {
		plan = append(plan, [5]any{step.agent, step.thread, step.term, step.before, step.limit})
		member, err := db.Member(t.Context(), step.agent, step.thread)
		if err != nil {
			t.Fatal(err)
		}
		items, err := db.History(t.Context(), step.agent, step.thread, step.term, step.before, step.limit)
		if step.count < 0 {
			var invalid sqlite3.Error
			if !errors.As(err, &invalid) {
				t.Fatalf("step %d: malformed FTS query: %v", i, err)
			}
			expected = append(expected, [2]any{member, "sqlite_error"})
			continue
		}
		if err != nil || len(items) != step.count {
			t.Fatalf("step %d: got %d results, want %d: %v", i, len(items), step.count, err)
		}
		if i == 0 && (items[0].ID != "fern-new" || items[1].ID != "m-fern" ||
			!strings.Contains(items[0].Snippet, "\x01lighthouse\x02")) {
			t.Fatalf("FTS fixture missed tie order or snippet markers: %+v", items)
		}
		expected = append(expected, [2]any{member, items})
	}
	checkRustHistory(t, probe, file, plan, expected)

	if _, err := db.DB.ExecContext(t.Context(), `DELETE FROM thread_members WHERE agent_id='t-fern' AND thread_id='t-fern'`); err != nil {
		t.Fatal(err)
	}
	expected = nil
	for _, query := range []string{match, ""} {
		member, err := db.Member(t.Context(), "t-fern", "t-fern")
		if err != nil || member {
			t.Fatalf("Go member after revocation: %v, %v", member, err)
		}
		limit := 24
		if query == "" {
			limit = 1
		}
		items, err := db.History(t.Context(), "t-fern", "t-fern", query, 0, limit)
		if err != nil || len(items) != 0 {
			t.Fatalf("Go history after revocation: %v, %v", items, err)
		}
		expected = append(expected, [2]any{member, items})
	}
	checkRustHistory(t, probe, file, [][5]any{plan[0], plan[2]}, expected)
	t.Log("matched 12 history queries: marked FTS snippets, cursor bounds, status and role filtering, and membership revocation")
}

func addHistoryRows(t *testing.T, db *store.Store) {
	t.Helper()
	tx, err := db.DB.BeginTx(t.Context(), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	for _, row := range []struct{ id, thread, role, status string }{
		{"fern-new", "t-fern", "assistant", "done"},
		{"fern-pending", "t-fern", "assistant", "pending"},
		{"fern-streaming", "t-fern", "assistant", "streaming"},
		{"fern-error", "t-fern", "assistant", "error"},
		{"fern-silent", "t-fern", "assistant", "silent"},
		{"fern-system", "t-fern", "system", "done"},
		{"chief-private", "t-chief", "assistant", "done"},
	} {
		if err := insert(t.Context(), tx, msg(row.id, row.thread, row.role, row.status, row.thread, phrase, Base, "")); err != nil {
			t.Fatal(err)
		}
		if _, err := tx.ExecContext(t.Context(), `INSERT INTO messages_fts(message_id,thread_id,body) VALUES(?,?,?)`, row.id, row.thread, phrase); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := tx.ExecContext(t.Context(), `INSERT INTO messages_fts(message_id,thread_id,body) VALUES('fern-new','t-chief',?)`, phrase); err != nil {
		t.Fatal(err)
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
}

func checkRustHistory(t *testing.T, probe, file string, plan [][5]any, expected [][2]any) {
	t.Helper()
	input, err := json.Marshal(plan)
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(t.Context(), probe, file, "history")
	cmd.Stdin = bytes.NewReader(input)
	actual, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("Rust history probe: %v\n%s", err, actual)
	}
	want, err := json.Marshal(expected)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(readProjection(t, want), readProjection(t, actual)) {
		t.Fatalf("Go history %s; Rust history %s", want, actual)
	}
}
