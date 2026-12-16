package store

import (
	"database/sql"
	"fmt"
	"net/url"
	"os"
	osexec "os/exec"
	"path/filepath"
	"reflect"
	"testing"
)

func TestRustLegacyUpgrade(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_UPGRADE")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_UPGRADE to the Rust upgrade_fixture executable")
	}
	for _, fixture := range []struct {
		name    string
		version int
		column  string
	}{
		{"v1", 1, ""},
		{"v2", 2, ""},
		{"v3", 3, ""},
		{"v4-delivery-only", 4, `ALTER TABLE jobs ADD COLUMN delivery TEXT NOT NULL DEFAULT 'queue'`},
		{"v4-seq-only", 4, `ALTER TABLE jobs ADD COLUMN enqueued_seq INTEGER`},
	} {
		t.Run(fixture.name, func(t *testing.T) {
			goFile := seedLegacy(t, fixture.version, fixture.column)
			rustFile := seedLegacy(t, fixture.version, fixture.column)

			runUpgrade(t, probe, rustFile)
			stage := readLegacy(t, rustFile)
			if stage[0] != "4" || stage[1] != `[["a","a","a","",1,9],["b","b","b","",0,1]]` ||
				stage[2] != `[["a","a",0],["b","b",0]]` || stage[7] != "[]" ||
				stage[8] != `[["queued","queue",1],["no-event","steer",2]]` {
				t.Fatalf("not a migrated v4 execution store: %v", stage)
			}
			runUpgrade(t, probe, rustFile)
			if again := readLegacy(t, rustFile); !reflect.DeepEqual(stage, again) {
				t.Fatalf("second Rust upgrade changed the v4 store: %v", again)
			}

			want := openUpgrade(t, goFile)
			got := openUpgrade(t, rustFile)
			if !reflect.DeepEqual(want, got) {
				for i := range want {
					if want[i] != got[i] {
						t.Errorf("projection %d:\nGo %s\nRust then Go %s", i, want[i], got[i])
					}
				}
			}
			if !reflect.DeepEqual(stage[1:], got[1:len(stage)]) {
				t.Fatalf("Go reopen changed the Rust-upgraded rows: %v", got[:len(stage)])
			}
			if again := openUpgrade(t, rustFile); !reflect.DeepEqual(got, again) {
				t.Fatal("reopening the Rust-upgraded database changed it")
			}
			t.Log("matched Go-upgraded schema, foreign keys, message/event bytes, members, inbox order and sessions across reopen")
		})
	}
}

func runUpgrade(t *testing.T, probe, file string) {
	t.Helper()
	if out, err := osexec.CommandContext(t.Context(), probe, file).CombinedOutput(); err != nil {
		t.Fatalf("Rust upgrade: %v\n%s", err, out)
	}
}

func seedLegacy(t *testing.T, version int, column string) string {
	t.Helper()
	file := filepath.Join(t.TempDir(), "legacy #?.db")
	db, err := sql.Open("sqlite3", "file:"+url.PathEscape(file))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := db.ExecContext(t.Context(), `
CREATE TABLE agents(id TEXT PRIMARY KEY, data TEXT NOT NULL);
CREATE TABLE threads(id TEXT PRIMARY KEY, agent_id TEXT UNIQUE NOT NULL REFERENCES agents(id), last_read_seq INTEGER NOT NULL DEFAULT 0, last_seq INTEGER NOT NULL DEFAULT 0);
CREATE TABLE events(thread_id TEXT NOT NULL REFERENCES threads(id), seq INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(thread_id,seq));
CREATE TABLE messages(id TEXT PRIMARY KEY, thread_id TEXT NOT NULL REFERENCES threads(id), seq INTEGER NOT NULL, role TEXT NOT NULL, status TEXT NOT NULL, data TEXT NOT NULL, indexing_state TEXT NOT NULL DEFAULT 'pending');
CREATE TABLE jobs(id TEXT PRIMARY KEY REFERENCES messages(id), thread_id TEXT NOT NULL, request TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued');
CREATE TABLE sessions(agent_id TEXT PRIMARY KEY, path TEXT NOT NULL);
INSERT INTO agents VALUES('a','{"id":"a","name":"A"}'),('b','{"id":"b","name":"B"}');
INSERT INTO threads VALUES('a','a',1,9),('b','b',0,1);
INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES
 ('queued','a',9,'user','pending','{"id":"queued","threadID":"a","seq":9,"role":"user","status":"pending","parts":[]}'),
 ('no-event','a',8,'assistant','done','{"id":"no-event","threadID":"a","seq":8,"status":"done"}');
INSERT INTO events VALUES
 ('a',3,'{"seq":3,"type":"message.upsert","messageID":"queued","message":{"id":"queued","seq":9}}'),
 ('a',6,'{"seq":6,"type":"message.upsert","messageID":"queued","message":{"id":"queued","seq":9}}'),
 ('a',7,'{"seq":7,"type":"other","message":{"id":"missing","seq":7}}'),
 ('b',1,'{ "seq":1, "type":"other", "messageID":"queued" }');
INSERT INTO jobs(id,thread_id,request) VALUES('queued','a','{"id":"queued","text":"Keep"}');
INSERT INTO jobs(id,thread_id,request,state) VALUES('no-event','a','{"id":"no-event","text":"Steer"}','steer');
INSERT INTO sessions VALUES('a','individual.jsonl');`); err != nil {
		db.Close()
		t.Fatal(err)
	}
	if version >= 2 {
		// Already backfilled, with deliberate spacing a redundant v2 pass would remove.
		if _, err := db.ExecContext(t.Context(), `
UPDATE messages SET seq=3,data='{ "id":"queued", "threadID":"a", "seq":3, "role":"user", "status":"pending", "parts":[] }' WHERE id='queued';
UPDATE events SET data='{ "seq":3, "type":"message.upsert", "messageID":"queued", "message":{"id":"queued","seq":3} }' WHERE thread_id='a' AND seq=3;
UPDATE events SET data=json_set(data,'$.message.seq',CASE seq WHEN 6 THEN 3 END) WHERE thread_id='a' AND seq IN (6,7);`); err != nil {
			db.Close()
			t.Fatal(err)
		}
	}
	if _, err := db.ExecContext(t.Context(), fmt.Sprintf("PRAGMA user_version=%d", min(version, 2))); err != nil {
		db.Close()
		t.Fatal(err)
	}
	if version >= 3 {
		db.SetMaxOpenConns(1)
		s := &Store{DB: db}
		if err := s.migrateGroups(t.Context()); err != nil {
			db.Close()
			t.Fatal(err)
		}
		if version >= 4 {
			if err := s.migrateRuns(t.Context()); err != nil {
				db.Close()
				t.Fatal(err)
			}
			if _, err := db.ExecContext(t.Context(), column); err != nil {
				db.Close()
				t.Fatal(err)
			}
		}
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	return file
}

func readLegacy(t *testing.T, file string) []string {
	t.Helper()
	db := openRaw(t, file, "ro")
	defer db.Close()
	return upgradeState(t, db)
}

func openUpgrade(t *testing.T, file string) []string {
	t.Helper()
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	return schemaState(t, s.DB)
}

func schemaState(t *testing.T, db *sql.DB) []string {
	t.Helper()
	state := upgradeState(t, db)
	if state[0] != "6" {
		t.Fatalf("schema upgrade did not reach v6: %v", state)
	}
	var schema string
	if err := db.QueryRowContext(t.Context(), `SELECT json_group_array(json_array(type,name,tbl_name,sql))
		FROM (SELECT * FROM sqlite_schema ORDER BY type,name)`).Scan(&schema); err != nil {
		t.Fatal(err)
	}
	return append(state, schema)
}

func upgradeState(t *testing.T, db *sql.DB) []string {
	t.Helper()
	queries := []string{
		`PRAGMA user_version`,
		`SELECT json_group_array(json_array(id,agent_id,lead_agent_id,title,last_read_seq,last_seq)) FROM (SELECT * FROM threads ORDER BY id)`,
		`SELECT json_group_array(json_array(thread_id,agent_id,position)) FROM (SELECT * FROM thread_members ORDER BY thread_id,position)`,
		`SELECT json_group_array(json_array(id,seq,data)) FROM (SELECT * FROM messages ORDER BY id)`,
		`SELECT json_group_array(json_array(thread_id,seq,data)) FROM (SELECT * FROM events ORDER BY thread_id,seq)`,
		`SELECT json_group_array(json_array(id,thread_id,request,state)) FROM (SELECT * FROM jobs ORDER BY id)`,
		`SELECT json_group_array(json_array(agent_id,path)) FROM (SELECT * FROM sessions ORDER BY agent_id)`,
		`SELECT json_group_array(json_array(thread_id,agent_id,path)) FROM (SELECT * FROM group_sessions ORDER BY thread_id,agent_id)`,
		`SELECT json_group_array(json_array(id,delivery,enqueued_seq)) FROM (SELECT * FROM jobs ORDER BY enqueued_seq)`,
	}
	state := make([]string, len(queries))
	for i, query := range queries {
		if err := db.QueryRowContext(t.Context(), query).Scan(&state[i]); err != nil {
			t.Fatalf("%s: %v", query, err)
		}
	}
	rows, err := db.QueryContext(t.Context(), `PRAGMA foreign_key_check`)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	if rows.Next() {
		t.Fatal("upgrade left a broken foreign key")
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return state
}
