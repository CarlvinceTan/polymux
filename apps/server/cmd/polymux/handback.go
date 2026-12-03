package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"

	core "github.com/CarlvinceTan/polymux/packages/runtime"
)

// handbackFixture changes only a sealed, stopped disposable store. It never starts Go.
func handbackFixture(args []string) error {
	if len(args) != 3 || os.Getenv("POLYMUX_RUST_HANDBACK_FIXTURE") != "1" {
		return errors.New("usage: POLYMUX_RUST_HANDBACK_FIXTURE=1 polymux handback-fixture DATA WORKER UPDATE_ID")
	}
	data, worker, id := args[0], args[1], args[2]
	if !filepath.IsAbs(data) || !filepath.IsAbs(worker) || len(id) < 16 || len(id) > 128 ||
		strings.ContainsAny(id, "\r\n") {
		return errors.New("handback requires absolute paths and a bounded update identity")
	}
	canonical, err := filepath.EvalSymlinks(data)
	if err != nil {
		return err
	}
	temp, err := filepath.EvalSymlinks(os.TempDir())
	if err != nil {
		return err
	}
	parent := filepath.Dir(canonical)
	if filepath.Base(canonical) != "data" ||
		!(strings.HasPrefix(parent, temp+string(filepath.Separator)) || strings.HasPrefix(parent, "/private/tmp/")) {
		return errors.New("handback requires a disposable temporary data directory")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
	defer cancel()
	if err := moveGuard(canonical); err != nil {
		return err
	}
	moving, err := lockData(canonical, moveLock)
	if err != nil {
		return err
	}
	defer moving.Close()
	server, err := lockData(canonical, ".server.lock")
	if err != nil {
		return err
	}
	defer server.Close()
	return handbackText(ctx, canonical, worker, id)
}

func handbackText(ctx context.Context, data, worker, id string) error {
	seal := filepath.Join(data, "maintenance")
	checkSeal := func() error {
		file, err := os.OpenFile(seal, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
		if err != nil {
			return err
		}
		defer file.Close()
		if info, err := file.Stat(); err != nil || !info.Mode().IsRegular() {
			return errors.New("handback requires a regular maintenance seal")
		}
		value, err := io.ReadAll(io.LimitReader(file, 129))
		if err != nil || string(value) != id {
			return errors.New("handback seal does not match the update identity")
		}
		return nil
	}
	if err := checkSeal(); err != nil {
		return err
	}
	file := filepath.Join(data, "polymux.db")
	info, err := os.Lstat(file)
	if err != nil {
		return err
	}
	if !info.Mode().IsRegular() {
		return errors.New("handback requires a regular polymux.db")
	}
	location := url.URL{Scheme: "file", Path: file, RawQuery: "mode=rw&_busy_timeout=5000&_synchronous=FULL"}
	db, err := sql.Open("sqlite3", location.String())
	if err != nil {
		return err
	}
	defer db.Close()
	var ready bool
	err = db.QueryRowContext(ctx, `SELECT
		NOT EXISTS(SELECT 1 FROM jobs WHERE state NOT IN ('queued','done'))
		AND NOT EXISTS(SELECT 1 FROM runs WHERE status IN ('running','resuming','waiting_input','waiting_peer'))
		AND NOT EXISTS(SELECT 1 FROM group_sessions WHERE path GLOB 'octet*:*')
		AND NOT EXISTS(SELECT 1 FROM sessions WHERE path GLOB 'octet-pending:*')
		AND (SELECT count(*) FROM sessions WHERE path GLOB 'octet:*') = 1`).Scan(&ready)
	if err != nil {
		return err
	}
	if !ready {
		return errors.New("handback requires one settled direct Octet session and no unfinished executable work")
	}
	var agent, pointer string
	err = db.QueryRowContext(ctx, `SELECT s.agent_id,s.path FROM sessions s JOIN threads t
		ON t.id=s.agent_id AND t.agent_id=s.agent_id WHERE s.path GLOB 'octet:*'`).Scan(&agent, &pointer)
	if err != nil {
		return err
	}
	path := strings.TrimPrefix(pointer, "octet:")
	if filepath.Dir(path) != filepath.Join(data, "octet") {
		return errors.New("Octet transcript is outside the data directory's journal folder")
	}
	if resolved, err := filepath.EvalSymlinks(path); err != nil || resolved != path {
		return errors.New("handback refuses a missing or symlinked Octet transcript")
	}
	var export struct {
		Source   string                 `json:"source"`
		Journal  string                 `json:"journal"`
		Agent    string                 `json:"agent"`
		Imported int                    `json:"imported"`
		Messages []core.HandbackMessage `json:"messages"`
		Runs     []string               `json:"runs"`
	}
	cmd := exec.CommandContext(ctx, worker, "--export-handback", filepath.Base(path))
	cmd.Dir, cmd.Env = filepath.Dir(path), []string{}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return err
	}
	if err := cmd.Start(); err != nil {
		return err
	}
	const limit = 1 << 20
	raw, readErr := io.ReadAll(io.LimitReader(stdout, limit+1))
	if readErr != nil || len(raw) > limit {
		_ = cmd.Process.Kill()
		_ = cmd.Wait()
		return errors.New("could not read bounded Octet handback")
	}
	if err := cmd.Wait(); err != nil {
		return fmt.Errorf("Octet worker refused handback: %w", err)
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&export); err != nil {
		return fmt.Errorf("invalid Octet handback: %w", err)
	}
	if err := decoder.Decode(new(any)); err != io.EOF || export.Agent != agent {
		return errors.New("Octet handback does not match the original agent")
	}
	fresh := export.Imported == 0
	if export.Imported < 0 || export.Imported%2 != 0 || export.Imported > len(export.Messages) ||
		len(export.Messages)-export.Imported != 2*len(export.Runs) {
		return errors.New("Octet handback does not account for each new turn")
	}
	if fresh {
		_, err := hex.DecodeString(export.Journal)
		if export.Source != "" || len(export.Journal) != 32 || err != nil ||
			export.Journal != strings.ToLower(export.Journal) || len(export.Runs) == 0 ||
			!strings.HasPrefix(export.Runs[0], "run:") ||
			filepath.Base(path) != "sess-"+strings.TrimPrefix(export.Runs[0], "run:")+".jsonl" {
			return errors.New("invalid provenance for a fresh Octet transcript")
		}
	} else if export.Source == "" || export.Journal != "" {
		return errors.New("invalid PiG provenance for an imported Octet transcript")
	}
	seen := make(map[string]bool, len(export.Runs))
	for _, run := range export.Runs {
		if seen[run] {
			return errors.New("Octet handback repeats a run")
		}
		seen[run] = true
		var successful bool
		err := db.QueryRowContext(ctx, `SELECT EXISTS(SELECT 1 FROM runs r JOIN jobs j ON j.id=r.job_id
			WHERE r.id=?1 AND r.thread_id=?2 AND r.agent_id=?2 AND j.thread_id=?2
			AND r.status='completed' AND json_extract(r.data,'$.outcome')='reply' AND j.state='done')`,
			run, agent).Scan(&successful)
		if err != nil {
			return err
		}
		if !successful {
			return errors.New("Octet handback contains a run without a committed Polymux reply")
		}
	}
	unused := func(path string) error {
		id, err := strconv.ParseInt(strings.TrimPrefix(path, "durable:"), 10, 64)
		if err != nil || id <= 0 || path != "durable:"+strconv.FormatInt(id, 10) {
			return errors.New("invalid PiG handback destination")
		}
		rows, err := db.QueryContext(ctx, `SELECT path FROM sessions WHERE path GLOB 'durable:*'
			UNION ALL SELECT path FROM group_sessions WHERE path GLOB 'durable:*'`)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var saved string
			if err := rows.Scan(&saved); err != nil {
				return err
			}
			// The Go runtime treats signed and zero-padded decimal IDs as aliases.
			if other, err := strconv.ParseInt(strings.TrimPrefix(saved, "durable:"), 10, 64); err == nil && other == id {
				return errors.New("PiG handback destination belongs to another active session")
			}
		}
		return rows.Err()
	}
	destination := export.Source
	if fresh {
		destination, err = core.CreateTextTranscript(ctx, data, export.Journal, export.Messages)
		if err != nil {
			return err
		}
		if err := unused(destination); err != nil {
			return err
		}
	} else {
		if err := unused(destination); err != nil {
			return err
		}
		if err := core.RestoreTextTranscript(ctx, data, destination, export.Imported, export.Messages); err != nil {
			return err
		}
	}
	if err := checkSeal(); err != nil {
		return err
	}
	changed, err := db.ExecContext(ctx, `UPDATE sessions SET path=? WHERE agent_id=? AND path=?`, destination, agent, pointer)
	if err != nil {
		return err
	}
	if count, err := changed.RowsAffected(); err != nil || count != 1 {
		return errors.New("Octet pointer changed before PiG handback publication")
	}
	return nil
}
