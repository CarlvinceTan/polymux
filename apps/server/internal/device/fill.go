package device

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"time"
)

// GrantVaultFill lets a device receive vault values for an exact origin. Only the owner sets it;
// pairing never grants it.
const GrantVaultFill = "vault-fill"

// Fill limits: going past either locks the grant until the owner turns it on again.
const (
	FillsPerMinute = 10
	FillsPerDay    = 100
)

var (
	ErrNoFill     = errors.New("this device may not fill from the vault")
	ErrFillLocked = errors.New("vault fill is locked for this device")
)

// Fill is one audited release request; values are never recorded.
type Fill struct {
	ID      int64    `json:"id"`
	Device  string   `json:"device"`
	At      int64    `json:"at"`
	Item    string   `json:"item"`
	Origin  string   `json:"origin"`
	Fields  []string `json:"fields"`
	Outcome string   `json:"outcome"`
}

// Fill outcomes.
const (
	FillPending  = "pending"
	FillReleased = "released"
	FillRefused  = "refused"
	FillLocked   = "locked"
)

func (s *Store) addFill(ctx context.Context) error {
	_, err := s.db.ExecContext(ctx, `CREATE TABLE IF NOT EXISTS vault_fills(id INTEGER PRIMARY KEY, device TEXT NOT NULL, at INTEGER NOT NULL, item TEXT NOT NULL, origin TEXT NOT NULL, fields TEXT NOT NULL, outcome TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS vault_fills_device ON vault_fills(device, at);`)
	if err != nil {
		return err
	}
	for _, column := range []string{"fill_since", "fill_locked"} {
		var exists int
		if err := s.db.QueryRowContext(ctx, `SELECT count(*) FROM pragma_table_info('devices') WHERE name=?`, column).Scan(&exists); err != nil {
			return err
		}
		if exists == 0 {
			if _, err := s.db.ExecContext(ctx, `ALTER TABLE devices ADD COLUMN `+column+` INTEGER NOT NULL DEFAULT 0`); err != nil {
				return err
			}
		}
	}
	return nil
}

// SetVaultFill turns the vault-fill grant on or off for a paired, non-peer device. Turning it on
// clears a lock and starts the limits afresh.
func (s *Store) SetVaultFill(ctx context.Context, id string, on bool) error {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer tx.Rollback()
	var raw string
	if err := tx.QueryRowContext(ctx, `SELECT capabilities FROM devices WHERE id=? AND revoked=0`, id).Scan(&raw); err != nil {
		return errors.New("device not found")
	}
	var caps []string
	if err := json.Unmarshal([]byte(raw), &caps); err != nil {
		return err
	}
	if slices.Contains(caps, RolePeer) {
		return errors.New("a linked server can't fill from the vault")
	}
	caps = slices.DeleteFunc(caps, func(c string) bool { return c == GrantVaultFill })
	if on {
		caps = append(caps, GrantVaultFill)
	}
	data, err := json.Marshal(caps)
	if err != nil {
		return err
	}
	query := `UPDATE devices SET capabilities=? WHERE id=?`
	args := []any{string(data), id}
	if on {
		// Limits count only requests after the last audited one, so they start afresh.
		query = `UPDATE devices SET capabilities=?, fill_locked=0, fill_since=(SELECT coalesce(max(id),0) FROM vault_fills) WHERE id=?`
		args = []any{string(data), id}
	}
	if _, err := tx.ExecContext(ctx, query, args...); err != nil {
		return err
	}
	return tx.Commit()
}

// BeginFill checks the grant and limits and records the request before anything is released.
// Going past a limit removes the grant and returns ErrFillLocked.
func (s *Store) BeginFill(ctx context.Context, id, item, origin string, fields []string) (int64, error) {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return 0, err
	}
	defer tx.Rollback()
	var raw string
	var since int64
	var locked bool
	err = tx.QueryRowContext(ctx, `SELECT capabilities, fill_since, fill_locked FROM devices WHERE id=? AND revoked=0`, id).Scan(&raw, &since, &locked)
	if errors.Is(err, sql.ErrNoRows) {
		return 0, ErrNoFill
	}
	if err != nil {
		return 0, err
	}
	var caps []string
	if err := json.Unmarshal([]byte(raw), &caps); err != nil {
		return 0, err
	}
	if !slices.Contains(caps, GrantVaultFill) {
		if locked {
			return 0, ErrFillLocked
		}
		return 0, ErrNoFill
	}
	now := s.moment()
	count := func(window time.Duration) (int, error) {
		var n int
		err := tx.QueryRowContext(ctx, `SELECT count(*) FROM vault_fills WHERE device=? AND id>? AND at>? AND outcome!=?`, id, since, now.Add(-window).Unix(), FillLocked).Scan(&n)
		return n, err
	}
	minute, err := count(time.Minute)
	if err != nil {
		return 0, err
	}
	day, err := count(24 * time.Hour)
	if err != nil {
		return 0, err
	}
	outcome := FillPending
	if minute >= FillsPerMinute || day >= FillsPerDay {
		outcome = FillLocked
		caps = slices.DeleteFunc(caps, func(c string) bool { return c == GrantVaultFill })
		data, _ := json.Marshal(caps)
		if _, err := tx.ExecContext(ctx, `UPDATE devices SET capabilities=?, fill_locked=1 WHERE id=?`, string(data), id); err != nil {
			return 0, err
		}
	}
	result, err := tx.ExecContext(ctx, `INSERT INTO vault_fills(device,at,item,origin,fields,outcome) VALUES(?,?,?,?,?,?)`,
		id, now.Unix(), item, origin, strings.Join(fields, ","), outcome)
	if err != nil {
		return 0, err
	}
	row, err := result.LastInsertId()
	if err != nil {
		return 0, err
	}
	if err := tx.Commit(); err != nil {
		return 0, err
	}
	if outcome == FillLocked {
		return row, ErrFillLocked
	}
	return row, nil
}

// EndFill records whether a begun request released values.
func (s *Store) EndFill(ctx context.Context, row int64, outcome string) error {
	_, err := s.db.ExecContext(ctx, `UPDATE vault_fills SET outcome=? WHERE id=? AND outcome=?`, outcome, row, FillPending)
	return err
}

// Fills lists audited requests, newest first; an empty device lists every device's.
func (s *Store) Fills(ctx context.Context, id string, limit int) ([]Fill, error) {
	rows, err := s.db.QueryContext(ctx, `SELECT id,device,at,item,origin,fields,outcome FROM vault_fills WHERE ?='' OR device=? ORDER BY id DESC LIMIT ?`, id, id, limit)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := []Fill{}
	for rows.Next() {
		var f Fill
		var fields string
		if err := rows.Scan(&f.ID, &f.Device, &f.At, &f.Item, &f.Origin, &fields, &f.Outcome); err != nil {
			return nil, err
		}
		f.Fields = strings.Split(fields, ",")
		out = append(out, f)
	}
	return out, rows.Err()
}
