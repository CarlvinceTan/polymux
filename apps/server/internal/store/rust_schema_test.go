package store

import (
	"database/sql"
	"encoding/json"
	"net/url"
	"os"
	osexec "os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustStoreOpenParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_UPGRADE")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_UPGRADE to the Rust upgrade_fixture executable")
	}
	file := func(t *testing.T) string {
		if runtime.GOOS == "windows" {
			return filepath.Join(t.TempDir(), "missing #", "nested", "polymux.db")
		}
		return filepath.Join(t.TempDir(), "missing #?", "nested", "polymux?.db")
	}
	goFile, rustFile := file(t), file(t)
	want := openUpgrade(t, goFile)
	openCardsRust(t, probe, rustFile, false)
	if got := rawSchema(t, rustFile); !reflect.DeepEqual(want, got) {
		t.Fatal("Rust startup produced a different fresh schema")
	}
	if runtime.GOOS != "windows" {
		for _, database := range []string{goFile, rustFile} {
			dir := filepath.Dir(database)
			for _, parent := range []string{dir, filepath.Dir(dir)} {
				info, err := os.Stat(parent)
				if err != nil {
					t.Fatal(err)
				}
				if mode := info.Mode().Perm(); mode != 0700 {
					t.Fatalf("new data directory %s mode %o, want 700", parent, mode)
				}
			}
		}
	}
	t.Log("Go and Rust created the same schema under missing owner-only directories and preserved literal path characters")
}

func TestRustSchemaParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_UPGRADE")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_UPGRADE to the Rust upgrade_fixture executable")
	}
	for _, fixture := range []struct {
		name string
		seed func(*testing.T) string
	}{
		{"fresh", func(t *testing.T) string { return filepath.Join(t.TempDir(), "fresh.db") }},
		{"legacy-push-defaults", func(t *testing.T) string { return seedSchema(t, false) }},
		{"legacy-push-retry", func(t *testing.T) string { return seedSchema(t, true) }},
	} {
		t.Run(fixture.name, func(t *testing.T) {
			goFile, rustFile := fixture.seed(t), fixture.seed(t)
			start := time.Now()
			goState := openUpgrade(t, goFile)
			runSchema(t, probe, rustFile)
			end := time.Now()
			got := rawSchema(t, rustFile)
			if !reflect.DeepEqual(goState, got) {
				for i := range goState {
					if goState[i] != got[i] {
						t.Errorf("projection %d:\nGo %s\nRust %s", i, goState[i], got[i])
					}
				}
			}
			expected := schemaContent(t, goFile, start, end, fixture.name != "fresh")
			actual := schemaContent(t, rustFile, start, end, fixture.name != "fresh")
			if !reflect.DeepEqual(expected, actual) {
				t.Fatalf("Go rows %q\nRust rows %q", expected, actual)
			}
			clocks := schemaClocks(t, rustFile)
			runSchema(t, probe, rustFile)
			if again := rawSchema(t, rustFile); !reflect.DeepEqual(got, again) {
				t.Fatal("second Rust schema migration changed the raw schema or projected history")
			}
			if again := schemaContent(t, rustFile, start, end, fixture.name != "fresh"); !reflect.DeepEqual(actual, again) ||
				clocks != schemaClocks(t, rustFile) {
				t.Fatal("second Rust schema migration changed stored rows")
			}
			if reopened := openUpgrade(t, rustFile); !reflect.DeepEqual(got, reopened) {
				t.Fatal("Go reopen changed the Rust-created schema or projected history")
			}
			if clocks != schemaClocks(t, rustFile) {
				t.Fatal("Go reopen rewrote Rust-seeded timestamps")
			}
			t.Log("matched raw schema and migrated rows before Go reopened the Rust database")
		})
	}
}

func TestRustSchemaNoticeRollback(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_UPGRADE")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_UPGRADE to the Rust upgrade_fixture executable")
	}
	var states []string
	for _, reference := range []bool{true, false} {
		file := seedSchema(t, false)
		db := openRaw(t, file, "rw")
		if _, err := db.ExecContext(t.Context(), `UPDATE notices SET data='not JSON'`); err != nil {
			db.Close()
			t.Fatal(err)
		}
		if err := db.Close(); err != nil {
			t.Fatal(err)
		}
		if reference {
			s, err := Open(t.Context(), file)
			if err == nil {
				s.Close()
				t.Fatal("Go accepted corrupt legacy notice JSON")
			}
		} else if out, err := osexec.CommandContext(t.Context(), probe, "--schema", file).CombinedOutput(); err == nil {
			t.Fatalf("Rust accepted corrupt legacy notice JSON: %s", out)
		}
		db = openRaw(t, file, "ro")
		var state string
		err := db.QueryRowContext(t.Context(), `SELECT json_array(
			(SELECT user_version FROM pragma_user_version),
			(SELECT data FROM notices WHERE seq=7),
			json((SELECT json_array(state,attempts,retry_at) FROM push_queue WHERE notice_seq=7)),
			json((SELECT json_array(pairing,muted) FROM push_devices WHERE id='device')),
			(SELECT count(*) FROM sqlite_schema WHERE name IN ('notices_next','threads_section'))
		)`).Scan(&state)
		db.Close()
		if err != nil {
			t.Fatal(err)
		}
		states = append(states, state)
	}
	const want = `[6,"not JSON",["pending",0,null],["","[]"],0]`
	if states[0] != want || states[1] != want {
		t.Fatalf("failure state: Go %s, Rust %s, want %s", states[0], states[1], want)
	}
	t.Log("malformed notice rolled back its rebuild while retaining earlier migration steps")
}

func runSchema(t *testing.T, probe, file string) {
	t.Helper()
	if out, err := osexec.CommandContext(t.Context(), probe, "--schema", file).CombinedOutput(); err != nil {
		t.Fatalf("Rust schema migration: %v\n%s", err, out)
	}
}

func seedSchema(t *testing.T, retry bool) string {
	t.Helper()
	file := seedLegacy(t, 3, "")
	db := openRaw(t, file, "rw")
	defer db.Close()
	if _, err := db.ExecContext(t.Context(), `
CREATE TABLE notices(seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, message_id TEXT NOT NULL UNIQUE REFERENCES messages(id) ON DELETE CASCADE, data TEXT NOT NULL);
CREATE TABLE push_devices(id TEXT PRIMARY KEY,token TEXT NOT NULL,environment TEXT NOT NULL,server TEXT NOT NULL,enabled INTEGER NOT NULL);
CREATE TABLE push_queue(notice_seq INTEGER NOT NULL REFERENCES notices(seq) ON DELETE CASCADE, device_id TEXT NOT NULL REFERENCES push_devices(id) ON DELETE CASCADE, state TEXT NOT NULL DEFAULT 'pending', PRIMARY KEY(notice_seq,device_id));
INSERT INTO push_devices VALUES('device','fixture-token','sandbox','server',1);
INSERT INTO notices VALUES(7,'a','no-event','{"seq":7,"conversationID":"a","messageID":"no-event"}');
INSERT INTO push_queue VALUES(7,'device','pending');
CREATE TABLE proactivity(agent_id TEXT PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE, next_at INTEGER, data TEXT NOT NULL,last_notice TEXT NOT NULL DEFAULT '');
INSERT INTO proactivity(agent_id,next_at,data) VALUES('b',NULL,'{"enabled":false,"intervalSeconds":14400}');
CREATE TABLE sections(id TEXT PRIMARY KEY,name TEXT NOT NULL,position REAL NOT NULL,collapsed INTEGER NOT NULL DEFAULT 0,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE UNIQUE INDEX sections_name ON sections(name COLLATE NOCASE);
INSERT INTO sections VALUES('custom','Unassigned',4,1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');`); err != nil {
		t.Fatal(err)
	}
	if retry {
		if _, err := db.ExecContext(t.Context(), `
ALTER TABLE push_queue ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE push_queue ADD COLUMN retry_at INTEGER;
UPDATE push_queue SET attempts=1,retry_at=123;`); err != nil {
			t.Fatal(err)
		}
	}
	return file
}

func openRaw(t *testing.T, file, mode string) *sql.DB {
	t.Helper()
	db, err := sql.Open("sqlite3", "file:"+url.PathEscape(file)+"?mode="+mode)
	if err != nil {
		t.Fatal(err)
	}
	return db
}

func rawSchema(t *testing.T, file string) []string {
	t.Helper()
	db := openRaw(t, file, "ro")
	defer db.Close()
	return schemaState(t, db)
}

func schemaClocks(t *testing.T, file string) string {
	t.Helper()
	db := openRaw(t, file, "ro")
	defer db.Close()
	var state string
	if err := db.QueryRowContext(t.Context(), `SELECT json_array(
		(SELECT json_group_array(json_array(id,created_at,updated_at)) FROM (SELECT * FROM sections ORDER BY id)),
		(SELECT json_group_array(json_array(agent_id,next_at,data)) FROM (SELECT * FROM proactivity ORDER BY agent_id))
	)`).Scan(&state); err != nil {
		t.Fatal(err)
	}
	return state
}

func schemaContent(t *testing.T, file string, start, end time.Time, seeded bool) []string {
	t.Helper()
	db := openRaw(t, file, "ro")
	defer db.Close()
	var created, updated string
	if err := db.QueryRowContext(t.Context(), `SELECT created_at,updated_at FROM sections WHERE id='__unassigned__'`).Scan(&created, &updated); err != nil {
		t.Fatal(err)
	}
	for _, stamp := range []string{created, updated} {
		got, err := time.Parse(time.RFC3339Nano, stamp)
		if err != nil || got.Before(start) || got.After(end) {
			t.Fatalf("unassigned timestamp %q outside migration window", stamp)
		}
	}
	if seeded {
		var next int64
		var raw string
		if err := db.QueryRowContext(t.Context(), `SELECT next_at,data FROM proactivity WHERE agent_id='a'`).Scan(&next, &raw); err != nil {
			t.Fatal(err)
		}
		var value contract.Proactivity
		if err := json.Unmarshal([]byte(raw), &value); err != nil {
			t.Fatal(err)
		}
		due := time.Unix(next, 0).UTC()
		if next < start.Add(ReviewInterval).Unix() || next > end.Add(ReviewInterval).Unix() ||
			!value.Enabled || value.IntervalSeconds != int64(ReviewInterval/time.Second) ||
			value.NextAt == nil || *value.NextAt != due.Format(time.RFC3339) {
			t.Fatalf("invalid seeded review: %s, next_at %d", raw, next)
		}
	}
	queries := []string{
		`SELECT json_group_array(json_array(id,name,position,collapsed)) FROM (SELECT * FROM sections ORDER BY id)`,
		`SELECT json_group_array(json_array(agent_id,last_notice,recent_notices,CASE WHEN agent_id='a' THEN json_remove(data,'$.nextAt') ELSE data END)) FROM (SELECT * FROM proactivity ORDER BY agent_id)`,
		`SELECT json_group_array(json_array(seq,thread_id,message_id,notice_key,data)) FROM (SELECT * FROM notices ORDER BY seq)`,
		`SELECT json_group_array(json_array(id,enabled,muted,pairing)) FROM (SELECT * FROM push_devices ORDER BY id)`,
		`SELECT json_group_array(json_array(notice_seq,device_id,state,attempts,retry_at)) FROM (SELECT * FROM push_queue ORDER BY notice_seq,device_id)`,
		`SELECT json_group_array(json_array(id,pinned,pin_order,section_id,section_order)) FROM (SELECT * FROM threads ORDER BY id)`,
		`PRAGMA journal_mode`,
	}
	state := make([]string, len(queries))
	for i, query := range queries {
		if err := db.QueryRowContext(t.Context(), query).Scan(&state[i]); err != nil {
			t.Fatalf("%s: %v", query, err)
		}
	}
	return state
}
