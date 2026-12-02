package store

import (
	"bytes"
	"encoding/json"
	"os"
	osexec "os/exec"
	"reflect"
	"regexp"
	"slices"
	"strings"
	"testing"
	"time"
)

type mergeStep struct {
	Source string `json:"source"`
	Name   string `json:"name"`
	From   string `json:"from"`
	To     string `json:"to"`
}

func TestRustMergeParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_DB_MERGE")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_DB_MERGE to the Rust merge_fixture executable")
	}
	goFile, rustFile := seedMergeTarget(t), seedMergeTarget(t)
	incoming, collision, missing, project, recovered := seedMergeSources(t)
	sources := []string{incoming, collision, missing, project, recovered}
	var sourceBytes [][]byte
	for _, source := range sources {
		raw, err := os.ReadFile(source)
		if err != nil {
			t.Fatal(err)
		}
		sourceBytes = append(sourceBytes, raw)
	}
	steps := []mergeStep{
		{incoming, "Studio", "/old/data", "/new/data"},
		{incoming, "Studio", "", ""},
		{collision, "Collision", "", ""},
		{missing, "Missing", "", ""},
		{project, "Project", "", ""},
		{recovered, "Recovered", "", ""},
		{From: "/rés", To: "/never-used"},
		{From: "/new/data", To: "/result"},
	}
	start := time.Now()
	expected := mergeGo(t, goFile, steps)
	actual := mergeRust(t, probe, rustFile, steps)
	end := time.Now()
	if !reflect.DeepEqual(expected, actual) {
		t.Fatalf("Go merge %s\nRust merge %s", expected, actual)
	}
	want, got := mergeState(t, goFile, start, end), mergeState(t, rustFile, start, end)
	if !reflect.DeepEqual(want, got) {
		t.Fatalf("Go persisted rows %q\nRust persisted rows %q", want, got)
	}
	for i, source := range sources {
		after, err := os.ReadFile(source)
		if err != nil || !bytes.Equal(sourceBytes[i], after) {
			t.Fatalf("source database changed: %s: %v", source, err)
		}
	}
	t.Log("matched merge rules, workspace import, schedule parking, path rebase, rollback on four conflicts, and connection reuse; source files unchanged")
}

func seedMergeTarget(t *testing.T) string {
	t.Helper()
	s, path := mergeStore(t)
	seedMerge(t, s, "a1", "Coach")
	exec(t, s, `
INSERT INTO sections(id,name,position,created_at,updated_at) VALUES('s2','Work',1,'2026-01-01','2026-01-01');
INSERT INTO plugins VALUES('canvas','{"version":"target"}');
INSERT INTO projects VALUES('shared','Target project','');
INSERT INTO mcp_servers VALUES('shared','{"value":"target"}');
INSERT INTO deleted_agents VALUES('shared','2026-01-01');
INSERT INTO attachments VALUES('local','{}','/old/data/attachments/local');`)
	if err := s.Close(); err != nil {
		t.Fatal(err)
	}
	return path
}

func seedMergeSources(t *testing.T) (string, string, string, string, string) {
	t.Helper()
	s, path := mergeStore(t)
	seedMerge(t, s, "b1", "Coach")
	seedMerge(t, s, "b2", "Scout")
	exec(t, s, `
INSERT INTO sections(id,name,position,collapsed,created_at,updated_at) VALUES('s1','Work',1,1,'2026-01-01','2026-01-01');
UPDATE threads SET section_id='s1' WHERE id='b2';
INSERT INTO thread_members VALUES('b1','b1',0);
INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m1','b1',1,'user','done','{"id":"m1"}');
INSERT INTO messages_fts(message_id,thread_id,body) VALUES('m1','b1','needle');
INSERT INTO routines(id,agent_id,next_at,data) VALUES('r1','b1',100,'{"status":"active"}');
INSERT INTO triggers(id,agent_id,data) VALUES('t1','b1','{"enabled":true}');
INSERT INTO proactivity(agent_id,next_at,data) VALUES('b1',100,'{"enabled":true}');
INSERT INTO tasks(id,agent_id,thread_id,status,next_at,data) VALUES('sleeping','b1','b1','sleeping',200,'{"status":"sleeping"}');
INSERT INTO attachments VALUES('f1','{}','/old/data/attachments/f1'),('utf','{}','/rés/attachments/utf');
INSERT INTO notices(thread_id,notice_key,data) VALUES('b1','k','{}');
INSERT INTO sessions VALUES('b1','foreign-session');
INSERT INTO cleanups VALUES('group','foreign-cleanup');
INSERT INTO plugins VALUES('canvas','{}'),('foreign','{}');
INSERT INTO plugin_chats VALUES('canvas','b1'),('foreign','b2');
INSERT INTO projects VALUES('shared','Source project',''),('unique','New project','');
INSERT INTO project_members VALUES('shared','b1');
INSERT INTO mcp_servers VALUES('shared','{"value":"source"}');
INSERT INTO deleted_agents VALUES('shared','2026-01-02');
ALTER TABLE attachments RENAME TO old_attachments;
CREATE TABLE attachments(path TEXT NOT NULL,id TEXT PRIMARY KEY,data TEXT NOT NULL);
INSERT INTO attachments(path,id,data) SELECT path,id,data FROM old_attachments;
DROP TABLE old_attachments;`)
	if err := s.Close(); err != nil {
		t.Fatal(err)
	}
	dupe, collision := mergeStore(t)
	seedMerge(t, dupe, "import-first", "Other")
	seedMerge(t, dupe, "a1", "Duplicate")
	if err := dupe.Close(); err != nil {
		t.Fatal(err)
	}
	old, missing := mergeStore(t)
	seedMerge(t, old, "missing-column", "Old")
	exec(t, old, `ALTER TABLE agent_definitions RENAME COLUMN data TO old_data`)
	if err := old.Close(); err != nil {
		t.Fatal(err)
	}
	member, project := mergeStore(t)
	seedMerge(t, member, "project-member", "Project member")
	exec(t, member, `INSERT INTO projects VALUES('source-only','Source project','');
INSERT INTO project_members VALUES('source-only','project-member');`)
	if err := member.Close(); err != nil {
		t.Fatal(err)
	}
	good, recovered := mergeStore(t)
	seedMerge(t, good, "after-failures", "Recovered")
	if err := good.Close(); err != nil {
		t.Fatal(err)
	}
	return path, collision, missing, project, recovered
}

func mergeGo(t *testing.T, file string, steps []mergeStep) string {
	t.Helper()
	s, err := Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	var results []any
	for _, step := range steps {
		if step.Source == "" {
			if err := s.Rebase(t.Context(), step.From, step.To); err != nil {
				t.Fatal(err)
			}
			results = append(results, "rebased")
			continue
		}
		merged, err := s.Merge(t.Context(), step.Source, step.Name, step.From, step.To)
		switch {
		case err == nil:
			results = append(results, merged)
		case strings.HasPrefix(err.Error(), "the section name"):
			results = append(results, "section")
		case strings.HasPrefix(err.Error(), "merge "):
			table, _, _ := strings.Cut(strings.TrimPrefix(err.Error(), "merge "), ":")
			results = append(results, "table:"+table)
		default:
			t.Fatal(err)
		}
	}
	want := []any{Merged{Bots: 2, Chats: 2}, "section", "table:agents", "table:agent_definitions",
		"table:project_members", Merged{Bots: 1, Chats: 1}, "rebased", "rebased"}
	if !reflect.DeepEqual(results, want) {
		t.Fatalf("Go did not exercise planned outcomes: %+v", results)
	}
	rules := MergeRules()
	slices.Sort(rules)
	data, err := json.Marshal(map[string]any{"results": results, "rules": rules})
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

func mergeRust(t *testing.T, probe, file string, steps []mergeStep) string {
	t.Helper()
	input, err := json.Marshal(steps)
	if err != nil {
		t.Fatal(err)
	}
	cmd := osexec.CommandContext(t.Context(), probe, file)
	cmd.Stdin = bytes.NewReader(input)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("Rust merge: %v\n%s", err, out)
	}
	return strings.TrimSpace(string(out))
}

func mergeState(t *testing.T, file string, start, end time.Time) []string {
	t.Helper()
	db := openRaw(t, file, "ro")
	defer db.Close()
	for _, name := range []string{"Studio", "Recovered"} {
		var id, created, updated string
		if err := db.QueryRowContext(t.Context(), `SELECT id,created_at,updated_at FROM sections WHERE name=?`, name).Scan(&id, &created, &updated); err != nil {
			t.Fatal(err)
		}
		if ok, err := regexp.MatchString(`^merged-[0-9a-f]{24}$`, id); err != nil || !ok {
			t.Fatalf("invalid merged section ID %q", id)
		}
		stamp, err := time.Parse(time.RFC3339, created)
		if err != nil || created != updated || stamp.Unix() < start.Unix() || stamp.Unix() > end.Unix() {
			t.Fatalf("invalid merged section timestamps %q, %q", created, updated)
		}
	}
	var result []string
	for _, query := range []string{
		`SELECT json_group_array(json_array(id,data)) FROM (SELECT * FROM agents ORDER BY id)`,
		`SELECT json_group_array(json_array(agent_id,data)) FROM (SELECT * FROM agent_definitions ORDER BY agent_id)`,
		`SELECT json_group_array(json_array(id,name,position,collapsed)) FROM (SELECT * FROM sections WHERE id NOT LIKE 'merged-%' ORDER BY id)`,
		`SELECT json_group_array(json_array(name,position,collapsed)) FROM (SELECT * FROM sections WHERE id LIKE 'merged-%' ORDER BY name)`,
		`SELECT json_group_array(json_array(t.id,s.name)) FROM (SELECT * FROM threads ORDER BY id) t JOIN sections s ON s.id=t.section_id`,
		`SELECT json_group_array(json_array(id,path,data)) FROM (SELECT * FROM attachments ORDER BY id)`,
		`SELECT json_group_array(message_id) FROM messages_fts WHERE messages_fts MATCH 'needle'`,
		`SELECT json_array((SELECT data FROM routines),(SELECT data FROM triggers),(SELECT data FROM proactivity),(SELECT data FROM tasks))`,
		`SELECT json_array((SELECT next_at FROM routines),(SELECT next_at FROM proactivity),(SELECT next_at FROM tasks),(SELECT status FROM tasks))`,
		`SELECT json_group_array(json_array(slug,name)) FROM (SELECT * FROM projects ORDER BY slug)`,
		`SELECT json_group_array(json_array(slug,agent_id)) FROM (SELECT * FROM project_members ORDER BY slug,agent_id)`,
		`SELECT json_array((SELECT data FROM mcp_servers),(SELECT deleted_at FROM deleted_agents))`,
		`SELECT json_group_array(json_array(name,thread_id)) FROM (SELECT * FROM plugin_chats ORDER BY name,thread_id)`,
		`SELECT json_array((SELECT count(*) FROM plugins),(SELECT count(*) FROM notices),(SELECT count(*) FROM sessions),(SELECT count(*) FROM cleanups))`,
		`SELECT count(*) FROM pragma_foreign_key_check`,
		`SELECT json_group_array(json_array(message_id,thread_id,body))
		 FROM (SELECT message_id,thread_id,body FROM messages_fts ORDER BY message_id,thread_id,body)`,
	} {
		var value string
		if err := db.QueryRowContext(t.Context(), query).Scan(&value); err != nil {
			t.Fatalf("%s: %v", query, err)
		}
		result = append(result, value)
	}
	if result[3] != `[["Recovered",4.0,0],["Studio",3.0,0]]` || result[5] != `[["f1","/result/attachments/f1","{}"],["local","/result/attachments/local","{}"],["utf","/rés/attachments/utf","{}"]]` ||
		result[13] != "[1,0,0,0]" || result[14] != "0" || result[15] != `[["m1","b1","needle"]]` {
		t.Fatalf("merge did not exercise expected state: %q", result)
	}
	return result
}
