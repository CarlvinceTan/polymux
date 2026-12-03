package runtime

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	"github.com/MichaelKinsy/PiG/durable"
	"github.com/MichaelKinsy/PiG/durable/harness"
)

type handbackReceipt struct {
	Conversation durable.ConversationId `json:"conversation"`
	Digest       string                 `json:"digest"`
}

var handbackReceipts = durable.DefineDocFamily(durable.DocFamilyDefinition[handbackReceipt, handbackReceipt]{
	Kind:              "polymux.rust-handback",
	Version:           1,
	Family:            true,
	DocumentSemantics: durable.DocumentSemantics{Scope: durable.ScopeSession},
	Initial:           func(receipt handbackReceipt) handbackReceipt { return receipt },
	CheckpointWhen:    func(handbackReceipt, []durable.Op, durable.CheckpointInfo) bool { return false },
})

// CreateTextTranscript saves complete Rust text turns as a new ownerless PiG conversation
// in an existing store and returns its durable path. The caller must hold the data
// directory's .server.lock exclusively throughout. Journal identifies one Rust session
// and must stay the same across retries, even if the transcript changes. A retry only
// succeeds when the saved transcript exactly matches the supplied messages.
func CreateTextTranscript(ctx context.Context, dir, journal string, messages []HandbackMessage) (string, error) {
	return CreateTextTranscriptGuarded(ctx, dir, journal, messages, nil)
}

// CreateTextTranscriptGuarded checks a canonical PiG destination before using it.
// A non-nil guard runs before a new conversation is committed and on receipt-backed retries.
// The caller must hold the same exclusive lock as for CreateTextTranscript.
func CreateTextTranscriptGuarded(
	ctx context.Context,
	dir, journal string,
	messages []HandbackMessage,
	guard func(destination string) error,
) (string, error) {
	digest, err := handbackDigest(journal, messages)
	if err != nil {
		return "", err
	}
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if err := checkHandbackStore(ctx, dir, 0); err != nil {
		return "", fmt.Errorf("check PiG handback store: %w", err)
	}
	id, err := saveHandback(ctx, dir, journal, digest, messages, guard)
	if err != nil {
		return "", fmt.Errorf("save PiG handback: %w", err)
	}
	receipt := handbackReceipt{Conversation: id, Digest: digest}
	if err := verifyHandback(ctx, dir, journal, receipt, messages); err != nil {
		return "", fmt.Errorf("verify reopened PiG handback: %w", err)
	}
	return durablePath(id), nil
}

func handbackDigest(journal string, messages []HandbackMessage) (string, error) {
	if !nonblankHandback(journal) {
		return "", errors.New("missing or invalid Rust handback journal identity")
	}
	if len(messages) == 0 || len(messages)%2 != 0 {
		return "", errors.New("invalid PiG handback turn boundary")
	}
	for i, message := range messages {
		if !validHandback(message, i%2 == 0) {
			return "", fmt.Errorf("unsupported handback message %d", i+1)
		}
	}
	encoded, err := json.Marshal(messages)
	if err != nil {
		return "", fmt.Errorf("encode PiG handback messages: %w", err)
	}
	sum := sha256.Sum256(encoded)
	return hex.EncodeToString(sum[:]), nil
}

func saveHandback(
	ctx context.Context,
	dir, journal, digest string,
	messages []HandbackMessage,
	guard func(destination string) error,
) (id durable.ConversationId, err error) {
	opened, err := openHandback(ctx, dir, false)
	if err != nil {
		return 0, err
	}
	defer func() { err = errors.Join(err, opened.Close(context.WithoutCancel(ctx))) }()

	receipt, err := readHandbackReceipt(ctx, opened, journal, digest)
	if err != nil {
		return 0, err
	}
	if receipt != nil {
		if guard != nil {
			if err := guard(durablePath(receipt.Conversation)); err != nil {
				return 0, err
			}
		}
		return receipt.Conversation, nil
	}

	timestamp := time.Now().UnixMilli()
	conversation, err := opened.CreateConversation(ctx, harness.ConversationCreateOptions{
		Ownership: durable.ConversationOwnership{Kind: durable.ConversationOwnerless},
		Init: func(tx durable.Tx, id durable.ConversationId) error {
			if guard != nil {
				if err := guard(durablePath(id)); err != nil {
					return err
				}
			}
			for _, message := range messages {
				if err := ctx.Err(); err != nil {
					return err
				}
				if err := appendHandback(tx, id, message, timestamp); err != nil {
					return err
				}
			}
			_, err := durable.TxDoc[handbackReceipt](tx, handbackReceipts, journal, handbackReceipt{
				Conversation: id,
				Digest:       digest,
			})
			return err
		},
	})
	if err != nil {
		return 0, err
	}
	return conversation.Id(), nil
}

func readHandbackReceipt(ctx context.Context, opened harness.Harness, journal, digest string) (*handbackReceipt, error) {
	receipt, err := durable.Snapshot[handbackReceipt](ctx, opened, handbackReceipts, journal)
	if err != nil || receipt == nil {
		return nil, err
	}
	if receipt.Digest != digest {
		return nil, errors.New("Rust handback journal already has a different transcript")
	}
	if receipt.Conversation <= 0 {
		return nil, errors.New("invalid PiG handback receipt conversation")
	}
	return receipt, nil
}

func verifyHandback(ctx context.Context, dir, journal string, want handbackReceipt, messages []HandbackMessage) (err error) {
	if err := checkHandbackStore(ctx, dir, want.Conversation); err != nil {
		return err
	}
	opened, err := openHandback(ctx, dir, true)
	if err != nil {
		return err
	}
	defer func() { err = errors.Join(err, opened.Close(context.WithoutCancel(ctx))) }()

	receipt, err := durable.Snapshot[handbackReceipt](ctx, opened, handbackReceipts, journal)
	if err != nil {
		return err
	}
	if receipt == nil || *receipt != want {
		return errors.New("missing or invalid PiG handback receipt")
	}
	return checkHandbackHistory(ctx, opened, receipt.Conversation, messages)
}

func checkHandbackHistory(ctx context.Context, opened harness.Harness, id durable.ConversationId, messages []HandbackMessage) error {
	conversation, err := opened.Conversation(ctx, id)
	if err != nil {
		return err
	}
	if conversation == nil {
		return errors.New("PiG handback conversation is missing")
	}
	view, err := conversation.Context(ctx, nil)
	if err != nil {
		return err
	}
	prefix, err := handbackPrefix(view, messages)
	if err != nil {
		return err
	}
	if prefix != len(messages) || len(view.Entries) != len(messages) || len(view.Messages) != len(messages) {
		return errors.New("PiG handback history does not exactly match the transcript")
	}
	return nil
}

func openHandback(ctx context.Context, dir string, readOnly bool) (harness.Harness, error) {
	storage, closeStorage, err := NewDurableStorage(dir)
	if err != nil {
		return nil, err
	}
	opened, err := harness.OpenHarness(ctx, storage, harness.HarnessOptions{
		Registry: harness.CreateRegistry(),
		ReadOnly: readOnly,
	})
	if err != nil {
		return nil, errors.Join(err, closeStorage())
	}
	return opened, nil
}
