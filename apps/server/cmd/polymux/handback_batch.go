package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strconv"
	"strings"

	core "github.com/CarlvinceTan/polymux/packages/runtime"
)

const handbackLimit = 16

type handbackPointer struct {
	agent, original, destination string
}

func migrateHandback(ctx context.Context, db *sql.DB, data, worker string, pointers []handbackPointer, checkSeal func() error) error {
	ids, err := savedPiG(ctx, db)
	if err != nil {
		return err
	}
	exports := make([]handbackExport, len(pointers))
	journals := make(map[string]bool)
	for i := range pointers {
		pointer := &pointers[i]
		export, err := readHandback(ctx, db, data, worker, *pointer)
		if err != nil {
			return err
		}
		if export.Journal != "" {
			if journals[export.Journal] {
				return errors.New("duplicate Rust journal identity")
			}
			journals[export.Journal] = true
		}
		destination, err := core.PreflightTextTranscript(ctx, data, export.Source, export.Journal, export.Imported, export.Messages)
		if err != nil {
			return err
		}
		if destination != "" {
			if err := claimPiG(ids, destination); err != nil {
				return err
			}
			pointer.destination = destination
		}
		exports[i] = export
	}
	if err := checkSeal(); err != nil {
		return err
	}
	for i, export := range exports {
		pointer := &pointers[i]
		if export.Source != "" {
			if err := core.RestoreTextTranscript(ctx, data, pointer.destination, export.Imported, export.Messages); err != nil {
				return err
			}
			continue
		}
		destination, err := core.CreateTextTranscriptGuarded(ctx, data, export.Journal, export.Messages, func(path string) error {
			if pointer.destination != "" {
				if pointer.destination != path {
					return errors.New("PiG handback receipt changed after preflight")
				}
				return nil
			}
			return claimPiG(ids, path)
		})
		if err != nil {
			return err
		}
		pointer.destination = destination
	}
	return publishHandback(ctx, db, pointers, checkSeal)
}

func listHandback(ctx context.Context, db *sql.DB) ([]handbackPointer, error) {
	rows, err := db.QueryContext(ctx, `SELECT s.agent_id,s.path,
		EXISTS(SELECT 1 FROM threads t WHERE t.id=s.agent_id AND t.agent_id=s.agent_id)
		FROM sessions s WHERE s.path GLOB 'octet:*' ORDER BY s.agent_id LIMIT ?`, handbackLimit+1)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var pointers []handbackPointer
	seen := make(map[string]bool)
	for rows.Next() {
		var pointer handbackPointer
		var direct bool
		if err := rows.Scan(&pointer.agent, &pointer.original, &direct); err != nil {
			return nil, err
		}
		if !direct || seen[pointer.original] {
			return nil, errors.New("handback requires distinct direct Octet sessions")
		}
		if len(pointers) == handbackLimit {
			return nil, fmt.Errorf("handback supports at most %d direct Octet sessions", handbackLimit)
		}
		pointers = append(pointers, pointer)
		seen[pointer.original] = true
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	if len(pointers) == 0 {
		return nil, errors.New("no direct Octet sessions require handback")
	}
	return pointers, nil
}

func savedPiG(ctx context.Context, db *sql.DB) (map[int64]bool, error) {
	rows, err := db.QueryContext(ctx, `SELECT path FROM sessions WHERE path GLOB 'durable:*'
		UNION ALL SELECT path FROM group_sessions WHERE path GLOB 'durable:*'`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	ids := make(map[int64]bool)
	for rows.Next() {
		var saved string
		if err := rows.Scan(&saved); err != nil {
			return nil, err
		}
		// The Go runtime treats signed and zero-padded decimal IDs as aliases.
		if id, err := strconv.ParseInt(strings.TrimPrefix(saved, "durable:"), 10, 64); err == nil && id > 0 {
			ids[id] = true
		}
	}
	return ids, rows.Err()
}

func claimPiG(ids map[int64]bool, path string) error {
	id, err := strconv.ParseInt(strings.TrimPrefix(path, "durable:"), 10, 64)
	if err != nil || id <= 0 || path != "durable:"+strconv.FormatInt(id, 10) {
		return errors.New("invalid PiG handback destination")
	}
	if ids[id] {
		return errors.New("PiG handback destination belongs to another active session")
	}
	ids[id] = true
	return nil
}

func publishHandback(ctx context.Context, db *sql.DB, pointers []handbackPointer, checkSeal func() error) error {
	tx, err := db.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer tx.Rollback()
	for _, pointer := range pointers {
		changed, err := tx.ExecContext(ctx, `UPDATE sessions SET path=? WHERE agent_id=? AND path=?`,
			pointer.destination, pointer.agent, pointer.original)
		if err != nil {
			return err
		}
		count, err := changed.RowsAffected()
		if err != nil {
			return err
		}
		if count != 1 {
			return errors.New("Octet pointer changed before PiG handback publication")
		}
	}
	if err := checkSeal(); err != nil {
		return err
	}
	return tx.Commit()
}
