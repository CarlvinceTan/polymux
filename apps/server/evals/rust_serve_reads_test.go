//go:build unix

package evals

import (
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeReads(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []any
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			skills := absoluteOctetPath(t, t.TempDir())
			skill := filepath.Join(skills, "note.md")
			if err := os.WriteFile(skill, []byte("# skill body"), 0600); err != nil {
				t.Fatal(err)
			}
			huge := filepath.Join(skills, "huge.md")
			if err := os.WriteFile(huge, []byte(strings.Repeat("x", 65537)), 0600); err != nil {
				t.Fatal(err)
			}
			db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
			if err != nil {
				t.Fatal(err)
			}
			events := func(seq int, data string) string {
				return `INSERT INTO events(thread_id,seq,data) VALUES('assistant',` + strconv.Itoa(seq) + `,'` + data + `')`
			}
			for _, statement := range []string{
				events(1, `{"seq":1,"conversationID":"assistant","type":"activity","createdAt":"2026-12-01T00:00:00Z","payload":{"kind":"skill.read","verb":"read","objectID":"/absent/note.md","objectLabel":"Absent","iconOrAgentID":"a","at":"2026-12-01T00:00:00Z"}}`),
				events(2, `{"seq":2,"conversationID":"assistant","type":"activity","createdAt":"2026-12-01T00:00:00Z","payload":{"kind":"file.open","verb":"open","objectID":"/tmp/x","objectLabel":"X","iconOrAgentID":"a","at":"2026-12-01T00:00:00Z"}}`),
				events(3, `{"seq":3,"conversationID":"assistant","type":"activity","createdAt":"2026-12-01T00:00:00Z","payload":{"kind":"memory.write","verb":"wrote","objectID":"note","objectLabel":"Note","iconOrAgentID":"a","at":"2026-12-01T00:00:00Z"}}`),
				events(4, `{"seq":4,"conversationID":"assistant","type":"activity","createdAt":"2026-12-01T00:00:00Z","payload":{"kind":"skill.read","verb":"read","objectID":"`+skill+`","objectLabel":"Note","iconOrAgentID":"a","at":"2026-12-01T00:00:00Z"}}`),
				events(5, `{"seq":5,"conversationID":"assistant","type":"activity","agentID":"assistant","createdAt":"2026-12-01T00:00:00Z","payload":{"kind":"memory.write","verb":"wrote","objectID":"gone","objectLabel":"Gone","iconOrAgentID":"a","at":"2026-12-01T00:00:00Z"}}`),
				events(6, `{"seq":6,"conversationID":"assistant","type":"activity","createdAt":"2026-12-01T00:00:00Z","payload":{"kind":"subagent.run","verb":"ran","objectID":"child1","objectLabel":"Child","iconOrAgentID":"a","at":"2026-12-01T00:00:00Z"}}`),
				events(7, `{"seq":7,"conversationID":"assistant","type":"activity","createdAt":"2026-12-01T00:00:00Z"}`),
				events(8, `{"seq":8,"conversationID":"assistant","type":"message","createdAt":"2026-12-01T00:00:00Z","payload":{"kind":"skill.read","verb":"read","objectID":"/tmp/x","objectLabel":"X","iconOrAgentID":"a","at":"2026-12-01T00:00:00Z"}}`),
				events(10, `{"seq":10,"conversationID":"assistant","type":"activity","createdAt":"2026-12-01T00:00:00Z","payload":{"kind":"skill.read","verb":"read","objectID":"`+huge+`","objectLabel":"Huge","iconOrAgentID":"a","at":"2026-12-01T00:00:00Z"}}`),
				events(11, `{"seq":99,"conversationID":"assistant","type":"activity","createdAt":"2026-12-01T00:00:00Z","payload":{"kind":"skill.read","verb":"read","objectID":"`+skill+`","objectLabel":"Note","iconOrAgentID":"a","at":"2026-12-01T00:00:00Z"}}`),
				events(13, `{"seq":13,"conversationID":"assistant","type":"activity","createdAt":"2026-12-01T00:00:00Z","payload":{"kind":"skill.read","verb":"read","objectID":"note.md","objectLabel":"Relative","iconOrAgentID":"a","at":"2026-12-01T00:00:00Z"}}`),
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('c1','assistant',1,'assistant','done','{"id":"c1","threadID":"assistant","role":"assistant","status":"done","parts":[{"text":"first"}],"runID":"child1"}')`,
				`INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('c2','assistant',2,'assistant','done','{"id":"c2","threadID":"assistant","role":"assistant","status":"done","parts":[{"attachment":{"name":"a.txt","extractedText":"body"}}],"runID":"child1"}')`,
			} {
				if _, err := db.DB.ExecContext(t.Context(), statement); err != nil {
					t.Fatal(err)
				}
			}
			if err := db.Close(); err != nil {
				t.Fatal(err)
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &sidebarScript{t: t, client: client, url: process.url, owner: serveOwner(t, data), ids: map[string]string{}}

			script.raw("GET", "/threads/assistant/activity/abc", "", 400)
			script.raw("GET", "/threads/assistant/activity/0", "", 400)
			script.call("activity-absent-skill", "GET", "/threads/assistant/activity/1", "", 404)
			script.call("activity-kind", "GET", "/threads/assistant/activity/2", "", 400)
			script.call("activity-memory-no-agent", "GET", "/threads/assistant/activity/3", "", 404)
			script.call("activity-skill", "GET", "/threads/assistant/activity/4", "", 200)
			script.call("activity-memory", "GET", "/threads/assistant/activity/5", "", 200)
			script.call("activity-subagent", "GET", "/threads/assistant/activity/6", "", 200)
			script.call("activity-null-payload", "GET", "/threads/assistant/activity/7", "", 404)
			script.call("activity-wrong-type", "GET", "/threads/assistant/activity/8", "", 404)
			script.call("activity-size", "GET", "/threads/assistant/activity/10", "", 413)
			script.call("activity-seq-mismatch", "GET", "/threads/assistant/activity/11", "", 404)
			script.call("activity-gap", "GET", "/threads/assistant/activity/12", "", 404)
			script.call("activity-relative", "GET", "/threads/assistant/activity/13", "", 404)
			script.call("search-empty", "GET", "/threads/assistant/search", "", 200)
			script.call("search-query", "GET", "/threads/assistant/search?q=hello", "", 200)
			script.call("search-long", "GET", "/threads/assistant/search?q="+strings.Repeat("a", 2049), "", 400)
			script.call("search-absent", "GET", "/threads/absent/search", "", 404)
			script.call("speech-live", "GET", "/speech/live", "", 409)
			script.call("vault", "GET", "/vault", "", 200)
			invite := func(label, path string) {
				value := script.call(label, "GET", path, "", 200)
				if body, ok := value.(map[string]any); ok {
					for key := range body {
						switch key {
						case "token":
							body[key] = "<token>"
						case "url":
							body[key] = "<url>"
						}
					}
				}
			}
			invite("invite", "/network/invite")
			invite("invite-peer", "/network/invite?role=peer")
			invite("invite-keeper", "/network/invite?role=keeper")
			for i, step := range script.steps {
				script.steps[i] = maskSidebar(step, script.ids)
			}
			if reference == nil {
				reference = script.steps
				return
			}
			if !reflect.DeepEqual(script.steps, reference) {
				for i := range max(len(script.steps), len(reference)) {
					var got, want any
					if i < len(script.steps) {
						got = script.steps[i]
					}
					if i < len(reference) {
						want = reference[i]
					}
					if !reflect.DeepEqual(got, want) {
						t.Fatalf("step %d differs:\nGo   %+v\nRust %+v", i, want, got)
					}
				}
			}
			t.Logf("%d read steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}
