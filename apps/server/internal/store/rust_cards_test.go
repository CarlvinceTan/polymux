package store

import (
	"encoding/json"
	"os"
	osexec "os/exec"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustCardRepairParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_UPGRADE")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_UPGRADE to the Rust upgrade_fixture executable")
	}
	for _, fixture := range []struct {
		name   string
		reject string
		events int
	}{
		{"mixed", "", 4},
		{"focus-rollback", "focus:run", 0},
		{"approval-rollback", "approval:late", 3},
	} {
		t.Run(fixture.name, func(t *testing.T) {
			goFile, rustFile := seedCards(t, fixture.reject), seedCards(t, fixture.reject)
			start := time.Now()
			openCardsGo(t, goFile, fixture.reject != "")
			openCardsRust(t, probe, rustFile, fixture.reject != "")
			end := time.Now()
			want := cardState(t, goFile, start, end, fixture.events)
			got := cardState(t, rustFile, start, end, fixture.events)
			if !reflect.DeepEqual(want, got) {
				t.Fatalf("Go state %q\nRust state %q", want, got)
			}
			openCardsRust(t, probe, rustFile, fixture.reject != "")
			if again := cardState(t, rustFile, start, end, fixture.events); !reflect.DeepEqual(got, again) {
				t.Fatal("second Rust open changed the repaired card state")
			}
			openCardsGo(t, rustFile, fixture.reject != "")
			if again := cardState(t, rustFile, start, end, fixture.events); !reflect.DeepEqual(got, again) {
				t.Fatal("Go reopen changed the repaired card state")
			}
			t.Logf("Go and Rust matched %d durable repair events, unchanged card sequences and reopen behavior", fixture.events)
		})
	}
}

func seedCards(t *testing.T, reject string) string {
	t.Helper()
	file := seedPublication(t)
	db := openRaw(t, file, "rw")
	defer db.Close()
	choice := contract.Part{Kind: "choice", Question: new("Where to start?"),
		Options: []contract.ChoiceOption{{ID: "go", Label: "Go"}}}
	answered := choice
	answered.AnswerID = new("go")
	pending := contract.Part{Kind: "approval", Approval: &contract.Approval{
		Title: "Run this", Status: "pending", AnswerID: new("retained"),
		Options: []contract.ApprovalOption{{ID: "never", Label: "Never", Outcome: "deny"}},
	}}
	makeCard := func(id, role string, agent *string, parts ...contract.Part) contract.Message {
		return contract.Message{ID: id, ThreadID: "a", Role: role, AgentID: agent,
			Status: "done", CreatedAt: publicationTime, Parts: parts}
	}
	agent := new("a")
	first := makeCard("focus:note", "assistant", agent, choice, contract.Part{Kind: "text", Text: new("Still here")})
	quiet := makeCard("focus:run", "assistant", agent, choice, contract.Part{Kind: "text", Text: new("No extra notice")})
	quiet.RunID = new("old-run")
	cards := []contract.Message{
		first, quiet, makeCard("focus:answered", "assistant", agent, answered),
		makeCard("approval:valid", "assistant", agent, pending),
		makeCard("approval:late", "assistant", agent, pending),
		makeCard("approval:no-agent", "assistant", nil, pending),
		makeCard("approval:multi", "assistant", agent, pending, contract.Part{Kind: "text", Text: new("second")}),
		makeCard("approval:wrong-role", "user", agent, pending),
	}
	for i, card := range cards {
		card.Seq = int64(i) + 1
		raw, err := json.Marshal(card)
		if err != nil {
			t.Fatal(err)
		}
		if card.ID == "focus:note" {
			// Older writers could carry fields the typed Go reopen drops.
			raw = injectUnknownCardField(t, raw)
		}
		if _, err := db.ExecContext(t.Context(), `
INSERT INTO messages(id,thread_id,seq,role,status,data,indexing_state) VALUES(?,?,?,?,?,?,'ready')`,
			card.ID, card.ThreadID, card.Seq, card.Role, card.Status, string(raw)); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := db.ExecContext(t.Context(), `UPDATE threads SET last_seq=? WHERE id='a';
INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES('old-run','old-job','a','a','completed','{"trigger":"message"}');
CREATE TABLE repair_fixture_failure(id TEXT PRIMARY KEY);
CREATE TRIGGER repair_fixture_reject BEFORE INSERT ON events
WHEN EXISTS(SELECT 1 FROM repair_fixture_failure WHERE id=json_extract(NEW.data,'$.message.id'))
BEGIN SELECT RAISE(ABORT,'fixture repair failure'); END;`, len(cards)); err != nil {
		t.Fatal(err)
	}
	if reject != "" {
		if _, err := db.ExecContext(t.Context(), `INSERT INTO repair_fixture_failure VALUES(?)`, reject); err != nil {
			t.Fatal(err)
		}
	}
	return file
}

func injectUnknownCardField(t *testing.T, raw []byte) []byte {
	t.Helper()
	const known = `"label":"Go"}`
	result := strings.Replace(string(raw), known, `"label":null,"retiredOption":true}`, 1)
	if result == string(raw) {
		t.Fatal("raw legacy option fixture was not seeded")
	}
	return []byte(result)
}

func openCardsGo(t *testing.T, file string, fails bool) {
	t.Helper()
	s, err := Open(t.Context(), file)
	if err != nil && fails && strings.Contains(err.Error(), "fixture repair failure") {
		return
	}
	if err != nil {
		t.Fatal(err)
	}
	s.Close()
	if fails {
		t.Fatal("Go accepted a trigger-rejected card repair")
	}
}

func openCardsRust(t *testing.T, probe, file string, fails bool) {
	t.Helper()
	out, err := osexec.CommandContext(t.Context(), probe, "--repair-cards", file).CombinedOutput()
	if (err != nil) != fails || fails && !strings.Contains(string(out), "fixture repair failure") {
		t.Fatalf("unexpected Rust repair result: %v\n%s", err, out)
	}
}

func cardState(t *testing.T, file string, start, end time.Time, count int) []string {
	t.Helper()
	db := openRaw(t, file, "ro")
	defer db.Close()
	var counters string
	if err := db.QueryRowContext(t.Context(), `SELECT json_array(
		(SELECT last_seq FROM threads WHERE id='a'),
		(SELECT count(*) FROM events),
		(SELECT count(*) FROM notices),
		(SELECT count(*) FROM push_queue),
		(SELECT count(*) FROM messages WHERE seq<=8)
	)`).Scan(&counters); err != nil {
		t.Fatal(err)
	}
	want := []int{8 + count, count, 0, 0, 8}
	if count > 0 {
		want[2], want[3] = 1, 1
	}
	rawWant, err := json.Marshal(want)
	if err != nil || counters != string(rawWant) {
		t.Fatalf("card repair counters %s, want %s", counters, rawWant)
	}
	state := []string{counters}
	queries := []struct {
		sql   string
		clock bool
	}{
		{`SELECT json_array(id,seq,indexing_state,data) FROM messages ORDER BY seq,id`, false},
		{`SELECT data FROM events ORDER BY seq`, true},
		{`SELECT data FROM notices ORDER BY seq`, true},
		{`SELECT json_array(notice_seq,device_id,state) FROM push_queue ORDER BY notice_seq,device_id`, false},
	}
	for _, query := range queries {
		rows, err := db.QueryContext(t.Context(), query.sql)
		if err != nil {
			t.Fatal(err)
		}
		for rows.Next() {
			var value string
			if err := rows.Scan(&value); err != nil {
				rows.Close()
				t.Fatal(err)
			}
			if query.clock {
				value = clockJSON(t, value, start, end)
			}
			state = append(state, value)
		}
		rows.Close()
		if err := rows.Err(); err != nil {
			t.Fatal(err)
		}
	}
	return state
}
