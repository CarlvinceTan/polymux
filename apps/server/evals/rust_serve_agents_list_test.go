//go:build unix

package evals

import (
	"net/http"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeAgentsList(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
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
				 VALUES('assistant','{"agent":{"id":"assistant","name":"Assistant","model":"`+evalModel+`"},"prompt":"assist","tools":[]}')`)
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

			// List and profile bodies stay out of scope until the startup stored-agent
			// reconcile lands: Go rewrites seeded agents there. Status parity only;
			// raw fails the run for either binary on a wrong status.
			script.raw("GET", "/agents", "", 200)
			script.raw("HEAD", "/agents", "", 200)
			script.raw("GET", "/agents/"+agentID, "", 200)
			script.raw("GET", "/agents/assi%73tant", "", 200)
			script.raw("GET", "/agents/%FF", "", 404)
			script.raw("GET", "/agents/absent", "", 404)
			script.raw("GET", "/agents/absent/configuration", "", 404)
			t.Log("agent list surface matched the Go server on status")
		}) {
			return
		}
	}
}
