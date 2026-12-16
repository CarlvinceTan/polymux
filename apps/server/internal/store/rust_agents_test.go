package store

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"errors"
	"os"
	osexec "os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/mattn/go-sqlite3"
)

func TestRustCreateDefinitionParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_AGENTS")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_AGENTS to the Rust agents_fixture executable")
	}
	seed := func() (*Store, string) {
		file := filepath.Join(t.TempDir(), "polymux.db")
		s, err := Open(t.Context(), file)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { s.Close() })
		_, err = s.DB.Exec(`
UPDATE sections SET created_at='2000-01-01T00:00:00Z',updated_at='2000-01-01T00:00:00Z';
INSERT INTO sections VALUES('project','Project',1.5,1,'2000-01-01T00:00:00Z','2000-01-01T00:00:00Z');
INSERT INTO deleted_agents VALUES('deleted','2000-01-01T00:00:00Z');
CREATE TRIGGER fixture_onboarding_failure BEFORE UPDATE ON sidebar_events
 WHEN json_extract(NEW.data,'$.changedThreadIDs[0]')='blocked'
 BEGIN SELECT RAISE(ABORT,'fixture sidebar failure'); END;`)
		if err != nil {
			t.Fatal(err)
		}
		return s, file
	}
	goStore, goFile := seed()
	rustStore, rustFile := seed()
	if err := rustStore.Close(); err != nil {
		t.Fatal(err)
	}
	first := contract.Agent{ID: "first", Name: "First <&>", Role: "Guide", Provider: "test", Model: "model",
		Active: true, Reasoning: "off", Fallback: &contract.AgentFallback{Mode: "off"}}
	firstDefinition := ` {"agent":{"id":"first","name":"First <&>","role":"Guide","provider":"test","model":"model","active":true,"reasoning":"off","fallback":{"mode":"off"}},"prompt":"Explore","tools":["read","write","edit","bash","find","ls"],"skills":["review"],"workspaceSet":true,"avatarShape":" Teardrop ","avatarColor":" CYAN "} `
	step := func(t *testing.T, agent contract.Agent, definition, want string) {
		t.Helper()
		beforeGo, beforeRust := creationRows(t, goFile, false), creationRows(t, rustFile, false)
		err := goStore.CreateDefinition(t.Context(), agent, json.RawMessage(definition), nil, nil, contract.Agent{})
		var sqlErr sqlite3.Error
		outcome := "created"
		switch {
		case errors.Is(err, sql.ErrNoRows):
			outcome = "deleted"
		case errors.As(err, &sqlErr) && sqlErr.ExtendedCode == sqlite3.ErrConstraintPrimaryKey:
			outcome = "duplicate"
		case errors.As(err, &sqlErr) && sqlErr.ExtendedCode == sqlite3.ErrConstraintTrigger:
			outcome = "rollback"
		case err != nil && err.Error() == "invalid agent definition":
			outcome = "invalid"
		case err != nil:
			t.Fatal(err)
		}
		input, err := json.Marshal(map[string]any{"agent": agent, "definition": definition})
		if err != nil {
			t.Fatal(err)
		}
		cmd := osexec.CommandContext(t.Context(), probe, rustFile)
		cmd.Stdin = bytes.NewReader(input)
		out, err := cmd.CombinedOutput()
		if err != nil || outcome != want || strings.TrimSpace(string(out)) != want {
			t.Fatalf("want %q, Go %q, Rust %s: %v", want, outcome, out, err)
		}
		goRows, rustRows := creationRows(t, goFile, true), creationRows(t, rustFile, true)
		for table, goRow := range goRows {
			if !reflect.DeepEqual(goRow, rustRows[table]) {
				t.Fatalf("%s: Go %#v\nRust %#v", table, goRow, rustRows[table])
			}
		}
		if want != "created" {
			afterGo, afterRust := creationRows(t, goFile, false), creationRows(t, rustFile, false)
			for table := range goRows {
				if afterGo[table] != beforeGo[table] || afterRust[table] != beforeRust[table] {
					t.Fatalf("%s changed after %s", table, want)
				}
			}
		}
		t.Logf("%s: Go and Rust matched %s and all durable rows", agent.ID, want)
	}
	step(t, first, firstDefinition, "created")
	rows := creationRows(t, rustFile, false)
	if rows["agent_definitions"] != `[["first",`+jsonString(t, firstDefinition)+`]]` ||
		rows["thread_members"] != `[["first","first",0]]` ||
		rows["messages"] != "0" || rows["notices"] != "0" {
		t.Fatalf("unexpected first-bot storage: %#v", rows)
	}
	step(t, contract.Agent{ID: first.ID, Name: "Replaced"}, `{"agent":{"id":"first","name":"Replaced"}}`, "duplicate")
	step(t, contract.Agent{ID: "blocked", Name: "Blocked"}, `{"agent":{"id":"blocked"}}`, "rollback")
	step(t, contract.Agent{ID: "deleted"}, `{"agent":{"id":"deleted"}}`, "deleted")
	step(t, contract.Agent{ID: "bad"}, `{`, "invalid")
	second := contract.Agent{ID: "second", Name: "Second", Avatar: &contract.AvatarDesign{
		Shape: "star", Color: "bleu", Expression: "neutre", Blocks: []contract.AnimationBlock{},
	}}
	step(t, second, `{"agent":{"id":"second"},"prompt":"","tools":[],"avatarShape":"blob"}`, "created")

	// The runtime supplies a fresh ID. A collision with a non-agent thread,
	// which has no intro job to collide with, must still leave the store alone.
	occupied := openRaw(t, rustFile, "rw")
	defer occupied.Close()
	if _, err := occupied.Exec(`INSERT INTO threads(id,agent_id,title) VALUES('occupied','','Already a chat')`); err != nil {
		t.Fatal(err)
	}
	before := creationRows(t, rustFile, false)
	cmd := osexec.CommandContext(t.Context(), probe, rustFile)
	cmd.Stdin = strings.NewReader(`{"agent":{"id":"occupied","name":"Another bot"},"definition":"{}"}`)
	out, err := cmd.CombinedOutput()
	if err != nil || strings.TrimSpace(string(out)) != "duplicate" {
		t.Fatalf("occupied thread was not refused: %v: %s", err, out)
	}
	if after := creationRows(t, rustFile, false); !reflect.DeepEqual(before, after) {
		t.Fatalf("occupied thread attempt changed persisted rows")
	}
}

func jsonString(t *testing.T, value string) string {
	t.Helper()
	var out bytes.Buffer
	encoder := json.NewEncoder(&out)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(value); err != nil {
		t.Fatal(err)
	}
	return strings.TrimSuffix(out.String(), "\n")
}

func TestRustFirstBotSlot(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_AGENTS")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_AGENTS to the Rust agents_fixture executable")
	}
	file := filepath.Join(t.TempDir(), "polymux.db")
	ctx := t.Context()
	s, err := Open(ctx, file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	check := func() {
		t.Helper()
		agents, err := s.Agents(ctx)
		if err != nil || len(agents) != 1 || agents[0].ID != "first" {
			t.Fatalf("Go reopened the wrong bot roster: %+v (%v)", agents, err)
		}
		var owner string
		if err := s.DB.QueryRow(`SELECT agent_id FROM rust_first_bot WHERE singleton=1`).Scan(&owner); err != nil || owner != "first" {
			t.Fatalf("persisted slot owner = %q (%v)", owner, err)
		}
		if work, err := s.Work(ctx, "created:first"); err != nil ||
			work.Trigger != "created" || work.Message.ThreadID != owner {
			t.Fatalf("slot and queued introduction did not commit together: %+v (%v)", work, err)
		}
	}
	run := func(id, want string, first bool) {
		t.Helper()
		cmd := osexec.CommandContext(ctx, probe, file)
		if first {
			cmd.Args = append(cmd.Args, "--first")
		}
		body, err := json.Marshal(map[string]any{
			"agent":      contract.Agent{ID: id, Name: "Bot"},
			"definition": `{"agent":{"id":"` + id + `","name":"Bot"}}`,
		})
		if err != nil {
			t.Fatal(err)
		}
		cmd.Stdin = bytes.NewReader(body)
		if out, err := cmd.CombinedOutput(); err != nil || strings.TrimSpace(string(out)) != want {
			t.Fatalf("%s: %v: %s, want %q", id, err, out, want)
		}
	}
	if _, err := s.DB.Exec(`CREATE TRIGGER first_slot_fail BEFORE INSERT ON sidebar_events
		BEGIN SELECT RAISE(ABORT,'failed first-bot publish'); END;`); err != nil {
		t.Fatal(err)
	}
	run("rollback", "rollback", true)
	var exists bool
	if err := s.DB.QueryRow(`SELECT EXISTS(SELECT * FROM sqlite_schema WHERE name='rust_first_bot')`).Scan(&exists); err != nil || exists {
		t.Fatalf("failed create claimed the slot (%v)", err)
	}
	if _, err := s.DB.Exec(`DROP TRIGGER first_slot_fail;`); err != nil {
		t.Fatal(err)
	}
	run("first", "created", true)
	check()
	before := creationRows(t, file, false)
	run("second", "occupied", true)
	check()
	if after := creationRows(t, file, false); !reflect.DeepEqual(before, after) {
		t.Fatal("slot refusal changed the store")
	}
	if _, err := s.DB.Exec(`DROP TABLE rust_first_bot;`); err != nil {
		t.Fatal(err)
	}
	run("unexpected", "unowned", true)
	if after := creationRows(t, file, false); !reflect.DeepEqual(before, after) {
		t.Fatal("first-bot mode adopted an unrelated roster")
	}
}

func creationRows(t *testing.T, file string, normalize bool) map[string]any {
	t.Helper()
	db := openRaw(t, file, "ro")
	defer db.Close()
	checks := []struct {
		table, query string
		normalize    bool
	}{
		{"agents", `SELECT json_group_array(json_array(id,json(data))) FROM (SELECT * FROM agents ORDER BY id)`, true},
		{"agent_definitions", `SELECT json_group_array(json_array(agent_id,data)) FROM (SELECT * FROM agent_definitions ORDER BY agent_id)`, false},
		{"threads", `SELECT json_group_array(json_array(id,agent_id,last_seq,last_read_seq,title,lead_agent_id,pinned,pin_order,section_id,section_order))
FROM (SELECT * FROM threads ORDER BY id)`, false},
		{"thread_members", `SELECT json_group_array(json_array(thread_id,agent_id,position)) FROM (SELECT * FROM thread_members ORDER BY thread_id,position)`, false},
		{"jobs", `SELECT json_group_array(json_array(id,thread_id,request,state,delivery,enqueued_seq,json(input))) FROM (SELECT * FROM jobs ORDER BY id)`, true},
		{"runs", `SELECT json_group_array(json_array(id,job_id,thread_id,agent_id,status,json(data))) FROM (SELECT * FROM runs ORDER BY id)`, true},
		{"events", `SELECT json_group_array(json_array(thread_id,seq,json(data))) FROM (SELECT * FROM events ORDER BY thread_id,seq)`, true},
		{"sidebar_events", `SELECT json_group_array(json_array(seq,at,actor_id,json(data))) FROM (SELECT * FROM sidebar_events ORDER BY seq)`, true},
		{"sections", `SELECT json_group_array(json_array(id,name,position,collapsed,created_at,updated_at)) FROM (SELECT * FROM sections ORDER BY position,id)`, false},
		{"messages", `SELECT count(*) FROM messages`, false},
		{"notices", `SELECT count(*) FROM notices`, false},
		{"sidebar_audit", `SELECT count(*) FROM sidebar_audit`, false},
		{"deleted_agents", `SELECT json_group_array(json_array(id,deleted_at)) FROM (SELECT * FROM deleted_agents ORDER BY id)`, false},
		{"sqlite_sequence", `SELECT json_group_array(json_array(name,seq)) FROM (SELECT * FROM sqlite_sequence ORDER BY name)`, false},
	}
	result := make(map[string]any, len(checks))
	for _, check := range checks {
		var raw string
		if err := db.QueryRow(check.query).Scan(&raw); err != nil {
			t.Fatalf("%s: %v", check.table, err)
		}
		if !normalize || !check.normalize {
			result[check.table] = raw
			continue
		}
		var rows [][]any
		if err := json.Unmarshal([]byte(raw), &rows); err != nil {
			t.Fatal(err)
		}
		for _, row := range rows {
			data := row[len(row)-1].(map[string]any)
			switch check.table {
			case "jobs":
				creationTime(t, data["message"].(map[string]any), "createdAt")
			case "runs":
				creationRunTimes(t, data)
			case "events":
				at := creationTime(t, data, "createdAt")
				if !at.Equal(creationRunTimes(t, data["run"].(map[string]any))) {
					t.Fatal("run updatedAt differs from event time")
				}
			case "sidebar_events":
				if at := creationTime(t, data, "createdAt"); at.UnixMilli() != int64(row[1].(float64)) {
					t.Fatal("sidebar event time does not match its at column")
				}
				row[1] = "timestamp"
			}
		}
		result[check.table] = rows
	}
	return result
}

func creationRunTimes(t *testing.T, data map[string]any) time.Time {
	t.Helper()
	stamp, _ := data["createdAt"].(string)
	if len(stamp) != len("2006-01-02T15:04:05.000000000Z") {
		t.Fatalf("run createdAt does not have fixed nanosecond precision: %q", stamp)
	}
	created := creationTime(t, data, "createdAt")
	updated := creationTime(t, data, "updatedAt")
	if updated.Before(created) {
		t.Fatal("run updatedAt precedes createdAt")
	}
	return updated
}

func creationTime(t *testing.T, data map[string]any, key string) time.Time {
	t.Helper()
	stamp, _ := data[key].(string)
	at, err := time.Parse(time.RFC3339Nano, stamp)
	if err != nil || !strings.HasSuffix(stamp, "Z") {
		t.Fatalf("%s: invalid UTC timestamp %q", key, stamp)
	}
	data[key] = "timestamp"
	return at
}
