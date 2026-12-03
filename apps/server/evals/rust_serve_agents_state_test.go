//go:build unix

package evals

import (
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeAgentsState(t *testing.T) {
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
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
			if err != nil {
				t.Fatal(err)
			}
			for _, statement := range []string{
				`INSERT INTO agent_definitions(agent_id,data) VALUES('assistant','{"agent":{"id":"assistant","name":"Assistant","role":"","model":"` + evalModel + `","active":false},"prompt":"assist","tools":["read","write"],"skills":["polymux"],"workspace":"/w/assistant","mcp":[{"name":"local"}]}')`,
				`INSERT INTO agents(id,data) VALUES('peer1','{"id":"peer1","name":"Peer","role":"","model":"","active":false}')`,
				`INSERT INTO threads(id,agent_id) VALUES('peer1','peer1')`,
				`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('peer1','peer1',0)`,
				`INSERT INTO agent_definitions(agent_id,data) SELECT 'peer1','{"agent":{"id":"peer1","name":"Peer","role":"","model":"","active":false},"prompt":"peer","tools":[]}'`,
				`INSERT INTO proactivity(agent_id,next_at,data) VALUES('assistant',4102444800,'{"enabled":true,"intervalSeconds":60,"nextAt":"2100-01-01T00:00:00Z"}')`,
				`INSERT INTO routines(id,agent_id,data) VALUES('r-active','assistant','{"at":"","intervalSeconds":600,"status":"active","createdAt":"2026-12-01T00:00:00Z","id":"r-active","agentID":"assistant","trigger":"interval","prompt":"check"}')`,
				`INSERT INTO routines(id,agent_id,data) VALUES('r-done','assistant','{"at":"2026-12-02T00:00:00Z","status":"finished","createdAt":"2026-12-01T00:00:00Z","id":"r-done","agentID":"assistant","trigger":"once","prompt":"was","timezone":"Asia/Singapore","crons":["0 9 * * *"]}')`,
				`INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES('run1','job1','assistant','assistant','finished','{"id":"run1","routineID":"r-active","status":"finished","summary":"checked","createdAt":"2026-12-02T00:00:00Z","finishedAt":"2026-12-02T00:01:00Z"}')`,
				`INSERT INTO mcp_servers(name,data) VALUES('shared','{}')`,
				`INSERT INTO mcp_bindings(agent_id,name,enabled,hidden) VALUES('assistant','shared',1,0),('assistant','local',1,1),('assistant','ghost',0,0)`,
			} {
				if _, err := db.DB.ExecContext(t.Context(), statement); err != nil {
					t.Fatal(err)
				}
			}
			if err := db.Close(); err != nil {
				t.Fatal(err)
			}
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &sidebarScript{t: t, client: client, url: process.url, owner: serveOwner(t, data), ids: map[string]string{}}

			script.call("configuration", "GET", "/agents/assistant/configuration", "", 200)
			script.call("configuration-head", "HEAD", "/agents/assistant/configuration", "", 200)
			script.raw("GET", "/agents/absent/configuration", "", 404)
			script.call("proactivity", "GET", "/agents/assistant/proactivity", "", 200)
			script.call("proactivity-absent", "GET", "/agents/absent/proactivity", "", 404)
			script.call("routines", "GET", "/agents/assistant/routines", "", 200)
			script.call("runs", "GET", "/agents/assistant/routines/r-active/runs", "", 200)
			script.call("runs-empty", "GET", "/agents/assistant/routines/r-nope/runs", "", 200)
			script.call("history", "GET", "/agents/assistant/history/peer1", "", 200)
			script.raw("GET", "/agents/assistant/history/peer1?before=abc", "", 400)
			script.raw("GET", "/agents/assistant/history/peer1?before=-2", "", 400)
			script.call("history-before", "GET", "/agents/assistant/history/peer1?before=5", "", 200)
			script.raw("GET", "/agents/assistant/history/absent", "", 404)
			script.call("mcp", "GET", "/agents/assistant/mcp", "", 200)
			script.call("mcp-status", "GET", "/agents/assistant/mcp/status", "", 200)
			script.raw("GET", "/agents/probe/mcp/status", "", 404)
			script.call("cancel", "DELETE", "/agents/assistant/routines/r-done", "", 200)
			script.raw("DELETE", "/agents/assistant/routines/r-nope", "", 404)
			script.call("routines-after", "GET", "/agents/assistant/routines", "", 200)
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
			t.Logf("%d agent state steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}
