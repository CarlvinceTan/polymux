//go:build verifyfixture

package fixture

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"reflect"
	"slices"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
	"github.com/CarlvinceTan/polymux/packages/search"
	vec "github.com/asg017/sqlite-vec-go-bindings/cgo"
	"github.com/mattn/go-sqlite3"
)

type hybridStep struct {
	Agent  string    `json:"agent"`
	Thread string    `json:"thread"`
	Query  string    `json:"query"`
	Before int64     `json:"before"`
	Limit  int       `json:"limit"`
	Vector []float32 `json:"vector"`
	Model  string    `json:"model"`
}

type hybridEmbed hybridStep

func (step hybridEmbed) Embed(_ context.Context, _ search.Input) ([]float32, string, error) {
	if step.Vector == nil {
		return nil, "", errors.New("fixture embedding unavailable")
	}
	return step.Vector, step.Model, nil
}

func TestRustHybridHistoryParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_PROBE")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_PROBE to the Rust read_fixture executable")
	}
	file := seedReadFixture(t)
	db, err := store.Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	addHybridRows(t, db)
	base := hybridStep{Agent: "t-fern", Thread: "t-fern", Query: "lighthouse½灯",
		Before: 7, Limit: 24, Vector: []float32{1, 0}, Model: "fixture@2"}
	steps := []hybridStep{base, base, base, base, base, base, base, base}
	steps[1].Vector = nil
	steps[2].Vector = []float32{1, 0, 0}
	steps[3].Model = "other@2"
	steps[4].Limit = 1
	steps[5].Agent = "t-chief"
	steps[6].Before = 2
	steps[7].Query = "½"
	wants := [][]string{
		{"m-fern", "fern-paraphrase"}, {"m-fern"}, {"m-fern"},
		{"fern-other-model", "m-fern"}, {"m-fern"}, nil,
		{"m-fern"}, nil,
	}
	expected := make([]any, 0, len(steps))
	for i, step := range steps {
		items, err := db.SearchHistory(t.Context(), step.Agent, step.Thread, step.Query, step.Before, step.Limit, hybridEmbed(step))
		if i == len(steps)-1 && err != nil {
			var sqliteErr sqlite3.Error
			if !errors.As(err, &sqliteErr) {
				t.Fatalf("empty FTS query: %v", err)
			}
			expected = append(expected, "sqlite_error")
			continue
		}
		if err != nil {
			t.Fatalf("Go hybrid step %d: %v", i, err)
		}
		var ids []string
		for _, item := range items {
			ids = append(ids, item.ID)
		}
		if !slices.Equal(ids, wants[i]) {
			t.Fatalf("Go hybrid step %d: got IDs %v, expected %v", i, ids, wants[i])
		}
		expected = append(expected, items)
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	input, err := json.Marshal(steps)
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(t.Context(), probe, file, "hybrid")
	cmd.Stdin = bytes.NewReader(input)
	actual, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("Rust hybrid probe: %v\n%s", err, actual)
	}
	want, err := json.Marshal(expected)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(readProjection(t, want), readProjection(t, actual)) {
		t.Fatalf("Go hybrid %s\nRust hybrid %s", want, actual)
	}
	t.Log("matched 8 fused history queries using stored float32 vectors: rank, marked snippets, model and cursor scope, rejected membership and dimension fallback")
}

func addHybridRows(t *testing.T, db *store.Store) {
	t.Helper()
	tx, err := db.DB.BeginTx(t.Context(), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	const model = "fixture@2"
	for _, row := range []struct {
		id, thread, role, status, text, model string
		values                                []float32
	}{
		{"m-fern", "t-fern", "", "", "", model, []float32{0, 1}},
		{"fern-paraphrase", "t-fern", "assistant", "done", "The beacon has been repaired.", model, []float32{0.9, 0.1}},
		{"fern-other-model", "t-fern", "assistant", "done", "Other embedding spaces do not match.", "other@2", []float32{1, 0}},
		{"fern-error", "t-fern", "assistant", "error", "lighthouse lighthouse", model, []float32{1, 0}},
		{"fern-system", "t-fern", "system", "done", "lighthouse lighthouse", model, []float32{1, 0}},
		{"fern-pending", "t-fern", "assistant", "pending", "lighthouse lighthouse", model, []float32{1, 0}},
		{"fern-future", "t-fern", "assistant", "done", "lighthouse lighthouse", model, []float32{1, 0}},
		{"chief-secret", "t-chief", "assistant", "done", "lighthouse lighthouse", model, []float32{1, 0}},
	} {
		if row.id != "m-fern" {
			if err := insert(t.Context(), tx, msg(row.id, row.thread, row.role, row.status, row.thread, row.text, Base, "")); err != nil {
				t.Fatal(err)
			}
			if _, err := tx.ExecContext(t.Context(), `INSERT INTO messages_fts(message_id,thread_id,body) VALUES(?,?,?)`, row.id, row.thread, row.text); err != nil {
				t.Fatal(err)
			}
		}
		blob, err := vec.SerializeFloat32(row.values)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := tx.ExecContext(t.Context(), `INSERT INTO media_vectors(message_id,thread_id,embedding,model) VALUES(?,?,?,?)`,
			row.id, row.thread, blob, row.model); err != nil {
			t.Fatal(err)
		}
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
}
