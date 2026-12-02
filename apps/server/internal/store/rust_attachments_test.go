package store

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"math/rand/v2"
	"os"
	osexec "os/exec"
	"path/filepath"
	"reflect"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

type attachmentOp struct {
	Record contract.Attachment `json:"record"`
	Path   *string             `json:"path"`
}

func TestRustAttachmentParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_ATTACHMENTS")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_ATTACHMENTS to the Rust attachment_fixture executable")
	}
	goFile, rustFile := seedAttachments(t), seedAttachments(t)
	updates := attachmentOps()
	writeGoAttachments(t, goFile, updates)
	expected := readGoAttachments(t, goFile)
	if expected[0][0] != "original-path" {
		t.Fatal("Go fixture did not exercise immutable attachment paths")
	}
	for _, got := range [][][2]string{
		runAttachments(t, probe, rustFile, "write", updates),
		runAttachments(t, probe, goFile, "read", nil),
		readGoAttachments(t, rustFile),
	} {
		if !reflect.DeepEqual(expected, got) {
			t.Fatalf("Go metadata %q\ncross-language metadata %q", expected, got)
		}
	}
	goRows := rawAttachments(t, goFile)
	rustRows := rawAttachments(t, rustFile)
	if len(goRows) != len(rustRows) {
		t.Fatalf("stored row counts Go %d, Rust %d", len(goRows), len(rustRows))
	}
	for i, want := range goRows {
		if rustRows[i] != want {
			t.Fatalf("stored row %d: Go %q, Rust %q", i, want, rustRows[i])
		}
	}
	t.Logf("matched exact stored JSON and paths for %d attachment rows, including numeric boundaries and both reopen directions", len(goRows))
}

func seedAttachments(t *testing.T) string {
	t.Helper()
	file := filepath.Join(t.TempDir(), "attachments.db")
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.SaveAttachment(t.Context(), contract.Attachment{ID: "card", Name: "Old"}, "original-path"); err != nil {
		t.Fatal(err)
	}
	legacy := `{ "ID":"legacy","name":"retained","name":null,"size":8,"ſIZE":-0,"width":1,"WIDTH":null,"thumbnailURL":"old","THUMBNAILurl":null,"future":[1] }`
	if _, err := s.DB.ExecContext(t.Context(), `
INSERT INTO attachments VALUES('legacy',?,'legacy-path'),('empty','null','empty-path'),('bad','{"size":"8"}','bad-path');`, legacy); err != nil {
		t.Fatal(err)
	}
	return file
}

func attachmentOps() []attachmentOp {
	card := contract.Attachment{
		ID: "card", Kind: "image", Name: "雪<&>\u2028", MimeType: "image/png", Size: 9007199254740993,
		URL: "/attachments/card/content", ThumbnailURL: new(""), ExtractedText: new(""),
		IndexingState: "pending", Width: new(320.0), Height: new(math.Copysign(0, -1)),
	}
	updated := card
	updated.IndexingState = "ready"
	updated.ExtractedText = new("✨")
	ops := []attachmentOp{
		{Record: card, Path: new("ignored-path")},
		{Record: updated},
		{Record: updated},
	}
	values := []float64{
		math.SmallestNonzeroFloat64, math.MaxFloat64, 1e-6, 1e21, math.Nextafter(1e-6, 0),
		math.Nextafter(1e21, 0), math.Copysign(0, -1), 1.25, 0, 1.2e20, -2.5e-7,
	}
	random := rand.New(rand.NewPCG(42, 43))
	for range 256 {
		n := math.Float64frombits(random.Uint64())
		if !math.IsInf(n, 0) && !math.IsNaN(n) {
			values = append(values, n)
		}
	}
	for i, n := range values {
		card.ID = fmt.Sprintf("dimension-%03d", i)
		card.Width = new(n)
		ops = append(ops, attachmentOp{Record: card, Path: new("dimension-path")})
	}
	return ops
}

func writeGoAttachments(t *testing.T, file string, ops []attachmentOp) {
	t.Helper()
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	for _, op := range ops {
		var err error
		if op.Path != nil {
			err = s.SaveAttachment(t.Context(), op.Record, *op.Path)
		} else {
			err = s.UpdateAttachment(t.Context(), op.Record)
		}
		if err != nil {
			t.Fatal(err)
		}
	}
	missing := contract.Attachment{ID: "missing"}
	if err := s.UpdateAttachment(t.Context(), missing); !errors.Is(err, sql.ErrNoRows) {
		t.Fatalf("Go missing update: %v", err)
	}
	missing.Width = new(math.Inf(1))
	if err := s.SaveAttachment(t.Context(), missing, "not-written"); err == nil {
		t.Fatal("Go accepted a nonfinite dimension")
	}
	missing.ID = "card"
	if err := s.UpdateAttachment(t.Context(), missing); err == nil {
		t.Fatal("Go accepted a nonfinite update")
	}
}

func readGoAttachments(t *testing.T, file string) [][2]string {
	t.Helper()
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if _, _, err := s.Attachment(t.Context(), "missing"); !errors.Is(err, sql.ErrNoRows) {
		t.Fatalf("Go missing read: %v", err)
	}
	var invalid *json.UnmarshalTypeError
	if _, _, err := s.Attachment(t.Context(), "bad"); !errors.As(err, &invalid) {
		t.Fatalf("Go accepted a string size: %v", err)
	}
	var out [][2]string
	for _, id := range []string{"card", "legacy", "empty"} {
		value, path, err := s.Attachment(t.Context(), id)
		if err != nil {
			t.Fatal(err)
		}
		encoded, err := json.Marshal(value)
		if err != nil {
			t.Fatal(err)
		}
		out = append(out, [2]string{path, string(encoded)})
	}
	return out
}

func runAttachments(t *testing.T, probe, file, mode string, ops []attachmentOp) [][2]string {
	t.Helper()
	input, err := json.Marshal(ops)
	if err != nil {
		t.Fatal(err)
	}
	cmd := osexec.CommandContext(t.Context(), probe, mode, file)
	cmd.Stdin = bytes.NewReader(input)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("Rust attachment probe: %v\n%s", err, out)
	}
	var state [][2]string
	if err := json.Unmarshal(out, &state); err != nil {
		t.Fatalf("decode Rust attachment state: %v\n%s", err, out)
	}
	return state
}

func rawAttachments(t *testing.T, file string) [][3]string {
	t.Helper()
	db := openRaw(t, file, "ro")
	defer db.Close()
	rows, err := db.QueryContext(t.Context(), `SELECT id,path,data FROM attachments ORDER BY id`)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var state [][3]string
	for rows.Next() {
		var row [3]string
		if err := rows.Scan(&row[0], &row[1], &row[2]); err != nil {
			t.Fatal(err)
		}
		state = append(state, row)
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return state
}
