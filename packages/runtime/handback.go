package runtime

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/MichaelKinsy/PiG/ai"
	"github.com/MichaelKinsy/PiG/durable"
	"github.com/MichaelKinsy/PiG/durable/harness"
	"github.com/MichaelKinsy/PiG/durable/storage/sqlite"
)

// HandbackMessage holds the ordered text blocks of one Rust transcript message.
type HandbackMessage struct {
	Role  string   `json:"role"`
	Parts []string `json:"parts"`
	Model string   `json:"model"`
}

// RestoreTextTranscript appends completed Rust turns to their original PiG conversation.
// The caller must hold the data directory's .server.lock throughout. Imported counts messages,
// not turns. A retry only appends after the exact prefix already present.
func RestoreTextTranscript(ctx context.Context, dir, source string, imported int, messages []HandbackMessage) error {
	id, err := handbackSource(source, imported, messages)
	if err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := checkHandbackStore(ctx, dir, id); err != nil {
		return fmt.Errorf("check PiG handback store: %w", err)
	}
	if err := restoreHandback(ctx, dir, id, imported, messages); err != nil {
		return fmt.Errorf("restore PiG handback: %w", err)
	}
	if err := restoreHandback(ctx, dir, id, len(messages), messages); err != nil {
		return fmt.Errorf("verify reopened PiG handback: %w", err)
	}
	return nil
}

func handbackSource(source string, imported int, messages []HandbackMessage) (durable.ConversationId, error) {
	id, ok := parseDurablePath(source)
	if !ok || id <= 0 || source != durablePath(id) {
		return 0, errors.New("invalid PiG handback source")
	}
	if imported <= 0 || imported > len(messages) || imported%2 != 0 || len(messages)%2 != 0 {
		return 0, errors.New("invalid PiG handback turn boundary")
	}
	for i, message := range messages {
		if !validHandback(message, i%2 == 0) {
			return 0, fmt.Errorf("unsupported handback message %d", i+1)
		}
	}
	return id, nil
}

func validHandback(message HandbackMessage, user bool) bool {
	if !user {
		return message.Role == "assistant" && len(message.Parts) == 1 &&
			nonblankHandback(message.Parts[0]) && nonblankHandback(message.Model)
	}
	if message.Role != "user" || message.Model != "" || len(message.Parts) == 0 {
		return false
	}
	for _, part := range message.Parts {
		if part == "" || !utf8.ValidString(part) {
			return false
		}
	}
	return true
}

func nonblankHandback(text string) bool {
	return utf8.ValidString(text) && strings.TrimFunc(text, func(r rune) bool {
		return unicode.IsSpace(r) || r == '\uFEFF'
	}) != ""
}

// A zero id checks the store before a fresh handback with no source conversation.
func checkHandbackStore(ctx context.Context, dir string, id durable.ConversationId) (err error) {
	file, err := handbackFile(dir)
	if err != nil {
		return err
	}
	location := url.URL{Scheme: "file", Path: filepath.ToSlash(file), RawQuery: "mode=ro"}
	db, err := sql.Open("sqlite", location.String())
	if err != nil {
		return err
	}
	defer func() { err = errors.Join(err, db.Close()) }()
	return checkHandbackState(ctx, db, id)
}

func handbackFile(dir string) (string, error) {
	file, err := filepath.Abs(filepath.Join(dir, "durable.db"))
	if err != nil {
		return "", err
	}
	info, err := os.Lstat(file)
	if err != nil {
		return "", err
	}
	if !info.Mode().IsRegular() {
		return "", errors.New("durable.db is not a regular file")
	}
	return file, nil
}

func checkHandbackState(ctx context.Context, db *sql.DB, id durable.ConversationId) error {
	var version int
	if err := db.QueryRowContext(ctx, `SELECT version FROM durable_schema WHERE singleton = 1`).Scan(&version); err != nil {
		return err
	}
	if version != sqlite.CurrentSqliteSchemaVersion {
		return fmt.Errorf("unsupported durable.db schema version %d", version)
	}
	// A writable harness reconciles live tasks on open even when dispatch stays paused.
	var source, live, unfinished bool
	err := db.QueryRowContext(ctx, `SELECT
		EXISTS(SELECT 1 FROM conversations WHERE id = ?1 AND owner_conversation_id IS NULL
			AND owner_task_id IS NULL AND record = json_object('id', id)),
		EXISTS(SELECT 1 FROM tasks WHERE status != 'terminal'),
		EXISTS(SELECT 1 FROM submissions WHERE conversation_id = ?1 AND status != 'done')`, int64(id)).
		Scan(&source, &live, &unfinished)
	if err != nil {
		return err
	}
	if id != 0 && !source {
		return errors.New("missing or unsupported PiG source conversation")
	}
	if live || unfinished {
		return errors.New("PiG store has live tasks or unfinished source submissions")
	}
	return nil
}

func restoreHandback(ctx context.Context, dir string, id durable.ConversationId, required int, messages []HandbackMessage) (err error) {
	storage, closeStorage, err := NewDurableStorage(dir)
	if err != nil {
		return err
	}
	opened, err := harness.OpenHarness(ctx, storage, harness.HarnessOptions{Registry: harness.CreateRegistry()})
	if err != nil {
		return errors.Join(err, closeStorage())
	}
	defer func() { err = errors.Join(err, opened.Close(context.WithoutCancel(ctx))) }()
	conversation, prefix, err := restorePrefix(ctx, opened, id, required, messages)
	if err != nil {
		return err
	}
	if prefix == len(messages) {
		return nil
	}
	timestamp := time.Now().UnixMilli()
	_, err = conversation.Commit(ctx, func(tx durable.Tx) (any, error) {
		for _, message := range messages[prefix:] {
			if err := ctx.Err(); err != nil {
				return nil, err
			}
			if err := appendHandback(tx, id, message, timestamp); err != nil {
				return nil, err
			}
		}
		return nil, nil
	})
	return err
}

func restorePrefix(
	ctx context.Context,
	opened harness.Harness,
	id durable.ConversationId,
	required int,
	messages []HandbackMessage,
) (harness.Conversation, int, error) {
	conversation, err := opened.Conversation(ctx, id)
	if err != nil {
		return nil, 0, err
	}
	if conversation == nil {
		return nil, 0, errors.New("PiG source conversation is missing")
	}
	view, err := conversation.Context(ctx, nil)
	if err != nil {
		return nil, 0, err
	}
	prefix, err := handbackPrefix(view, messages)
	if err != nil {
		return nil, 0, err
	}
	if prefix < required || prefix%2 != 0 {
		return nil, 0, errors.New("PiG history is shorter than the required prefix or ends mid-turn")
	}
	return conversation, prefix, nil
}

func handbackPrefix(view durable.ContextView, messages []HandbackMessage) (int, error) {
	if view.Head != nil {
		return 0, errors.New("PiG history has a reset or compaction")
	}
	entryCount := 0
	for _, entry := range view.Entries {
		if entry.Head != nil || len(entry.Edits) != 0 || len(entry.Model) != 1 {
			return 0, errors.New("unsupported PiG history entry")
		}
		message := entry.Model[0]
		switch message.(type) {
		case ai.SystemMessage:
			if entry.Kind == durable.SystemEntry.Kind {
				continue
			}
		case ai.UserMessage:
			if entry.Kind == durable.UserEntry.Kind {
				entryCount++
				continue
			}
		case ai.AssistantMessage:
			if entry.Kind == durable.AssistantEntry.Kind {
				entryCount++
				continue
			}
		}
		return 0, fmt.Errorf("unsupported PiG history entry kind %q", entry.Kind)
	}

	prefix := 0
	for _, message := range view.Messages {
		if _, ok := message.(ai.SystemMessage); ok {
			continue // PiG retains its own system messages.
		}
		if prefix == len(messages) || !matchesHandback(message, messages[prefix]) {
			return 0, fmt.Errorf("PiG history diverges at message %d", prefix+1)
		}
		prefix++
	}
	if prefix != entryCount {
		return 0, errors.New("PiG history contains a message hidden from model context")
	}
	return prefix, nil
}

func matchesHandback(message ai.Message, expected HandbackMessage) bool {
	switch message := message.(type) {
	case ai.UserMessage:
		content, blocks := message.Content.(ai.UserContentBlocks)
		if expected.Role != "user" || !blocks || len(content) != len(expected.Parts) {
			return false
		}
		for i, block := range content {
			text, ok := block.(ai.TextContent)
			if !ok || text.TextSignature != "" || text.Text != expected.Parts[i] {
				return false
			}
		}
		return true
	case ai.AssistantMessage:
		if expected.Role != "assistant" || expected.Model != message.Model ||
			message.API != ai.APIOpenAICompletions || message.StopReason != ai.StopReasonStop ||
			message.Deferred != nil || message.ErrorMessage != "" ||
			(message.EndTurn != nil && !*message.EndTurn) ||
			len(message.Content) != 1 {
			return false
		}
		text, ok := message.Content[0].(ai.TextContent)
		return ok && text.TextSignature == "" && text.Text == expected.Parts[0]
	default:
		return false
	}
}

func appendHandback(tx durable.Tx, id durable.ConversationId, message HandbackMessage, timestamp int64) error {
	if message.Role == "user" {
		blocks := make(ai.UserContentBlocks, len(message.Parts))
		for i, part := range message.Parts {
			blocks[i] = ai.TextContent{Text: part}
		}
		_, err := durable.TxAppendEntry(tx, durable.UserEntry, id, durable.TypedEntryDraft[durable.Never]{
			Model: []ai.Message{ai.UserMessage{Content: blocks, Timestamp: timestamp}},
		})
		return err
	}
	_, err := durable.TxAppendEntry(tx, durable.AssistantEntry, id, durable.TypedEntryDraft[durable.Never]{
		Model: []ai.Message{ai.AssistantMessage{
			Content:    []ai.AssistantContentBlock{ai.TextContent{Text: message.Parts[0]}},
			API:        ai.APIOpenAICompletions,
			Provider:   DurableProvider,
			Model:      message.Model,
			StopReason: ai.StopReasonStop,
			Timestamp:  timestamp,
		}},
	})
	return err
}
