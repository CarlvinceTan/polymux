package runtime

import (
	"crypto/sha256"
	"database/sql"
	"errors"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/MichaelKinsy/PiG/durable"
	"github.com/MichaelKinsy/PiG/durable/harness"
)

func TestPreflightImportedTranscript(t *testing.T) {
	t.Parallel()
	ctx := t.Context()
	dir := t.TempDir()
	initHandbackStore(t, dir)
	messages := freshHandbackMessages()
	source := seedPreflight(t, dir, "prefix", messages[:2])
	changed := slices.Clone(messages)
	changed[0].Parts = []string{"Rust question", "Rust clock", "  Résumé 🐈\n"}
	for _, test := range []struct {
		name, source, want, wantError string
		imported                      int
		messages                      []HandbackMessage
	}{
		{"exact prefix", source, source, "", 2, messages},
		{"behind import", source, "", "shorter than the required prefix", 4, messages},
		{"reordered blocks", source, "", "history diverges", 2, changed},
		{"missing source", "durable:999", "", "missing or unsupported", 2, messages},
	} {
		t.Run(test.name, func(t *testing.T) {
			assertPreflight(t, dir, test.source, "", test.imported, test.messages, test.want, test.wantError)
		})
	}
	if err := RestoreTextTranscript(ctx, dir, source, 2, messages); err != nil {
		t.Fatal(err)
	}
	assertPreflight(t, dir, source, "", 2, messages, source, "")
	changed = slices.Clone(messages)
	changed[3].Model = "wrong model"
	assertPreflight(t, dir, source, "", 2, changed, "", "history diverges")

	rt := reopenHandback(t, dir, "")
	id, _ := parseDurablePath(source)
	conversation, err := rt.harness.Conversation(ctx, id)
	if err != nil || conversation == nil {
		t.Fatalf("reopen PiG source: %v", err)
	}
	entries := handbackEntries(t, rt, source)
	fork, err := conversation.Fork(ctx, entries[len(entries)-1].Id, harness.ConversationCreateOptions{
		Ownership: durable.ConversationOwnership{Kind: durable.ConversationOwnerless},
	})
	if err := errors.Join(err, rt.Close()); err != nil {
		t.Fatal(err)
	}
	assertPreflight(t, dir, durablePath(fork.Id()), "", 2, messages, "", "missing or unsupported")
}

func TestPreflightFreshTranscript(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	initHandbackStore(t, dir)
	messages := freshHandbackMessages()
	const journal = "fresh"
	assertPreflight(t, dir, "", journal, 0, messages, "", "")
	destination := seedPreflight(t, dir, journal, messages)
	assertPreflight(t, dir, "", journal, 0, messages, destination, "")

	changed := slices.Clone(messages)
	changed[3].Model = "wrong model"
	assertPreflight(t, dir, "", journal, 0, changed, "", "different transcript")

	extra := append(slices.Clone(messages), messages[:2]...)
	if err := RestoreTextTranscript(t.Context(), dir, destination, len(messages), extra); err != nil {
		t.Fatal(err)
	}
	assertPreflight(t, dir, "", journal, 0, messages, "", "history diverges")

	rt := reopenHandback(t, dir, "")
	if err := rt.Forget(t.Context(), destination); err != nil {
		t.Fatal(err)
	}
	if err := rt.Close(); err != nil {
		t.Fatal(err)
	}
	assertPreflight(t, dir, "", journal, 0, messages, "", "missing or unsupported")
}

func TestPreflightReadsFreshReceiptInWAL(t *testing.T) {
	t.Parallel()
	ctx := t.Context()
	dir := t.TempDir()
	initHandbackStore(t, dir)
	messages := freshHandbackMessages()
	const journal = "wal-only"
	digest, err := handbackDigest(journal, messages)
	if err != nil {
		t.Fatal(err)
	}
	opened, err := openHandback(ctx, dir, false)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := opened.Close(ctx); err != nil {
			t.Error(err)
		}
	}()
	conversation, err := opened.CreateConversation(ctx, harness.ConversationCreateOptions{
		Ownership: durable.ConversationOwnership{Kind: durable.ConversationOwnerless},
		Init: func(tx durable.Tx, id durable.ConversationId) error {
			for _, message := range messages {
				if err := appendHandback(tx, id, message, 1); err != nil {
					return err
				}
			}
			_, err := durable.TxDoc[handbackReceipt](tx, handbackReceipts, journal,
				handbackReceipt{Conversation: id, Digest: digest})
			return err
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	before := handbackFiles(t, dir)
	if wal, err := os.Stat(filepath.Join(dir, "durable.db-wal")); err != nil || wal.Size() == 0 {
		t.Fatalf("no committed WAL to read: %v", err)
	}
	if got, err := PreflightTextTranscript(ctx, dir, "", journal, 0, messages); err != nil || got != durablePath(conversation.Id()) {
		t.Fatalf("preflight missed the WAL receipt or its conversation: %q, %v", got, err)
	}
	after := handbackFiles(t, dir)
	for _, file := range []string{"durable.db", "durable.db-wal"} {
		if before[file] != after[file] {
			t.Fatalf("preflight changed %s", file)
		}
	}
}

func TestPreflightUnsettledStore(t *testing.T) {
	t.Parallel()
	for _, test := range []struct {
		name string
		add  func(durable.Tx, durable.ConversationId) (any, error)
	}{
		{"live task", func(tx durable.Tx, id durable.ConversationId) (any, error) {
			return durable.CreateTask(tx, harness.GenerationTask, harness.GenerationInput{}, durable.TaskOptions{
				ConversationId: &id,
				Ownership:      durable.TaskOwnership{Kind: durable.TaskOwnedByConversation},
			})
		}},
		{"unfinished submission", func(tx durable.Tx, id durable.ConversationId) (any, error) {
			return tx.CreateSubmission(durable.SubmissionCreate{
				ConversationId: id,
				Type:           durable.SubmissionTypeInput,
				Status:         durable.SubmissionQueued,
			})
		}},
	} {
		t.Run(test.name, func(t *testing.T) {
			t.Parallel()
			dir := t.TempDir()
			initHandbackStore(t, dir)
			messages := freshHandbackMessages()
			source := seedPreflight(t, dir, "prefix", messages[:2])
			id, _ := parseDurablePath(source)
			ctx := t.Context()
			opened, err := openHandback(ctx, dir, false)
			if err != nil {
				t.Fatal(err)
			}
			_, changeErr := opened.CreateConversation(ctx, harness.ConversationCreateOptions{
				Ownership: durable.ConversationOwnership{Kind: durable.ConversationOwnerless},
				Init: func(tx durable.Tx, _ durable.ConversationId) error {
					_, err := test.add(tx, id)
					return err
				},
			})
			if err := errors.Join(changeErr, opened.Close(ctx)); err != nil {
				t.Fatal(err)
			}
			assertPreflight(t, dir, source, "", 2, messages, "", "live tasks or unfinished")
			assertPreflight(t, dir, "", "prefix", 0, messages[:2], "", "live tasks or unfinished")
		})
	}
}

func TestPreflightUnsafeStore(t *testing.T) {
	t.Parallel()
	messages := freshHandbackMessages()
	t.Run("missing", func(t *testing.T) {
		assertPreflight(t, t.TempDir(), "", "fresh", 0, messages, "", "no such file")
	})
	t.Run("symlink", func(t *testing.T) {
		target, dir := t.TempDir(), t.TempDir()
		initHandbackStore(t, target)
		if err := os.Symlink(filepath.Join(target, "durable.db"), filepath.Join(dir, "durable.db")); err != nil {
			t.Fatal(err)
		}
		assertPreflight(t, dir, "", "fresh", 0, messages, "", "not a regular file")
	})
	t.Run("future schema", func(t *testing.T) {
		dir := t.TempDir()
		initHandbackStore(t, dir)
		location := filepath.Join(dir, "durable.db")
		db, err := sql.Open("sqlite", location)
		if err != nil {
			t.Fatal(err)
		}
		_, changeErr := db.ExecContext(t.Context(), `UPDATE durable_schema SET version = version + 1`)
		if err := errors.Join(changeErr, db.Close()); err != nil {
			t.Fatal(err)
		}
		assertPreflight(t, dir, "", "fresh", 0, messages, "", "unsupported durable.db schema version")
	})
	t.Run("uncheckpointed WAL", func(t *testing.T) {
		dir := t.TempDir()
		initHandbackStore(t, dir)
		db, err := sql.Open("sqlite", filepath.Join(dir, "durable.db"))
		if err != nil {
			t.Fatal(err)
		}
		defer func() {
			if err := db.Close(); err != nil {
				t.Error(err)
			}
		}()
		if _, err := db.ExecContext(t.Context(), `UPDATE durable_schema SET version = version + 1`); err != nil {
			t.Fatal(err)
		}
		before := handbackFiles(t, dir)
		if _, present := before["durable.db-wal"]; !present {
			t.Fatal("expected the committed schema update in WAL")
		}
		got, err := PreflightTextTranscript(t.Context(), dir, "", "fresh", 0, messages)
		if got != "" || err == nil || !strings.Contains(err.Error(), "unsupported durable.db schema version") {
			t.Fatalf("preflight did not read the committed WAL version: %q, %v", got, err)
		}
		after := handbackFiles(t, dir)
		for _, file := range []string{"durable.db", "durable.db-wal"} {
			if before[file] != after[file] {
				t.Fatalf("preflight changed %s", file)
			}
		}
	})
	t.Run("linked sidecar", func(t *testing.T) {
		dir := t.TempDir()
		initHandbackStore(t, dir)
		outside := filepath.Join(t.TempDir(), "outside")
		if err := os.WriteFile(outside, []byte("leave this alone"), 0600); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(outside, filepath.Join(dir, "durable.db-wal")); err != nil {
			t.Fatal(err)
		}
		assertPreflight(t, dir, "", "fresh", 0, messages, "", "durable.db-wal is not a regular file")
	})
}

func TestCreateTextTranscriptGuarded(t *testing.T) {
	t.Parallel()
	ctx := t.Context()
	dir := t.TempDir()
	initHandbackStore(t, dir)
	messages := freshHandbackMessages()
	const journal = "guarded"
	collision := errors.New("destination already in use")
	var candidate string
	reject := func(destination string) error {
		candidate = destination
		return collision
	}
	before := handbackFiles(t, dir)
	got, err := CreateTextTranscriptGuarded(ctx, dir, journal, messages, reject)
	id, ok := parseDurablePath(candidate)
	if got != "" || !errors.Is(err, collision) || !ok || id <= 0 || candidate != durablePath(id) {
		t.Fatalf("new guard callback saw %q; create returned %q, %v", candidate, got, err)
	}
	if after := handbackFiles(t, dir); !maps.Equal(before, after) {
		t.Fatal("rejected guard changed PiG files")
	}
	assertPreflight(t, dir, "", journal, 0, messages, "", "")
	if count := conversationCount(t, dir); count != 0 {
		t.Fatalf("rejected guard left %d conversations", count)
	}

	var allowed string
	destination, err := CreateTextTranscriptGuarded(ctx, dir, journal, messages, func(destination string) error {
		allowed = destination
		return nil
	})
	if err != nil || allowed != candidate || destination != candidate {
		t.Fatalf("allowed callback saw %q, create returned %q, %v; want %q", allowed, destination, err, candidate)
	}
	before = handbackFiles(t, dir)
	candidate = ""
	got, err = CreateTextTranscriptGuarded(ctx, dir, journal, messages, reject)
	if candidate != destination || got != "" || !errors.Is(err, collision) {
		t.Fatalf("receipt guard saw %q; retry returned %q, %v; want rejection of %q", candidate, got, err, destination)
	}
	if after := handbackFiles(t, dir); !maps.Equal(before, after) {
		t.Fatal("rejected receipt guard changed PiG files")
	}
	assertPreflight(t, dir, "", journal, 0, messages, destination, "")
}

func seedPreflight(t *testing.T, dir, journal string, messages []HandbackMessage) string {
	t.Helper()
	destination, err := CreateTextTranscript(t.Context(), dir, journal, messages)
	if err != nil {
		t.Fatal(err)
	}
	return destination
}

func assertPreflight(t *testing.T, dir, source, journal string, imported int, messages []HandbackMessage, want, wantError string) {
	t.Helper()
	before := handbackFiles(t, dir)
	got, err := PreflightTextTranscript(t.Context(), dir, source, journal, imported, messages)
	if got != want || (wantError == "" && err != nil) ||
		(wantError != "" && (err == nil || !strings.Contains(err.Error(), wantError))) {
		t.Errorf("preflight = %q, %v; want %q, error %q", got, err, want, wantError)
	}
	if after := handbackFiles(t, dir); !maps.Equal(before, after) {
		t.Errorf("preflight changed database files: before %v, after %v", before, after)
	}
}

func handbackFiles(t *testing.T, dir string) map[string][sha256.Size]byte {
	t.Helper()
	files, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	result := make(map[string][sha256.Size]byte, len(files))
	for _, file := range files {
		data, err := os.ReadFile(filepath.Join(dir, file.Name()))
		if err != nil {
			t.Fatal(err)
		}
		result[file.Name()] = sha256.Sum256(data)
	}
	return result
}
