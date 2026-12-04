//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"testing"
	"time"
)

// TestRustServeMCP drives the MCP family: the shared registry (register, the
// update that keeps stored values, the sixty-four limit), per-agent bindings
// (hiding, the legacy path, every refusal), the inventories and the status
// probes over a local stdio fixture server — connected, paginated, hidden
// behind a native-only filter, handshake-failed and unreachable — plus the
// broken definition that leaves no agent to read. The dump compares the
// registry rows and the bindings.
func TestRustServeMCP(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	fixture := os.Getenv("POLYMUX_MCP_FIXTURE")
	python, err := exec.LookPath("python3")
	if goBin == "" || rustBin == "" || worker == "" || fixture == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, POLYMUX_OCTET_HOST and POLYMUX_MCP_FIXTURE")
	}
	if err != nil {
		t.Skip("python3 is needed for the MCP fixture server")
	}
	if _, err := os.Stat(fixture); err != nil {
		t.Fatalf("MCP fixture is unreadable: %v", err)
	}
	var reference []any
	var referenceDump string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			// target frames the fixture as the command an MCP client would exec:
			// the transport spawns the command verbatim, so the mode is an arg.
			target := func(mode string) string {
				return `"command":"` + python + `","args":["` + fixture + `","` + mode + `"]`
			}
			seeds := []string{
				`INSERT INTO agents(id,data) VALUES('buddy','{"id":"buddy","name":"Buddy","role":"","model":"m","active":false}')`,
				`INSERT INTO threads(id,agent_id,last_seq) VALUES('buddy','buddy',0)`,
				`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('buddy','buddy',0)`,
				// A definition holding a local-only connection (a legacy one),
				// and one whose mcp field has the wrong shape, which leaves
				// Go's startup without an agent to read.
				`INSERT INTO agent_definitions(agent_id,data) VALUES('buddy','{"agent":{"id":"buddy","name":"Buddy","role":"","model":"m","active":false},"prompt":"assist","tools":[],"skills":[],"mcp":[{"name":"localonly","command":"echo hi"}]}')`,
				`INSERT INTO agent_definitions(agent_id,data) VALUES('assistant','{"agent":{"id":"assistant","name":"Serve probe","role":"","model":"` + evalModel + `","active":false},"prompt":"assist","tools":[]}')`,
			}
			for _, statement := range seeds {
				if _, err := db.Exec(statement); err != nil {
					t.Fatal(err)
				}
			}
			db.Close()
			// The probes run in the agent's own folder, which a Go server has
			// created once a session opened; the seed stands in for that, so a
			// missing folder does not fail every spawn the same hollow way.
			if err := os.MkdirAll(filepath.Join(data, "agents", "assistant"), 0o700); err != nil {
				t.Fatal(err)
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 60 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)

			var step []any
			hideFixture := func(text string) string {
				return strings.ReplaceAll(text, fixture, "FIXTURE")
			}

			// call compares a request's status, content type and cache header
			// and its body, and returns the raw page.
			call := func(label, method, path, body string, want int, origin bool, edits ...func(string) string) string {
				t.Helper()
				request, err := http.NewRequestWithContext(t.Context(), method, process.url+path, strings.NewReader(body))
				if err != nil {
					t.Fatal(err)
				}
				request.Header.Set("Authorization", "Bearer "+owner)
				if origin {
					request.Header.Set("Origin", "https://app.polymux.test")
				}
				resp, err := client.Do(request)
				if err != nil {
					t.Fatal(err)
				}
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				if resp.StatusCode != want {
					t.Fatalf("%s replied HTTP %d, want %d: %s", label, resp.StatusCode, want, page)
				}
				recorded := string(page)
				for _, edit := range edits {
					recorded = edit(recorded)
				}
				step = append(step, map[string]any{
					"label": label, "method": method, "path": path,
					"status": resp.StatusCode, "type": resp.Header.Get("Content-Type"),
					"cache": resp.Header.Get("Cache-Control"), "allow": resp.Header.Get("Allow"),
					"body": recorded,
				})
				return string(page)
			}
			server := func(label, body string, want int, origin ...bool) {
				t.Helper()
				call(label, "POST", "/mcp/servers", body, want, origin != nil, hideFixture)
			}
			bind := func(label, name, body string, want int, origin ...bool) {
				t.Helper()
				call(label, "PATCH", "/agents/assistant/mcp/"+name, body, want, origin != nil, hideFixture)
			}

			// The empty starting state, and the gates that read no store.
			call("servers-initial", "GET", "/mcp/servers", "", 200, false)
			call("servers-head", "HEAD", "/mcp/servers", "", 200, false)
			call("servers-options", "OPTIONS", "/mcp/servers", "", 405, false)
			call("agent-initial", "GET", "/agents/assistant/mcp", "", 200, false)
			call("status-initial", "GET", "/agents/assistant/mcp/status", "", 200, false)
			call("agent-ghost", "GET", "/agents/ghost/mcp", "", 404, false)
			call("status-ghost", "GET", "/agents/ghost/mcp/status", "", 404, false)

			// The setup gates: the name, one target, and no inline secrets.
			server("setup-bad-name", `{"name":"1bad","command":"x"}`, 400)
			server("setup-no-target", `{"name":"fine"}`, 400)
			server("setup-both-targets", `{"name":"fine","command":"x","url":"https://x.test/mcp"}`, 400)
			server("setup-bad-url", `{"name":"fine","url":"https://user@x.test/mcp?x=1"}`, 400)
			server("setup-inline-env", `{"name":"fine","command":"x","env":{"TOKEN":"s"}}`, 400)
			server("setup-browser", `{"name":"fine","command":"x"}`, 403, true)
			server("setup-ok", `{"name":"notes",`+target("ok")+`}`, 200)

			// Bindings on an agent that has none of their own.
			bind("bind-ghost-name", "ghost", `{"enabled":true}`, 404)
			bind("bind-empty", "notes", `{}`, 400)
			bind("bind-unknown-field", "notes", `{"on":true}`, 400)
			bind("bind-browser", "notes", `{"enabled":true}`, 403, true)
			bind("bind-enable", "notes", `{"enabled":true}`, 200)
			bind("bind-hide", "notes", `{"hidden":true}`, 200)
			bind("bind-hidden-enable", "notes", `{"enabled":true}`, 403)
			bind("bind-show", "notes", `{"hidden":false,"enabled":true}`, 200)

			// The registry answers, and an update keeps the stored command.
			call("servers-list", "GET", "/mcp/servers", "", 200, false, hideFixture)
			server("setup-update", `{"name":"notes",`+target("ok")+`,"nativeOnly":true}`, 200)
			call("servers-after-update", "GET", "/mcp/servers", "", 200, false, hideFixture)
			server("setup-replace", `{"name":"notes",`+target("ok")+`}`, 200)

			// The inventory through each binding state, and the legacy path.
			call("agent-enabled", "GET", "/agents/assistant/mcp", "", 200, false, hideFixture)
			bind("bind-disable", "notes", `{"enabled":false}`, 200)
			call("agent-disabled", "GET", "/agents/assistant/mcp", "", 200, false, hideFixture)
			call("legacy-add", "PATCH", "/agents/buddy/mcp/localonly", `{"enabled":true}`, 200, false, hideFixture)
			call("legacy-list", "GET", "/agents/buddy/mcp", "", 200, false, hideFixture)
			call("legacy-status", "GET", "/agents/buddy/mcp/status", "", 200, false)
			call("bind-ghost-agent", "PATCH", "/agents/ghost/mcp/notes", `{"enabled":true}`, 404, false)

			// The probes: connected, paginated, native-only filtered, broken
			// handshakes, and a command that cannot start.
			server("probe-connect", `{"name":"one",`+target("ok")+`}`, 200)
			server("probe-page", `{"name":"two",`+target("page")+`}`, 200)
			server("probe-native", `{"name":"three",`+target("paged")+`,"nativeOnly":true}`, 200)
			server("probe-version", `{"name":"four",`+target("bad-version")+`}`, 200)
			server("probe-init", `{"name":"five",`+target("init-error")+`}`, 200)
			server("probe-tools", `{"name":"six",`+target("tools-error")+`}`, 200)
			server("probe-ghost", `{"name":"seven","command":"definitely-not-here-xyz"}`, 200)
			bind("probe-bind", "one", `{"enabled":true}`, 200)
			bind("probe-bind-two", "two", `{"enabled":true}`, 200)
			bind("probe-bind-three", "three", `{"enabled":true}`, 200)
			bind("probe-bind-four", "four", `{"enabled":true}`, 200)
			bind("probe-bind-five", "five", `{"enabled":true}`, 200)
			bind("probe-bind-six", "six", `{"enabled":true}`, 200)
			bind("probe-bind-seven", "seven", `{"enabled":true}`, 200)
			bind("probe-bind-ghost", "ghost", `{"enabled":true}`, 404)
			// Both servers must really connect, or a shared spawn failure would
			// leave the probe steps comparing nothing but refusals.
			if page := call("status-probes", "GET", "/agents/assistant/mcp/status", "", 200, false, hideFixture); !strings.Contains(page, `"connected":true`) {
				t.Fatalf("no MCP connection probed connected: %s", page)
			}
			bind("probe-hide-three", "three", `{"hidden":true}`, 200)
			call("status-hidden-filtered", "GET", "/agents/assistant/mcp/status", "", 200, false, hideFixture)
			bind("probe-show-three", "three", `{"hidden":false,"enabled":true}`, 200)

			// The sixty-four server limit, and its release. The count comes
			// from the live list so the fill lands exactly on the limit.
			var registry []struct {
				Name string `json:"name"`
			}
			if err := json.Unmarshal([]byte(call("servers-count", "GET", "/mcp/servers", "", 200, false)), &registry); err != nil {
				t.Fatal(err)
			}
			for index := range 63 - len(registry) {
				server("fill-"+strconv.Itoa(index), `{"name":"fill`+strconv.Itoa(index)+`","command":"echo hi"}`, 200)
			}
			// The sixty-fourth name lands; one more finds sixty-three others
			// and the release only rewrites a name that already exists.
			server("edge", `{"name":"edge","command":"echo hi"}`, 200)
			server("limit", `{"name":"over","command":"echo hi"}`, 409)
			server("refill", `{"name":"edge","command":"echo hi","nativeOnly":true}`, 200)
			call("servers-full", "GET", "/mcp/servers", "", 200, false, hideFixture)
			server("cleanup", `{"name":"one",`+target("ok")+`}`, 200)

			db, err = sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			var dump strings.Builder
			rows, err := db.Query(`SELECT 'server:'||name||'|'||data FROM mcp_servers
				UNION ALL SELECT 'bind:'||agent_id||':'||name||'|'||enabled||','||hidden FROM mcp_bindings ORDER BY 1`)
			if err != nil {
				t.Fatal(err)
			}
			for rows.Next() {
				var line string
				if err := rows.Scan(&line); err != nil {
					t.Fatal(err)
				}
				dump.WriteString(hideFixture(line) + "\n")
			}
			if err := rows.Err(); err != nil {
				t.Fatal(err)
			}
			rows.Close()

			if reference == nil {
				reference = step
				referenceDump = dump.String()
				return
			}
			if !reflect.DeepEqual(step, reference) {
				for i := range max(len(step), len(reference)) {
					var got, want any
					if i < len(step) {
						got = step[i]
					}
					if i < len(reference) {
						want = reference[i]
					}
					if !reflect.DeepEqual(got, want) {
						t.Fatalf("step %d differs:\nGo   %+v\nRust %+v", i, want, got)
					}
				}
			}
			if dump.String() != referenceDump {
				t.Fatalf("MCP dumps differ:\nGo   %s\nRust %s", referenceDump, dump.String())
			}
			t.Logf("%d MCP steps and the stored rows matched the Go server", len(step))
		}) {
			return
		}
	}
}
