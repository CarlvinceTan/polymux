package runtime

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"

	"github.com/MichaelKinsy/PiG/durable"
	"github.com/MichaelKinsy/PiG/durable/harness"
	"github.com/MichaelKinsy/PiG/durable/storage/sqlite"
)

// PreflightTextTranscript checks a PiG destination without allocating or writing it.
// Pass the original source and imported message count for an import, or only a journal
// for a fresh transcript. An empty destination with no error means the fresh journal has
// no receipt yet. The caller must hold .server.lock exclusively across preflight and writes.
// SQLite may update its WAL index; preflight never writes database or WAL payloads.
func PreflightTextTranscript(
	ctx context.Context,
	dir, source, journal string,
	imported int,
	messages []HandbackMessage,
) (destination string, err error) {
	var id durable.ConversationId
	var digest string
	if source != "" {
		if journal != "" {
			return "", errors.New("imported PiG handback cannot have a Rust journal identity")
		}
		id, err = handbackSource(source, imported, messages)
	} else {
		if imported != 0 {
			return "", errors.New("missing PiG source for imported messages")
		}
		digest, err = handbackDigest(journal, messages)
	}
	if err != nil {
		return "", err
	}
	if err := ctx.Err(); err != nil {
		return "", err
	}
	db, err := openPreflightStore(dir)
	if err != nil {
		return "", fmt.Errorf("open PiG handback store: %w", err)
	}
	if err := checkHandbackState(ctx, db, id); err != nil {
		return "", fmt.Errorf("check PiG handback store: %w", errors.Join(err, db.Close()))
	}
	snapshot := &handbackSnapshot{ctx: ctx, db: db}
	storage, err := sqlite.Open(snapshot)
	if err != nil {
		return "", fmt.Errorf("open PiG handback storage: %w", err)
	}
	snapshot.ready = true
	opened, err := harness.OpenHarness(ctx, storage, harness.HarnessOptions{
		Registry: harness.CreateRegistry(),
		ReadOnly: true,
	})
	if err != nil {
		return "", errors.Join(err, storage.Close(context.WithoutCancel(ctx)))
	}
	defer func() {
		if err = errors.Join(err, opened.Close(context.WithoutCancel(ctx))); err != nil {
			destination = ""
		}
	}()

	if id != 0 {
		if _, _, err := restorePrefix(ctx, opened, id, imported, messages); err != nil {
			return "", fmt.Errorf("check PiG imported history: %w", err)
		}
		return source, nil
	}
	receipt, err := readHandbackReceipt(ctx, opened, journal, digest)
	if err != nil || receipt == nil {
		return "", err
	}
	if err := checkHandbackState(ctx, db, receipt.Conversation); err != nil {
		return "", fmt.Errorf("check PiG receipt destination: %w", err)
	}
	if err := checkHandbackHistory(ctx, opened, receipt.Conversation, messages); err != nil {
		return "", fmt.Errorf("check PiG receipt history: %w", err)
	}
	return durablePath(receipt.Conversation), nil
}

func openPreflightStore(dir string) (*sql.DB, error) {
	file, err := handbackFile(dir)
	if err != nil {
		return nil, err
	}
	uncheckpointed := false
	for _, suffix := range []string{"-wal", "-shm", "-journal"} {
		info, err := os.Lstat(file + suffix)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return nil, err
		}
		if !info.Mode().IsRegular() {
			return nil, fmt.Errorf("durable.db%s is not a regular file", suffix)
		}
		if suffix == "-journal" && info.Size() != 0 {
			return nil, errors.New("PiG handback refuses a nonempty rollback journal")
		}
		uncheckpointed = uncheckpointed || suffix == "-wal" && info.Size() != 0
	}
	location := url.URL{Scheme: "file", Path: filepath.ToSlash(file), RawQuery: "mode=ro"}
	// Immutable reads leave sidecars alone but would miss committed WAL pages.
	if !uncheckpointed {
		location.RawQuery += "&immutable=1"
	}
	db, err := sql.Open("sqlite", location.String())
	if err != nil {
		return nil, err
	}
	db.SetMaxOpenConns(1)
	return db, nil
}

var errHandbackReadOnly = errors.New("PiG preflight storage is read-only")

type handbackSnapshot struct {
	ctx   context.Context
	db    *sql.DB
	ready bool
}

func (s *handbackSnapshot) Close() error { return s.db.Close() }

func (s *handbackSnapshot) Transaction(read func(sqlite.SqliteExecutor) error) error {
	if !s.ready {
		return nil // PiG's opener runs migrations; checkHandbackState verified the current schema.
	}
	return read(s) // The server lock prevents concurrent writers.
}

func (*handbackSnapshot) Exec(string) error { return errHandbackReadOnly }

func (*handbackSnapshot) Run(string, ...sqlite.SqliteValue) error { return errHandbackReadOnly }

func (*handbackSnapshot) RunCounted(string, ...sqlite.SqliteValue) (int64, error) {
	return 0, errHandbackReadOnly
}

func (s *handbackSnapshot) Get(query string, args ...sqlite.SqliteValue) (sqlite.SqliteRow, error) {
	rows, err := s.All(query, args...)
	if err != nil || len(rows) == 0 {
		return nil, err
	}
	return rows[0], nil
}

func (s *handbackSnapshot) All(query string, args ...sqlite.SqliteValue) (_ []sqlite.SqliteRow, err error) {
	rows, err := s.db.QueryContext(s.ctx, query, args...)
	if err != nil {
		return nil, err
	}
	defer func() { err = errors.Join(err, rows.Close()) }()
	columns, err := rows.Columns()
	if err != nil {
		return nil, err
	}
	values := make([]any, len(columns))
	pointers := make([]any, len(columns))
	for i := range pointers {
		pointers[i] = &values[i]
	}
	var result []sqlite.SqliteRow
	for rows.Next() {
		if err := rows.Scan(pointers...); err != nil {
			return nil, err
		}
		row := make(sqlite.SqliteRow, len(columns))
		for i, column := range columns {
			row[column] = values[i]
		}
		result = append(result, row)
	}
	return result, rows.Err()
}
