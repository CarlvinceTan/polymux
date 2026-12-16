package runtime

import (
	"context"
	"encoding/base64"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/MichaelKinsy/PiG/ai"
	"github.com/MichaelKinsy/PiG/durable"
	"github.com/MichaelKinsy/PiG/durable/harness"
)

func TestHandbackImportedPNG(t *testing.T) {
	t.Parallel()
	const png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+XnVEAAAAASUVORK5CYII="
	index := 1
	image := HandbackMessage{Role: "user", Parts: []string{"before", "after"}, PNG: &HandbackPNG{Index: &index, Data: png}}
	answer := HandbackMessage{Role: "assistant", Parts: []string{"answer"}, Model: "model"}
	stored := ai.UserMessage{Content: ai.UserContentBlocks{
		ai.TextContent{Text: "before"},
		ai.ImageContent{MimeType: "image/png", Data: png},
		ai.TextContent{Text: "after"},
	}}
	if _, err := handbackSource("durable:1", 2, []HandbackMessage{image, answer}); err != nil ||
		!matchesHandback(stored, image) {
		t.Fatalf("original imported PNG was refused: %v", err)
	}
	other := image
	zero := 0
	other.PNG = &HandbackPNG{Index: &zero, Data: png}
	if matchesHandback(stored, other) {
		t.Fatal("accepted an image in a different slot")
	}
	if matchesHandback(stored, HandbackMessage{Role: "user", Parts: image.Parts, PNG: &HandbackPNG{Data: png}}) {
		t.Fatal("accepted an image without a slot")
	}
	encoded, err := base64.StdEncoding.DecodeString(png)
	if err != nil {
		t.Fatal(err)
	}
	encoded[len(encoded)-1] ^= 1
	other.PNG = &HandbackPNG{Index: &index, Data: base64.StdEncoding.EncodeToString(encoded)}
	if matchesHandback(stored, other) {
		t.Fatal("accepted changed original PNG bytes")
	}
	only := HandbackMessage{Role: "user", PNG: &HandbackPNG{Index: &zero, Data: png}}
	if _, err := handbackSource("durable:1", 2, []HandbackMessage{only, answer}); err != nil ||
		!matchesHandback(ai.UserMessage{Content: ai.UserContentBlocks{ai.ImageContent{MimeType: "image/png", Data: png}}}, only) {
		t.Fatalf("image-only imported user message was refused: %v", err)
	}
	text := HandbackMessage{Role: "user", Parts: []string{"before"}}
	for _, tc := range []struct {
		name     string
		imported int
		history  []HandbackMessage
	}{
		{"duplicate", 4, []HandbackMessage{image, answer, image, answer}},
		{"suffix", 2, []HandbackMessage{text, answer, image, answer}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := handbackSource("durable:1", tc.imported, tc.history); err == nil {
				t.Fatal("accepted PNG outside the single imported image slot")
			}
		})
	}
	if validHandback(only, true) {
		t.Fatal("accepted PNG in a fresh Rust transcript")
	}
}

func TestRestoreTextTranscript(t *testing.T) {
	t.Parallel()
	requests := make(chan string, 4)
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		if err != nil {
			http.Error(w, "read request", http.StatusBadRequest)
			return
		}
		requests <- string(body)
		sse(w, "Go answer", nil)
	}))
	defer provider.Close()
	baseURL := provider.URL + "/v1"
	rt, dir := sqliteDurable(t, baseURL, Client{})
	source, imported := seedHandback(t, rt)
	before := handbackEntries(t, rt, source)
	if err := rt.Close(); err != nil {
		t.Fatal(err)
	}
	<-requests

	messages := append(slices.Clone(imported),
		HandbackMessage{Role: "user", Parts: []string{"Rust clock", "Rust question", "  Résumé 🐈\n", " "}},
		HandbackMessage{Role: "assistant", Parts: []string{"Rust answer"}, Model: "rust-model"},
		HandbackMessage{Role: "user", Parts: []string{"Rust clock 2", "Another question"}},
		HandbackMessage{Role: "assistant", Parts: []string{"Another reply"}, Model: "other-model"},
	)
	ctx := t.Context()
	if err := RestoreTextTranscript(ctx, dir, source, 4, messages); err == nil {
		t.Fatal("restored into a history shorter than the imported boundary")
	}
	changedModel := slices.Clone(messages)
	changedModel[1].Model = "different-model"
	if err := RestoreTextTranscript(ctx, dir, source, len(imported), changedModel); err == nil {
		t.Fatal("accepted a changed assistant model in the imported prefix")
	}
	splitAssistant := slices.Clone(messages)
	splitAssistant[3].Parts = []string{"Rust", " answer"}
	if err := RestoreTextTranscript(ctx, dir, source, len(imported), splitAssistant); err == nil {
		t.Fatal("accepted a split assistant message")
	}
	// Stage one pair to exercise retry from an exact prefix beyond the import boundary.
	if err := RestoreTextTranscript(ctx, dir, source, len(imported), messages[:4]); err != nil {
		t.Fatal(err)
	}
	diverged := slices.Clone(messages)
	diverged[2].Parts = []string{"Rust question", "Rust clock", "  Résumé 🐈\n", " "}
	if err := RestoreTextTranscript(ctx, dir, source, len(imported), diverged); err == nil {
		t.Fatal("accepted a reordered user block in the already restored prefix")
	}
	for range 2 {
		if err := RestoreTextTranscript(ctx, dir, source, len(imported), messages); err != nil {
			t.Fatal(err)
		}
	}
	if len(requests) != 0 {
		t.Fatal("handback called the provider")
	}
	reopened := reopenHandback(t, dir, baseURL)
	entries := handbackEntries(t, reopened, source)
	if len(entries) != len(before)+4 || !reflect.DeepEqual(entries[:len(before)], before) {
		t.Fatalf("entries after retry changed the original history or duplicated the suffix: %v", entries)
	}
	for i, entry := range entries[len(before):] {
		want := messages[len(imported)+i]
		if got := readHandbackMessage(t, entry.Model[0]); !reflect.DeepEqual(got, want) {
			t.Fatalf("restored entry %d = %+v, want %+v", i, got, want)
		}
		if entry.ByTaskId != nil {
			t.Fatalf("restored entry %d came from a task", i)
		}
	}
	session, err := reopened.Open(ctx, Definition{Agent: Agent{ID: "handback"}}, source)
	if err != nil {
		t.Fatal(err)
	}
	defer session.Close()
	if result, err := session.Send(ctx, turn("Back in Go"), nil); err != nil || result.Text != "Go answer" {
		t.Fatalf("continued from restored conversation: %+v, %v", result, err)
	}
	body := <-requests
	for _, text := range []string{"Rust clock", "Rust question", "Rust answer", "Another reply", "Back in Go"} {
		if !strings.Contains(body, text) {
			t.Errorf("provider request omitted %q", text)
		}
	}
}

func TestRestoreTextTranscriptRejectsUnsafeHistory(t *testing.T) {
	t.Parallel()
	tests := []struct {
		name  string
		draft durable.EntryDraft
	}{
		{
			name: "image",
			draft: durable.EntryDraft{Kind: durable.UserEntry.Kind, Model: []ai.Message{ai.UserMessage{
				Content: ai.UserContentBlocks{ai.ImageContent{MimeType: "image/png", Data: "YQ=="}},
			}}},
		},
		{
			name: "pending turn",
			draft: durable.EntryDraft{Kind: durable.UserEntry.Kind, Model: []ai.Message{ai.UserMessage{
				Content: ai.UserContentBlocks{ai.TextContent{Text: "Rust message"}},
			}}},
		},
		{
			name: "tool result",
			draft: durable.EntryDraft{Kind: durable.ToolResultEntry.Kind, Model: []ai.Message{ai.ToolResultMessage{
				ToolCallID: "call", ToolName: "probe", Content: []ai.ToolResultMessageContent{ai.TextContent{Text: "result"}},
			}}},
		},
		{
			name:  "reset",
			draft: durable.EntryDraft{Kind: durable.ResetEntry.Kind, HeadSelf: true},
		},
	}
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		sse(w, "Go answer", nil)
	}))
	defer provider.Close()
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			rt, dir := sqliteDurable(t, provider.URL+"/v1", Client{})
			source, imported := seedHandback(t, rt)
			id, _ := parseDurablePath(source)
			conversation, err := rt.harness.Conversation(t.Context(), id)
			if err != nil {
				t.Fatal(err)
			}
			if _, err := conversation.Commit(t.Context(), func(tx durable.Tx) (any, error) {
				return tx.AppendEntry(id, test.draft)
			}); err != nil {
				t.Fatal(err)
			}
			before := handbackEntries(t, rt, source)
			if err := rt.Close(); err != nil {
				t.Fatal(err)
			}
			messages := append(imported,
				HandbackMessage{Role: "user", Parts: []string{"Rust message"}},
				HandbackMessage{Role: "assistant", Parts: []string{"Rust answer"}, Model: "rust-model"},
			)
			if err := RestoreTextTranscript(t.Context(), dir, source, len(imported), messages); err == nil {
				t.Fatal("accepted unsupported PiG history")
			}
			reopened := reopenHandback(t, dir, provider.URL+"/v1")
			if after := handbackEntries(t, reopened, source); !reflect.DeepEqual(before, after) {
				t.Fatalf("rejected restore changed entries: %v", after)
			}
		})
	}
}

func TestRestoreTextTranscriptRejectsLiveStore(t *testing.T) {
	t.Parallel()
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		sse(w, "Go answer", nil)
	}))
	defer provider.Close()
	rt, dir := sqliteDurable(t, provider.URL+"/v1", Client{})
	source, messages := seedHandback(t, rt)
	if err := rt.Close(); err != nil {
		t.Fatal(err)
	}
	ctx := t.Context()
	storage, release, err := NewDurableStorage(dir)
	if err != nil {
		t.Fatal(err)
	}
	bare, err := harness.OpenHarness(ctx, storage, harness.HarnessOptions{Registry: harness.CreateRegistry()})
	if err != nil {
		t.Fatal(err, release())
	}
	t.Cleanup(func() {
		if err := bare.Close(context.WithoutCancel(ctx)); err != nil {
			t.Error(err)
		}
	})
	other, err := bare.CreateConversation(ctx, harness.ConversationCreateOptions{
		Ownership: durable.ConversationOwnership{Kind: durable.ConversationOwnerless},
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := other.Commit(ctx, func(tx durable.Tx) (any, error) {
		return durable.CreateTask(tx, harness.GenerationTask, harness.GenerationInput{}, durable.TaskOptions{
			Ownership: durable.TaskOwnership{Kind: durable.TaskOwnedByConversation},
		})
	}); err != nil {
		t.Fatal(err)
	}
	if err := bare.Close(ctx); err != nil {
		t.Fatal(err)
	}
	if err := RestoreTextTranscript(ctx, dir, source, len(messages), messages); err == nil ||
		!strings.Contains(err.Error(), "live tasks") {
		t.Fatalf("restore with a live task in another conversation: %v", err)
	}
}

func TestRestoreTextTranscriptMissingSource(t *testing.T) {
	t.Parallel()
	messages := []HandbackMessage{
		{Role: "user", Parts: []string{"Go message"}},
		{Role: "assistant", Parts: []string{"Go answer"}, Model: "test-model"},
	}
	dir := t.TempDir()
	if err := RestoreTextTranscript(t.Context(), dir, "durable:1", 2, messages); err == nil {
		t.Fatal("accepted a missing database")
	}
	if _, err := os.Stat(filepath.Join(dir, "durable.db")); !os.IsNotExist(err) {
		t.Fatalf("restore created a database or stat failed: %v", err)
	}
	rt := reopenHandback(t, dir, "")
	if err := rt.Close(); err != nil {
		t.Fatal(err)
	}
	for _, source := range []string{"durable:99", "durable:01", "durable:+1", "durable:-1", "octet:1"} {
		if err := RestoreTextTranscript(t.Context(), dir, source, 2, messages); err == nil {
			t.Errorf("accepted source %q", source)
		}
	}
	if got := conversationCount(t, dir); got != 0 {
		t.Errorf("restore created %d conversations", got)
	}
}

func seedHandback(t *testing.T, rt *DurableRuntime) (string, []HandbackMessage) {
	t.Helper()
	session, err := rt.Open(t.Context(), Definition{Agent: Agent{ID: "handback"}}, "")
	if err != nil {
		t.Fatal(err)
	}
	source := session.Path()
	if result, err := session.Send(t.Context(), turn("Go question"), nil); err != nil || result.Text != "Go answer" {
		t.Fatalf("seed Go turn: %+v, %v", result, err)
	}
	if err := session.Close(); err != nil {
		t.Fatal(err)
	}
	var messages []HandbackMessage
	for _, entry := range handbackEntries(t, rt, source) {
		if entry.Kind == durable.UserEntry.Kind || entry.Kind == durable.AssistantEntry.Kind {
			messages = append(messages, readHandbackMessage(t, entry.Model[0]))
		}
	}
	if len(messages) != 2 || len(messages[0].Parts) != 2 || messages[0].Parts[1] != "Go question" {
		t.Fatalf("unexpected seeded Go transcript: %+v", messages)
	}
	return source, messages
}

func reopenHandback(t *testing.T, dir, baseURL string) *DurableRuntime {
	t.Helper()
	storage, release, err := NewDurableStorage(dir)
	if err != nil {
		t.Fatal(err)
	}
	rt, err := NewDurable(t.Context(), dir, baseURL, "test-model", "test-key", Client{}, storage)
	if err != nil {
		t.Fatal(err, release())
	}
	t.Cleanup(func() {
		if err := rt.Close(); err != nil {
			t.Error(err)
		}
	})
	return rt
}

func handbackEntries(t *testing.T, rt *DurableRuntime, source string) []durable.EntryRecord {
	t.Helper()
	id, _ := parseDurablePath(source)
	conversation, err := rt.harness.Conversation(t.Context(), id)
	if err != nil || conversation == nil {
		t.Fatalf("open original conversation %s: %v", source, err)
	}
	page, err := conversation.Entries(t.Context(), durable.EntryQuery{Order: new(durable.ScanAscending)}, 100, nil)
	if err != nil || page.Next != nil {
		t.Fatalf("read original conversation %s: %v", source, err)
	}
	return page.Items
}

func readHandbackMessage(t *testing.T, message ai.Message) HandbackMessage {
	t.Helper()
	switch message := message.(type) {
	case ai.UserMessage:
		parts := []string{}
		for _, block := range message.Content.(ai.UserContentBlocks) {
			parts = append(parts, block.(ai.TextContent).Text)
		}
		return HandbackMessage{Role: "user", Parts: parts}
	case ai.AssistantMessage:
		parts := []string{}
		for _, block := range message.Content {
			parts = append(parts, block.(ai.TextContent).Text)
		}
		return HandbackMessage{Role: "assistant", Parts: parts, Model: message.Model}
	default:
		t.Fatalf("unexpected message type %T", message)
		return HandbackMessage{}
	}
}
