//go:build unix

package evals

import (
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestZZProbeRoutes(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	type probe struct{ method, path, body string }
	const bad = "{"
	probes := []probe{
		{"GET", "/agents", ""}, {"HEAD", "/agents", ""}, {"PUT", "/agents", bad}, {"DELETE", "/agents", bad},
		{"GET", "/agents/assistant", ""}, {"PUT", "/agents/assistant", bad},
		{"GET", "/agents/assistant/configuration", ""}, {"PATCH", "/agents/assistant/configuration", bad},
		{"PATCH", "/agents/assistant", bad}, {"PATCH", "/agents/assistant/avatar", bad},
		{"GET", "/agents/assistant/proactivity", ""}, {"PATCH", "/agents/assistant/proactivity", bad},
		{"GET", "/agents/assistant/routines", ""}, {"POST", "/agents/assistant/routines", bad},
		{"GET", "/agents/assistant/routines/r1/runs", ""}, {"PATCH", "/agents/assistant/routines/r1", bad},
		{"DELETE", "/agents/assistant/routines/r1", ""},
		{"GET", "/agents/assistant/history/peer1", ""},
		{"GET", "/sidebar", ""}, {"GET", "/sidebar/sources", ""}, {"GET", "/sidebar/sources/s1", ""},
		{"POST", "/sidebar/import", bad},
		{"GET", "/notifications", ""}, {"PUT", "/notifications/device", bad},
		{"GET", "/privacy", ""},
		{"GET", "/settings", ""}, {"PATCH", "/settings", bad},
		{"GET", "/search", ""}, {"GET", "/threads/assistant/search", ""},
		{"GET", "/threads", ""}, {"POST", "/threads", bad}, {"GET", "/threads/assistant", ""}, {"DELETE", "/threads/assistant", bad},
		{"PATCH", "/threads/assistant", bad},
		{"GET", "/threads/assistant/messages", ""}, {"POST", "/threads/assistant/messages", bad},
		{"POST", "/threads/assistant/read", bad},
		{"GET", "/threads/assistant/draft", ""}, {"PUT", "/threads/assistant/draft", bad}, {"DELETE", "/threads/assistant/draft", bad},
		{"PATCH", "/threads/assistant/task", bad},
		{"GET", "/threads/assistant/events", ""}, {"GET", "/threads/assistant/stream", ""},
		{"GET", "/threads/assistant/tool-runs", ""},
		{"GET", "/threads/assistant/activity/1", ""},
		{"POST", "/threads/assistant/stop", bad},
		{"POST", "/threads/assistant/messages/m1/answer", bad},
		{"POST", "/threads/assistant/messages/m1/approval", bad},
		{"POST", "/threads/assistant/messages/m1/credential", bad},
		{"PUT", "/threads/assistant/messages/m1/reaction", bad},
		{"POST", "/threads/assistant/voice", bad},
		{"GET", "/attachments/a1/content", ""}, {"GET", "/attachments/a1/thumbnail", ""}, {"POST", "/attachments", bad},
		{"GET", "/network", ""}, {"GET", "/network/invite", ""},
		{"PATCH", "/network/devices/self", bad}, {"PATCH", "/network/devices/d1", bad},
		{"DELETE", "/network/devices/d1", ""}, {"PUT", "/network/devices/d1/vault-fill", bad},
		{"PUT", "/client", bad}, {"GET", "/client/requests", ""}, {"POST", "/client/requests/r1", bad},
		{"GET", "/maintenance", ""}, {"POST", "/maintenance", bad},
		{"POST", "/triggers/t1/events", bad},
		{"GET", "/speech/live", ""},
		{"GET", "/agents/probe/mcp/status", ""},
		{"GET", "/vault", ""},
		{"DELETE", "/sections/s1", ""}, {"DELETE", "/sidebar/sections/s1", ""},
		{"DELETE", "/threads/assistant", bad}, {"DELETE", "/agents/assistant", bad},
		// The provider family: ghosts and malformed bodies touch no network.
		{"GET", "/providers", ""}, {"HEAD", "/providers", ""}, {"GET", "/providers/options", ""},
		{"PUT", "/providers/order", bad}, {"POST", "/providers", bad},
		{"PATCH", "/providers/ghost", bad}, {"DELETE", "/providers/ghost", ""},
		{"POST", "/providers/ghost/test", ""},
		{"GET", "/providers/ghost/connections", ""}, {"POST", "/providers/ghost/connections", bad},
		{"PATCH", "/providers/ghost/connections/ghost", bad},
		{"DELETE", "/providers/ghost/connections/ghost", ""},
		{"PUT", "/providers/ghost/connections/ghost/key", bad},
		{"POST", "/providers/logins", bad}, {"GET", "/providers/logins/ghost", ""},
		{"POST", "/providers/logins/ghost/answer", bad}, {"DELETE", "/providers/logins/ghost", ""},
		{"GET", "/mcp/servers", ""}, {"POST", "/mcp/servers", bad},
		// The network family beyond the page the device eval already covers.
		{"GET", "/network/move", ""}, {"POST", "/network/move", "{}"}, {"POST", "/network/move/own", bad},
		{"POST", "/network/peers", bad}, {"PUT", "/network/icon", bad},
		{"POST", "/network/devices/ghost/allow", bad}, {"PATCH", "/network/devices/ghost", bad},
		{"PATCH", "/network/devices/self", bad}, {"DELETE", "/network/devices/ghost", ""},
		// Plugins outside the eval's covered set: no artifact, so no download.
		{"PATCH", "/plugins/ghost", `{"chats":[]}`}, {"PUT", "/plugins/ghost/settings", "{}"},
		{"GET", "/plugins/ghost/api/anything", ""}, {"GET", "/plugins/ghost/api/tools", ""},
		{"GET", "/plugins/ghost/api/_host/activity", ""},
		{"PATCH", "/plugins/market", bad}, {"DELETE", "/plugins/layout", ""},
		{"GET", "/transports", ""}, {"POST", "/transports", bad},
	}
	// volatile paths embed random IDs, clocks or ports; compare only the status.
	// TestRustServeNetworkDevices compares the network page itself, masked.
	volatile := map[string]bool{"/maintenance": true, "/network": true, "/network/invite": true, "/network/move": true, "/sidebar": true, "/settings": true, "/speech/live": true}
	urls := map[string]string{}
	owners := map[string]string{}
	var procs []serveProcess
	// Stop inside the body: Go cancels t.Context before cleanups run, and
	// exec.CommandContext would SIGKILL the servers before a cleanup stop.
	defer func() {
		for _, process := range procs {
			process.stop(t)
		}
	}()
	for _, name := range []string{"PiG", "Octet"} {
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
		env := []string{"POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}
		var bin serveBinary
		if name == "Octet" {
			bin = serveBinary{file: absoluteOctetPath(t, rustBin), runtime: name, env: env,
				flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID,
					"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
		} else {
			bin = serveBinary{file: absoluteOctetPath(t, goBin), runtime: name, env: env,
				flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
		}
		process := startServe(t, bin, home, data)
		procs = append(procs, process)
		urls[name] = process.url
		owners[name] = serveOwner(t, data)
	}
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	get := func(name string, p probe) (int, string) {
		req, err := http.NewRequest(p.method, urls[name]+p.path, bodyReader(p.body))
		if err != nil {
			t.Fatal(err)
		}
		req.Header.Set("Authorization", "Bearer "+owners[name])
		res, err := client.Do(req)
		if err != nil {
			return -1, err.Error()
		}
		defer res.Body.Close()
		data, _ := io.ReadAll(io.LimitReader(res.Body, 400))
		return res.StatusCode, compact(string(data))
	}
	for _, p := range probes {
		gs, gb := get("PiG", p)
		rs, rb := get("Octet", p)
		if gs == -1 || rs == -1 {
			t.Logf("  %-6s %-44s skipped (streaming)", p.method, p.path)
			continue
		}
		flag := " "
		if gs != rs || gb != rb && !volatile[p.path] {
			flag = "*"
		}
		t.Logf("%s %-6s %-44s PiG %3d %-60s Octet %3d %s", flag, p.method, p.path, gs, gb, rs, rb)
	}
}

func compact(s string) string {
	out := make([]rune, 0, len(s))
	for _, r := range s {
		if r == '\n' || r == '\r' {
			r = ' '
		}
		out = append(out, r)
	}
	return string(out)
}

func bodyReader(body string) io.Reader {
	if body == "" {
		return nil
	}
	return strings.NewReader(body)
}
