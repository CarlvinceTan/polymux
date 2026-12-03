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

func TestRustServeAgentsList(t *testing.T) {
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
			db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
			if err != nil {
				t.Fatal(err)
			}
			_, err = db.DB.ExecContext(t.Context(),
				`INSERT INTO agent_definitions(agent_id,data)
				 VALUES('assistant','{"agent":{"id":"assistant","name":"Assistant","role":"","model":"`+evalModel+`","active":false},"prompt":"assist","tools":[]}')`)
			if err != nil {
				t.Fatal(err)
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

			script.call("list", "GET", "/agents", "", 200)
			script.call("list-head-body", "HEAD", "/agents", "", 200)
			script.call("profile", "GET", "/agents/"+agentID, "", 200)
			script.call("profile-encoded", "GET", "/agents/assi%73tant", "", 200)
			script.raw("GET", "/agents/%FF", "", 404)
			script.raw("GET", "/agents/absent", "", 404)
			script.raw("GET", "/agents/absent/configuration", "", 404)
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
			t.Logf("%d agent list steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}
