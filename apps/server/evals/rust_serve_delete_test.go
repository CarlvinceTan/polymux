//go:build unix

package evals

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeDeletions(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []any
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			seedDeletionChat(t, data)
			seedDeletionFiles(t, data)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			if bin.runtime == "PiG" {
				bin.env = append(bin.env, "POLYMUX_AGENTS="+filepath.Join(data, "agents.json"))
			}
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &deleteScript{t: t, client: client, url: process.url, owner: serveOwner(t, data), data: data}
			script.run()
			process.stop(t)
			steps := append(script.steps, map[string]any{"database": deletionSnapshot(t, data)})
			if reference == nil {
				reference = steps
				return
			}
			if !reflect.DeepEqual(steps, reference) {
				for i := range max(len(steps), len(reference)) {
					var got, want any
					if i < len(steps) {
						got = steps[i]
					}
					if i < len(reference) {
						want = reference[i]
					}
					if !reflect.DeepEqual(got, want) {
						t.Fatalf("step %d differs:\nGo   %+v\nRust %+v", i, want, got)
					}
				}
			}
			t.Logf("%d deletion steps matched the Go server", len(steps))
		}) {
			return
		}
	}
}

func seedDeletionChat(t *testing.T, data string) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	_, err = db.DB.ExecContext(t.Context(),
		`INSERT INTO agents(id,data) VALUES('bot','{"id":"bot","name":"Bot","model":"`+evalModel+`"}'),('keeper','{"id":"keeper","name":"Keeper","model":"`+evalModel+`"}');
		 INSERT INTO agent_definitions(agent_id,data) VALUES
		   ('assistant','{"agent":{"id":"assistant","name":"Serve probe","model":"`+evalModel+`"},"prompt":"","tools":[]}'),
	   ('bot','{"agent":{"id":"bot","name":"Bot","model":"`+evalModel+`"},"prompt":"bot","tools":[]}'),
		   ('keeper','{"agent":{"id":"keeper","name":"Keeper","model":"`+evalModel+`"},"prompt":"keeper","tools":[]}');
		 INSERT INTO threads(id,agent_id) VALUES('bot','bot'),('team','bot'),('solo','keeper'),('empty','keeper'),('keeper','keeper');
		 INSERT INTO thread_members(thread_id,agent_id,position) VALUES('bot','bot',0),('team','bot',0),('team','keeper',1),('solo','keeper',0),('keeper','keeper',0);
		 INSERT INTO sessions(agent_id,path) VALUES('bot','session-bot'),('keeper','session-keeper');
		 INSERT INTO group_sessions(thread_id,agent_id,path) VALUES('team','bot','session-team-bot'),('team','keeper','session-team-keeper');
		 INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES
		   ('m1','team',1,'assistant','done','{"parts":[{"attachment":{"id":"att1"}}]}'),
		   ('m2','solo',1,'assistant','done','{"parts":[{"attachment":{"id":"att2"}}]}');
		 INSERT INTO attachments(id,data,path) VALUES('att1','{}','`+filepath.Join(data, "attachments", "att1")+`'),('att2','{}','`+filepath.Join(data, "attachments", "att2")+`');`,
	)
	_ = db.Close()
	if err != nil {
		t.Fatal(err)
	}
}

func seedDeletionFiles(t *testing.T, data string) {
	t.Helper()
	for _, dir := range []string{
		"attachments", "drafts", "media-jobs",
		filepath.Join("groups", "team", "bot", "sessions"),
		filepath.Join("groups", "team", "keeper", "sessions"),
		filepath.Join("agents", "bot", "sessions"),
	} {
		if err := os.MkdirAll(filepath.Join(data, dir), 0700); err != nil {
			t.Fatal(err)
		}
	}
	for _, file := range []string{
		filepath.Join("attachments", "att1"), filepath.Join("attachments", "att1.jpg"),
		filepath.Join("attachments", "att2"), filepath.Join("attachments", "att2.jpg"),
		filepath.Join("groups", "team", "bot", "sessions", "log"), filepath.Join("groups", "team", "bot", "note"),
		filepath.Join("groups", "team", "keeper", "sessions", "log"),
		filepath.Join("drafts", draftName("bot")), filepath.Join("drafts", draftName("team")),
		filepath.Join("agents", "bot", "sessions", "old.jsonl"), filepath.Join("agents", "bot", "keep.txt"),
		filepath.Join("media-jobs", "0123456789abcdef0123456789abcdef.bin"),
		filepath.Join("media-jobs", "ffee0000000000000000000000beef01.bin"),
	} {
		if err := os.WriteFile(filepath.Join(data, file), []byte("seed"), 0600); err != nil {
			t.Fatal(err)
		}
	}
	writeMediaJob(t, data, "0123456789abcdef0123456789abcdef", "bot")
	writeMediaJob(t, data, "ffee0000000000000000000000beef01", "keeper")
}

// draftName is the hashed file name a conversation's draft lives under.
func draftName(id string) string {
	sum := sha256.Sum256([]byte(id))
	return hex.EncodeToString(sum[:]) + ".json"
}

func writeMediaJob(t *testing.T, data, id, owner string) {
	t.Helper()
	body, err := json.Marshal(map[string]string{
		"id": id, "owner": owner, "conversation": "team", "message": "m1",
		"call": "call-1", "kind": "image", "prompt": "seed", "status": "done",
	})
	if err != nil {
		t.Fatal(err)
	}
	err = os.WriteFile(filepath.Join(data, "media-jobs", id+".json"), body, 0600)
	if err != nil {
		t.Fatal(err)
	}
}

type deleteScript struct {
	t      *testing.T
	client *http.Client
	url    string
	owner  string
	data   string
	steps  []any
}

func (s *deleteScript) call(label, path string, want int) {
	s.t.Helper()
	request, err := http.NewRequestWithContext(s.t.Context(), "DELETE", s.url+path, nil)
	if err != nil {
		s.t.Fatal(err)
	}
	request.Header.Set("Authorization", "Bearer "+s.owner)
	resp, err := s.client.Do(request)
	if err != nil {
		s.t.Fatal(err)
	}
	defer resp.Body.Close()
	page, err := io.ReadAll(resp.Body)
	if err != nil {
		s.t.Fatal(err)
	}
	if resp.StatusCode != want {
		s.t.Fatalf("DELETE %s replied HTTP %d, want %d: %s", path, resp.StatusCode, want, page)
	}
	var value any
	if len(page) > 0 {
		if err := json.Unmarshal(page, &value); err != nil {
			value = strings.TrimSpace(string(page))
		}
	}
	s.steps = append(s.steps, map[string]any{"label": label, "value": value})
}

func (s *deleteScript) kept(label, relative string, want bool) {
	s.t.Helper()
	_, err := os.Stat(filepath.Join(s.data, relative))
	if got := err == nil; got != want {
		s.t.Fatalf("%s: %s exists=%v, want %v", label, relative, got, want)
	}
	s.steps = append(s.steps, map[string]any{"label": label, "exists": want})
}

func (s *deleteScript) run() {
	s.call("missing-thread", "/threads/nobody", 404)
	s.call("direct-thread", "/threads/bot", 409)
	s.call("ghost-agent", "/agents/ghost", 200)
	s.call("delete-agent", "/agents/bot", 200)
	s.kept("agent-dir-stays", filepath.Join("agents", "bot"), true)
	s.kept("agent-sessions-gone", filepath.Join("agents", "bot", "sessions"), false)
	s.kept("agent-writings-stay", filepath.Join("agents", "bot", "keep.txt"), true)
	s.kept("agent-draft-gone", filepath.Join("drafts", draftName("bot")), false)
	s.kept("member-sessions-gone", filepath.Join("groups", "team", "bot", "sessions"), false)
	s.kept("member-writings-stay", filepath.Join("groups", "team", "bot", "note"), true)
	s.kept("member-keeper-stays", filepath.Join("groups", "team", "keeper", "sessions", "log"), true)
	s.kept("att-shared-stays", filepath.Join("attachments", "att1"), true)
	s.kept("media-owner-gone", filepath.Join("media-jobs", "0123456789abcdef0123456789abcdef.json"), false)
	s.kept("media-owner-output-gone", filepath.Join("media-jobs", "0123456789abcdef0123456789abcdef.bin"), false)
	s.kept("media-other-stays", filepath.Join("media-jobs", "ffee0000000000000000000000beef01.json"), true)
	s.call("delete-group", "/threads/team", 200)
	s.kept("group-dir-gone", filepath.Join("groups", "team"), false)
	s.kept("group-draft-gone", filepath.Join("drafts", draftName("team")), false)
	s.kept("att-released-gone", filepath.Join("attachments", "att1"), false)
	s.kept("att-thumb-gone", filepath.Join("attachments", "att1.jpg"), false)
	s.kept("att-shared-stays", filepath.Join("attachments", "att2"), true)
	s.call("again-agent", "/agents/bot", 200)
	s.call("again-group", "/threads/team", 404)
	// A one-member thread is a group to the server: its id differs from its agent.
	s.call("solo-group", "/threads/solo", 200)
	s.kept("att-last-gone", filepath.Join("attachments", "att2"), false)
	s.kept("att-thumb-gone", filepath.Join("attachments", "att2.jpg"), false)
}

func deletionSnapshot(t *testing.T, data string) []any {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	queries := [][2]string{
		{"threads", "SELECT id||'|'||agent_id FROM threads ORDER BY 1"},
		{"members", "SELECT thread_id||'/'||agent_id FROM thread_members ORDER BY 1"},
		{"agents", "SELECT id FROM agents ORDER BY 1"},
		{"definitions", "SELECT agent_id FROM agent_definitions ORDER BY 1"},
		{"deleted", "SELECT id FROM deleted_agents ORDER BY 1"},
		{"sessions", "SELECT agent_id||'/'||path FROM sessions ORDER BY 1"},
		{"group-sessions", "SELECT thread_id||'/'||agent_id||'/'||path FROM group_sessions ORDER BY 1"},
		{"messages", "SELECT id FROM messages ORDER BY 1"},
		{"attachments", "SELECT id FROM attachments ORDER BY 1"},
		{"cleanups", "SELECT kind||'/'||target FROM cleanups ORDER BY 1"},
	}
	var found []any
	for _, query := range queries {
		rows, err := db.DB.QueryContext(t.Context(), query[1])
		if err != nil {
			t.Fatal(err)
		}
		var values []string
		for rows.Next() {
			var value string
			if err := rows.Scan(&value); err != nil {
				t.Fatal(err)
			}
			values = append(values, value)
		}
		if err := rows.Err(); err != nil {
			t.Fatal(err)
		}
		rows.Close()
		found = append(found, map[string]any{"table": query[0], "rows": values})
	}
	return found
}
