//go:build verifyfixture

package fixture

import (
	"bytes"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustDBReadParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_PROBE")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_PROBE to the Rust read_fixture executable")
	}
	dir := t.TempDir()
	if err := Seed(dir); err != nil {
		t.Fatal(err)
	}
	file := filepath.Join(dir, "polymux.db")
	db, err := store.Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { db.Close() })
	tx, err := db.DB.BeginTx(t.Context(), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	silent := msg("m-trip-silent", "grp-trip", "assistant", "silent", "t-chief", "internal", Base, "")
	if err := insert(t.Context(), tx, silent); err != nil {
		t.Fatal(err)
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
	version := scalar(t, db, `PRAGMA user_version`)
	indexed := ids(t, db, `SELECT message_id FROM messages_fts WHERE messages_fts MATCH 'lighthouse' ORDER BY message_id`)
	if len(indexed) != 1 || indexed[0] != "m-fern" {
		t.Fatalf("fixture index did not contain its seeded match: %v", indexed)
	}
	want := map[string]any{"version": version, "indexed": indexed}
	for _, query := range []struct {
		key, thread string
		before      int64
		limit       int
	}{
		{"trip", "grp-trip", 0, 10},
		{"latest", "grp-trip", 0, 1},
		{"page", "grp-trip", 3, 1},
		{"empty", "grp-empty", 0, 10},
	} {
		messages, err := db.Messages(t.Context(), query.thread, query.before, query.limit)
		if err != nil {
			t.Fatal(err)
		}
		want[query.key] = messages
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	expected, err := json.Marshal(want)
	if err != nil {
		t.Fatal(err)
	}
	before, err := os.ReadFile(file)
	if err != nil {
		t.Fatal(err)
	}
	actual, err := exec.CommandContext(t.Context(), probe, file).CombinedOutput()
	if err != nil {
		t.Fatalf("Rust probe: %v\n%s", err, actual)
	}
	if !reflect.DeepEqual(readProjection(t, expected), readProjection(t, actual)) {
		t.Fatalf("Go: %s\nRust: %s", expected, actual)
	}
	after, err := os.ReadFile(file)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(before, after) {
		t.Fatal("Rust probe modified the Go database")
	}
	t.Logf("matched schema version %d, group replay, pagination, silent filtering, empty history and FTS result %s", version, indexed[0])
}

func readProjection(t *testing.T, data []byte) any {
	t.Helper()
	if !json.Valid(data) {
		t.Fatalf("invalid projection JSON: %s", data)
	}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	var value any
	if err := decoder.Decode(&value); err != nil {
		t.Fatal(err)
	}
	return value
}
