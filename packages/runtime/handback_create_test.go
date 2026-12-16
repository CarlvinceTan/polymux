package runtime

import (
	"database/sql"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/MichaelKinsy/PiG/durable"
	"github.com/MichaelKinsy/PiG/durable/harness"
)

func TestCreateTextTranscript(t *testing.T) {
	t.Parallel()
	requests := make(chan string, 1)
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		if err != nil {
			http.Error(w, "read request", http.StatusBadRequest)
			return
		}
		select {
		case requests <- string(body):
		default:
		}
		sse(w, "Go continuation", nil)
	}))
	defer provider.Close()

	ctx := t.Context()
	dir := t.TempDir()
	baseURL := provider.URL + "/v1"
	initHandbackStore(t, dir)
	const journal = "v1:47e4bfab2aa34febab684a4039048396"
	messages := freshHandbackMessages()
	source, err := CreateTextTranscript(ctx, dir, journal, messages)
	id, valid := parseDurablePath(source)
	if err != nil || !valid || id <= 0 {
		t.Fatalf("create durable conversation = %q, %v", source, err)
	}
	if retried, err := CreateTextTranscript(ctx, dir, journal, messages); err != nil || retried != source {
		t.Fatalf("retry = %q, %v; want %q", retried, err, source)
	}
	changed := slices.Clone(messages)
	changed[0].Parts = []string{"Rust question", "Rust clock", "  Résumé 🐈\n"}
	if path, err := CreateTextTranscript(ctx, dir, journal, changed); path != "" || err == nil ||
		!strings.Contains(err.Error(), "different transcript") {
		t.Fatalf("changed transcript = %q, %v", path, err)
	}
	if count := conversationCount(t, dir); count != 1 {
		t.Fatalf("expected exactly one conversation after retry and conflict, found %d", count)
	}
	checkHandbackCommit(t, dir, id, len(messages))
	if len(requests) != 0 {
		t.Fatal("handback called the model provider")
	}

	rt := reopenHandback(t, dir, baseURL)
	entries := handbackEntries(t, rt, source)
	if len(entries) != len(messages) {
		t.Fatalf("found %d reopened entries, want %d", len(entries), len(messages))
	}
	for i, entry := range entries {
		if got := readHandbackMessage(t, entry.Model[0]); !reflect.DeepEqual(got, messages[i]) {
			t.Errorf("reopened entry %d = %+v, want %+v", i, got, messages[i])
		}
	}
	session, err := rt.Open(ctx, Definition{Agent: Agent{ID: "handback"}}, source)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := session.Close(); err != nil {
			t.Error(err)
		}
	}()
	if result, err := session.Send(ctx, turn("Back in Go"), nil); err != nil || result.Text != "Go continuation" {
		t.Fatalf("continued from fresh transcript: %+v, %v", result, err)
	}
	select {
	case body := <-requests:
		for _, text := range []string{"Rust clock", "Rust question", "Rust answer", "Another reply", "Back in Go"} {
			i := strings.Index(body, text)
			if i == -1 {
				t.Fatalf("provider request omitted or reordered %q", text)
			}
			body = body[i+len(text):]
		}
	default:
		t.Fatal("model continuation made no provider request")
	}
}

func TestCreateTextTranscriptInvalidReceiptTarget(t *testing.T) {
	t.Parallel()
	for _, test := range []struct {
		name, wantError string
		change          func(t *testing.T, rt *DurableRuntime, source string)
		count           int64
	}{
		{
			name:      "missing",
			wantError: "missing or unsupported PiG source conversation",
			change: func(t *testing.T, rt *DurableRuntime, source string) {
				if err := rt.Forget(t.Context(), source); err != nil {
					t.Fatal(err)
				}
			},
			count: 0,
		},
		{
			name:      "extra turn",
			wantError: "history diverges",
			change: func(t *testing.T, rt *DurableRuntime, source string) {
				ctx := t.Context()
				id, _ := parseDurablePath(source)
				conversation, err := rt.harness.Conversation(ctx, id)
				if err != nil || conversation == nil {
					t.Fatalf("reopen created conversation: %v", err)
				}
				_, err = conversation.Commit(ctx, func(tx durable.Tx) (any, error) {
					return nil, appendHandback(tx, id, freshHandbackMessages()[0], 0)
				})
				if err != nil {
					t.Fatal(err)
				}
			},
			count: 1,
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			t.Parallel()
			ctx := t.Context()
			dir := t.TempDir()
			initHandbackStore(t, dir)
			messages := freshHandbackMessages()
			source, err := CreateTextTranscript(ctx, dir, "v1:journal", messages)
			if err != nil {
				t.Fatal(err)
			}
			rt := reopenHandback(t, dir, "")
			test.change(t, rt, source)
			if err := rt.Close(); err != nil {
				t.Fatal(err)
			}
			if path, err := CreateTextTranscript(ctx, dir, "v1:journal", messages); path != "" ||
				err == nil || !strings.Contains(err.Error(), test.wantError) {
				t.Fatalf("invalid receipt target = %q, %v; want %q", path, err, test.wantError)
			}
			if count := conversationCount(t, dir); count != test.count {
				t.Fatalf("invalid receipt retry left %d conversations, want %d", count, test.count)
			}
		})
	}
}

func TestCreateTextTranscriptRejectsUnsafeStore(t *testing.T) {
	t.Parallel()
	ctx := t.Context()
	messages := freshHandbackMessages()
	t.Run("missing", func(t *testing.T) {
		dir := t.TempDir()
		if path, err := CreateTextTranscript(ctx, dir, "v1:journal", messages); path != "" || err == nil {
			t.Fatalf("missing store = %q, %v", path, err)
		}
		if _, err := os.Lstat(filepath.Join(dir, "durable.db")); !os.IsNotExist(err) {
			t.Fatalf("create touched a missing database: %v", err)
		}
	})
	t.Run("symlink", func(t *testing.T) {
		target, dir := t.TempDir(), t.TempDir()
		initHandbackStore(t, target)
		if err := os.Symlink(filepath.Join(target, "durable.db"), filepath.Join(dir, "durable.db")); err != nil {
			t.Fatal(err)
		}
		if path, err := CreateTextTranscript(ctx, dir, "v1:journal", messages); path != "" ||
			err == nil || !strings.Contains(err.Error(), "not a regular file") {
			t.Fatalf("symlink store = %q, %v", path, err)
		}
	})
	t.Run("unsupported schema", func(t *testing.T) {
		dir := t.TempDir()
		initHandbackStore(t, dir)
		db, err := sql.Open("sqlite", filepath.Join(dir, "durable.db"))
		if err != nil {
			t.Fatal(err)
		}
		_, updateErr := db.ExecContext(ctx, `UPDATE durable_schema SET version = version + 1`)
		if err := db.Close(); updateErr != nil || err != nil {
			t.Fatal(updateErr, err)
		}
		if path, err := CreateTextTranscript(ctx, dir, "v1:journal", messages); path != "" ||
			err == nil || !strings.Contains(err.Error(), "unsupported durable.db schema version") {
			t.Fatalf("unsupported store = %q, %v", path, err)
		}
	})
	t.Run("live work", func(t *testing.T) {
		dir := t.TempDir()
		initHandbackStore(t, dir)
		opened, err := openHandback(ctx, dir, false)
		if err != nil {
			t.Fatal(err)
		}
		_, createErr := opened.CreateConversation(ctx, harness.ConversationCreateOptions{
			Ownership: durable.ConversationOwnership{Kind: durable.ConversationOwnerless},
			Init: func(tx durable.Tx, id durable.ConversationId) error {
				_, err := durable.CreateTask(tx, harness.GenerationTask, harness.GenerationInput{}, durable.TaskOptions{
					ConversationId: &id,
					Ownership:      durable.TaskOwnership{Kind: durable.TaskOwnedByConversation},
				})
				return err
			},
		})
		if err := opened.Close(ctx); createErr != nil || err != nil {
			t.Fatal(createErr, err)
		}
		if path, err := CreateTextTranscript(ctx, dir, "v1:journal", messages); path != "" ||
			err == nil || !strings.Contains(err.Error(), "live tasks") {
			t.Fatalf("store with live work = %q, %v", path, err)
		}
		if count := conversationCount(t, dir); count != 1 {
			t.Fatalf("refusal changed the conversation count: %d", count)
		}
	})
}

func checkHandbackCommit(t *testing.T, dir string, id durable.ConversationId, count int) {
	t.Helper()
	db, err := sql.Open("sqlite", filepath.Join(dir, "durable.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := db.Close(); err != nil {
			t.Error(err)
		}
	}()
	var committed int
	err = db.QueryRowContext(t.Context(), `SELECT count(*) FROM entries
		WHERE conversation_id = ? AND commit_seq = (
			SELECT r.seq FROM document_revisions r JOIN documents d ON d.id = r.document_id
			WHERE json_extract(d.record, '$.kind') = ?)`,
		int64(id), handbackReceipts.AnyDefinition().Kind).Scan(&committed)
	if err != nil || committed != count {
		t.Fatalf("entries written in the receipt's commit = %d, %v; want %d", committed, err, count)
	}
}

func freshHandbackMessages() []HandbackMessage {
	return []HandbackMessage{
		{Role: "user", Parts: []string{"Rust clock", "Rust question", "  Résumé 🐈\n"}},
		{Role: "assistant", Parts: []string{"Rust answer"}, Model: "rust-model"},
		{Role: "user", Parts: []string{"Another question"}},
		{Role: "assistant", Parts: []string{"Another reply"}, Model: "other-model"},
	}
}

func initHandbackStore(t *testing.T, dir string) {
	t.Helper()
	_, closeStore, err := NewDurableStorage(dir)
	if err != nil {
		t.Fatal(err)
	}
	if err := closeStore(); err != nil {
		t.Fatal(err)
	}
}
