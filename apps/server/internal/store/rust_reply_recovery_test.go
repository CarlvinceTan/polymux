package store

import (
	"encoding/json"
	"errors"
	"os"
	osexec "os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/mattn/go-sqlite3"
)

func TestRustReplyRecoveryParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_RESUME")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_RESUME to the Rust resume_fixture executable")
	}
	saved := filepath.Join(t.TempDir(), "saved.jsonl")
	if err := os.WriteFile(saved, []byte("{}\n"), 0600); err != nil {
		t.Fatal(err)
	}
	goFile, rustFile := seedCrashedReplies(t, saved), seedCrashedReplies(t, saved)
	ctx := t.Context()
	oracle, err := Open(ctx, goFile)
	if err != nil {
		t.Fatal(err)
	}
	defer oracle.Close()
	start := time.Now()
	t.Run("malformed-row", func(t *testing.T) {
		for _, fixture := range []struct {
			dbFile string
			goDB   bool
		}{{goFile, true}, {rustFile, false}} {
			db := openRaw(t, fixture.dbFile, "rw")
			defer db.Close()
			var original string
			if err := db.QueryRow(`SELECT data FROM messages WHERE id='routine'`).Scan(&original); err != nil {
				t.Fatal(err)
			}
			if _, err := db.Exec(`UPDATE messages SET data='<' WHERE id='routine'`); err != nil {
				t.Fatal(err)
			}
			if fixture.goDB {
				var syntax *json.SyntaxError
				if err := oracle.recoverReplies(ctx); !errors.As(err, &syntax) {
					t.Fatalf("Go recovery did not reject malformed reply: %v", err)
				}
			} else {
				out, err := osexec.CommandContext(ctx, probe, rustFile, "recover-replies").CombinedOutput()
				if err != nil || string(out) != "decode\n" {
					t.Fatalf("Rust recovery did not reject malformed reply: %v\n%s", err, out)
				}
			}
			var seq, events, untouched int
			if err := db.QueryRow(`SELECT last_seq,(SELECT count(*) FROM events),
				(SELECT count(*) FROM messages WHERE status='streaming' AND indexing_state='ready')
				FROM threads WHERE id='a'`).Scan(&seq, &events, &untouched); err != nil || seq != 5 || events != 0 || untouched != 4 {
				t.Fatalf("malformed recovery wrote data: seq=%d events=%d untouched=%d: %v", seq, events, untouched, err)
			}
			if _, err := db.Exec(`UPDATE messages SET data=? WHERE id='routine'`, original); err != nil {
				t.Fatal(err)
			}
		}
	})
	for _, step := range []struct {
		name, result, statuses, events, seq string
	}{
		{"partial-failure", "trigger", "", "", "6"},
		{"restart", "recovered", "error,streaming,error,error,done", "blocked,first,routine", "8"},
		{"repeat", "recovered", "error,streaming,error,error,done", "blocked,first,routine", "8"},
	} {
		t.Run(step.name, func(t *testing.T) {
			if step.name == "restart" {
				for _, file := range []string{goFile, rustFile} {
					db := openRaw(t, file, "rw")
					_, err := db.Exec(`DROP TRIGGER fail_reply_recovery`)
					db.Close()
					if err != nil {
						t.Fatal(err)
					}
				}
			}
			err := oracle.recoverReplies(ctx)
			var sqliteErr sqlite3.Error
			switch {
			case step.result == "trigger":
				if !errors.As(err, &sqliteErr) || sqliteErr.ExtendedCode != sqlite3.ErrConstraintTrigger {
					t.Fatalf("Go recovery did not hit trigger: %v", err)
				}
			case err != nil:
				t.Fatal(err)
			}
			out, err := osexec.CommandContext(ctx, probe, rustFile, "recover-replies").CombinedOutput()
			end := time.Now()
			if err != nil || string(out) != step.result+"\n" {
				t.Fatalf("Rust recovery: %v\n%s", err, out)
			}
			snapshot := func(file string) []string {
				db := openRaw(t, file, "ro")
				defer db.Close()
				var state []string
				for _, query := range []struct{ sql, want string }{
					{`SELECT group_concat(status) FROM (SELECT status FROM messages ORDER BY seq)`, step.statuses},
					{`SELECT group_concat(id) FROM (SELECT json_extract(data,'$.messageID') id FROM events ORDER BY id)`, step.events},
					{`SELECT last_seq FROM threads WHERE id='a'`, step.seq},
					{`SELECT json_group_array(json_array(id,seq,status,indexing_state,data)) FROM (SELECT * FROM messages ORDER BY seq)`, ""},
					{`SELECT json_group_array(json_array(id,status,data)) FROM (SELECT * FROM runs ORDER BY id)`, ""},
					{`SELECT count(*) FROM notices`, "0"},
					{`SELECT indexing_state FROM messages WHERE id='resumable'`, "ready"},
					{`SELECT count(*) FROM messages WHERE status='streaming' AND indexing_state!='ready'`, "0"},
					{`SELECT count(*) FROM events WHERE json_extract(data,'$.error.code') IS NOT 'interrupted' OR json_type(data,'$.message.error') IS NOT NULL`, "0"},
				} {
					var got string
					if err := db.QueryRow(query.sql).Scan(&got); err != nil || query.want != "" && got != query.want {
						t.Fatalf("%s: got %q want %q: %v", query.sql, got, query.want, err)
					}
					state = append(state, got)
				}
				rows, err := db.Query(`SELECT data FROM events ORDER BY seq`)
				if err != nil {
					t.Fatal(err)
				}
				defer rows.Close()
				for rows.Next() {
					var raw string
					if err := rows.Scan(&raw); err != nil {
						t.Fatal(err)
					}
					// Previous phases' committed events must stay present too.
					state = append(state, clockJSON(t, raw, start, end))
				}
				if err := rows.Err(); err != nil {
					t.Fatal(err)
				}
				return state
			}
			if goState, rustState := snapshot(goFile), snapshot(rustFile); !slices.Equal(goState, rustState) {
				t.Fatalf("Go recovery %q\nRust recovery %q", goState, rustState)
			}
			t.Logf("matched persisted replies and events through sequence %s", step.seq)
		})
	}
}

func seedCrashedReplies(t *testing.T, saved string) string {
	t.Helper()
	file := filepath.Join(t.TempDir(), "crash.db")
	seedCrashedRepliesAt(t, file, saved)
	return file
}

func seedCrashedRepliesAt(t *testing.T, file, saved string) {
	t.Helper()
	ctx := t.Context()
	s, err := Open(ctx, file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.Register(ctx, []contract.Agent{{ID: "a"}}); err != nil {
		t.Fatal(err)
	}
	if err := s.SaveSession(ctx, "a", "octet:"+saved); err != nil {
		t.Fatal(err)
	}
	for _, trigger := range []string{"message", "routine"} {
		run := contract.Run{ID: trigger, JobID: trigger, ConversationID: "a", AgentID: "a", Trigger: trigger, Status: "running", Attempt: 1}
		if _, err := s.DB.Exec(`INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES(?,?,?,?,?,?)`,
			run.ID, run.JobID, run.ConversationID, run.AgentID, run.Status, inboxJSON(t, run)); err != nil {
			t.Fatal(err)
		}
	}
	for i, id := range strings.Split("first,resumable,blocked,routine,done", ",") {
		m := contract.Message{ID: id, ThreadID: "a", AgentID: new("a"), Role: "assistant", Status: "streaming",
			Seq: int64(i + 1), CreatedAt: publicationTime, Parts: []contract.Part{{Kind: "text", Text: new("Partial <&>")}}}
		switch id {
		case "resumable":
			m.RunID = new("message")
		case "routine":
			m.RunID = new("routine")
		case "blocked":
			m.RunID = new("missing")
		case "done":
			m.Status = "done"
		}
		if _, err := s.DB.Exec(`INSERT INTO messages(id,thread_id,seq,role,status,indexing_state,data) VALUES(?,?,?,?,?,'ready',?)`,
			id, m.ThreadID, m.Seq, m.Role, m.Status, inboxJSON(t, m)); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := s.DB.Exec(`
UPDATE threads SET last_seq=5 WHERE id='a';
CREATE TRIGGER fail_reply_recovery BEFORE INSERT ON events
 WHEN NEW.seq=7
 BEGIN SELECT RAISE(ABORT,'fixture restart failure'); END;`); err != nil {
		t.Fatal(err)
	}
}
