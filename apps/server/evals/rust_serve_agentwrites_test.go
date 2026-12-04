//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
)

// TestRustServeAgentWrites drives the agent profile, configuration and avatar
// writes. Buddy carries an agent, definition with a listed fallback, thread
// and membership so both servers hold one actor; assistant takes the same
// seed as the route probe. The steps compare every status, error code,
// message and success body, and the dumps compare the stored definition and
// profile documents and the recorded activity afterwards.
func TestRustServeAgentWrites(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	skill := "/tmp/polymux-eval-skill.md"
	if err := os.WriteFile(skill, []byte("# Skill\n"), 0600); err != nil {
		t.Fatal(err)
	}
	defer os.Remove(skill)
	defaultPrompt, err := json.Marshal(map[string]string{"prompt": agentruntime.DefaultPrompt})
	if err != nil {
		t.Fatal(err)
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
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			seeds := []string{
				`INSERT INTO agents(id,data) VALUES('buddy','{"id":"buddy","name":"Buddy & Co","role":"side","model":"m","active":false}')`,
				`INSERT INTO threads(id,agent_id,last_seq) VALUES('buddy','buddy',0)`,
				`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('buddy','buddy',0)`,
				`INSERT INTO agent_definitions(agent_id,data) VALUES('buddy','{"agent":{"id":"buddy","name":"Buddy & Co","role":"side","model":"m","active":false,"fallback":{"mode":"custom","models":[{"provider":"ghost","model":"g1","reasoning":"low"}]}},"prompt":"assist","tools":[],"skills":[]}')`,
				`INSERT INTO agent_definitions(agent_id,data) VALUES('assistant','{"agent":{"id":"assistant","name":"Serve probe","role":"","model":"` + evalModel + `","active":false},"prompt":"assist","tools":[]}')`,
			}
			for _, statement := range seeds {
				if _, err := db.Exec(statement); err != nil {
					t.Fatal(err)
				}
			}
			db.Close()
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)

			var step []any

			// call compares a request's status, cache header and raw body.
			call := func(label, method, path, body string, want int, origin bool) {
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
				step = append(step, map[string]any{
					"label": label, "method": method, "path": path,
					"status": resp.StatusCode, "cache": resp.Header.Get("Cache-Control"),
					"body": string(page),
				})
			}

			// The configuration patch ladder.
			call("config-bad-json", "PATCH", "/agents/assistant/configuration", "{bad", 400, false)
			call("config-unknown", "PATCH", "/agents/assistant/configuration", `{"nope":1}`, 400, false)
			call("config-empty", "PATCH", "/agents/assistant/configuration", "{}", 400, false)
			call("config-tools-bad", "PATCH", "/agents/assistant/configuration", `{"tools":["grep"]}`, 400, false)
			call("config-tools-dup", "PATCH", "/agents/assistant/configuration", `{"tools":["read","read"]}`, 400, false)
			call("config-ws-relative", "PATCH", "/agents/assistant/configuration", `{"workspace":"relative/path"}`, 400, false)
			call("config-ws-control", "PATCH", "/agents/assistant/configuration", `{"workspace":"/tmp/a\nb"}`, 400, false)
			call("config-skills-count", "PATCH", "/agents/assistant/configuration", `{"skills":["`+strings.Repeat(`","/tmp/s`, 64)+`"]}`, 400, false)
			call("config-skills-relative", "PATCH", "/agents/assistant/configuration", `{"skills":["notes.md"]}`, 400, false)
			call("config-skills-text", "PATCH", "/agents/assistant/configuration", `{"skills":["/tmp/polymux-eval-x.txt"]}`, 400, false)
			call("config-skills-missing", "PATCH", "/agents/assistant/configuration", `{"skills":["/tmp/polymux-missing-skill.md"]}`, 400, false)
			call("config-ghost", "PATCH", "/agents/ghost/configuration", `{"workspace":"/tmp/repo"}`, 404, false)
			call("config-browser", "PATCH", "/agents/assistant/configuration", `{"workspace":"/tmp/repo"}`, 403, true)
			call("config-ws", "PATCH", "/agents/assistant/configuration", `{"workspace":"  /private/tmp/polymux-eval-repo  "}`, 200, false)
			call("config-tools", "PATCH", "/agents/assistant/configuration", `{"tools":["read","bash"]}`, 200, false)
			call("config-skills", "PATCH", "/agents/assistant/configuration", `{"skills":["`+skill+`"]}`, 200, false)
			call("config-two", "PATCH", "/agents/assistant/configuration", `{"workspace":"/private/tmp/polymux-eval-repo2","tools":["ls"]}`, 200, false)
			call("config-clear", "PATCH", "/agents/assistant/configuration", `{"workspace":""}`, 200, false)

			// The avatar design gates.
			call("avatar-bad-json", "PATCH", "/agents/buddy/avatar", "{bad", 400, false)
			call("avatar-unknown", "PATCH", "/agents/buddy/avatar", `{"shape":"cercle","nope":1}`, 400, false)
			call("avatar-shape", "PATCH", "/agents/buddy/avatar", `{"shape":"nope","color":"encre","expression":"neutre"}`, 400, false)
			call("avatar-state", "PATCH", "/agents/buddy/avatar", `{"shape":"cercle","color":"encre","expression":"neutre","blocks":[{"id":"b1","state":"fly","duration":2}]}`, 400, false)
			call("avatar-dup-id", "PATCH", "/agents/buddy/avatar", `{"shape":"cercle","color":"encre","expression":"neutre","blocks":[{"id":"b1","state":"idle","duration":2},{"id":"b1","state":"sleep","duration":2}]}`, 400, false)
			call("avatar-empty-id", "PATCH", "/agents/buddy/avatar", `{"shape":"cercle","color":"encre","expression":"neutre","blocks":[{"id":" ","state":"idle","duration":2}]}`, 400, false)
			call("avatar-low", "PATCH", "/agents/buddy/avatar", `{"shape":"cercle","color":"encre","expression":"neutre","blocks":[{"id":"b1","state":"idle","duration":0.5}]}`, 400, false)
			call("avatar-alert", "PATCH", "/agents/buddy/avatar", `{"shape":"cercle","color":"encre","expression":"neutre","blocks":[{"id":"b1","state":"alert","duration":1.9}]}`, 400, false)
			call("avatar-high", "PATCH", "/agents/buddy/avatar", `{"shape":"cercle","color":"encre","expression":"neutre","blocks":[{"id":"b1","state":"orbit","duration":10.1}]}`, 400, false)
			call("avatar-cap", "PATCH", "/agents/buddy/avatar", `{"shape":"cercle","color":"encre","expression":"neutre","blocks":[`+strings.Repeat(`{"id":"b","state":"idle","duration":2},`, 200)+`{"id":"last","state":"idle","duration":2}]}`, 400, false)
			call("avatar-ghost-invalid", "PATCH", "/agents/ghost/avatar", `{"shape":"nope"}`, 400, false)
			call("avatar-ghost", "PATCH", "/agents/ghost/avatar", `{"shape":"cercle","color":"encre","expression":"neutre"}`, 404, false)

			// The profile edit gates.
			call("agent-bad-json", "PATCH", "/agents/buddy", "{bad", 400, false)
			call("agent-unknown", "PATCH", "/agents/buddy", `{"taskDelegation":true}`, 400, false)
			call("agent-name-blank", "PATCH", "/agents/buddy", `{"name":"  "}`, 400, false)
			call("agent-name-long", "PATCH", "/agents/buddy", `{"name":"`+strings.Repeat("n", 129)+`"}`, 400, false)
			call("agent-role-long", "PATCH", "/agents/buddy", `{"role":"`+strings.Repeat("r", 257)+`"}`, 400, false)
			call("agent-prompt-long", "PATCH", "/agents/buddy", `{"prompt":"`+strings.Repeat("p", 64001)+`"}`, 400, false)
			call("agent-ws-relative", "PATCH", "/agents/buddy", `{"workspace":"tmp/x"}`, 400, false)
			call("agent-ws-control", "PATCH", "/agents/buddy", `{"workspace":"/tmp/a\nb"}`, 200, false)
			call("agent-reasoning-bad", "PATCH", "/agents/buddy", `{"reasoning":"mega"}`, 400, false)
			call("agent-model-alone", "PATCH", "/agents/buddy", `{"model":"x"}`, 400, false)
			call("agent-provider-alone", "PATCH", "/agents/buddy", `{"provider":"p"}`, 400, false)
			call("agent-model-blank", "PATCH", "/agents/buddy", `{"model":" ","provider":""}`, 400, false)
			call("agent-model-ghost", "PATCH", "/agents/buddy", `{"model":"x","provider":"ghost"}`, 400, false)
			call("agent-fallback-mode", "PATCH", "/agents/buddy", `{"fallback":{"mode":"random"}}`, 400, false)
			call("agent-fallback-many", "PATCH", "/agents/buddy", `{"fallback":{"mode":"custom","models":[`+strings.Repeat(`{"provider":"ghost","model":"g1","reasoning":""},`, 8)+`{"provider":"ghost","model":"g9","reasoning":""}]}}`, 400, false)
			call("agent-fallback-reasoning", "PATCH", "/agents/buddy", `{"fallback":{"mode":"custom","models":[{"provider":"ghost","model":"g1","reasoning":"mega"}]}}`, 400, false)
			call("agent-fallback-unlisted", "PATCH", "/agents/buddy", `{"fallback":{"mode":"custom","models":[{"provider":"ghost","model":"nope","reasoning":""}]}}`, 400, false)
			call("agent-fallback-dup", "PATCH", "/agents/buddy", `{"fallback":{"mode":"custom","models":[{"provider":"ghost","model":"g1","reasoning":""},{"provider":"ghost","model":"g1","reasoning":"low"}]}}`, 400, false)
			call("agent-ghost", "PATCH", "/agents/ghost", `{"name":"X"}`, 404, false)

			// The accepted edits: every success body and the reads that
			// follow them.
			call("avatar-whole", "PATCH", "/agents/buddy/avatar", `{"shape":"cercle","color":"encre","expression":"neutre","followCursor":true,"animates":true,"playSequence":true,"blocks":[{"id":"b1","state":"idle","duration":2.5},{"id":"b2","state":"alert","duration":2},{"id":"b3","state":"swirl","duration":1.3}]}`, 200, false)
			call("avatar-none", "PATCH", "/agents/buddy/avatar", `{"shape":"galet","color":"rose","expression":"curieux","followCursor":false,"animates":false,"playSequence":false}`, 200, false)
			call("avatar-browser", "PATCH", "/agents/buddy/avatar", `{"shape":"star","color":"bleu","expression":"hilare","followCursor":false,"animates":true,"playSequence":false}`, 200, true)
			call("agent-rename", "PATCH", "/agents/buddy", `{"name":"  Renamed & Co  ","role":" lead "}`, 200, false)
			call("agent-prompt", "PATCH", "/agents/buddy", `{"prompt":" Do the thing "}`, 200, false)
			call("agent-prompt-clear", "PATCH", "/agents/buddy", `{"prompt":"   "}`, 200, false)
			call("agent-prompt-default", "PATCH", "/agents/buddy", string(defaultPrompt), 200, false)
			call("agent-fallback", "PATCH", "/agents/buddy", `{"fallback":{"mode":"off","models":[{"provider":"ghost","model":"g1","reasoning":"off"}]}}`, 200, false)
			call("agent-fallback-empty", "PATCH", "/agents/buddy", `{"fallback":{"mode":"auto"}}`, 200, false)
			call("agent-model-set", "PATCH", "/agents/buddy", `{"model":"x-model","provider":""}`, 200, false)
			call("agent-reasoning", "PATCH", "/agents/buddy", `{"reasoning":"low"}`, 200, false)
			call("agent-ws", "PATCH", "/agents/buddy", `{"workspace":" /private/tmp/polymux-eval-repo "}`, 200, false)
			call("agent-model-clear", "PATCH", "/agents/buddy", `{"model":"","provider":""}`, 200, false)
			call("buddy-edit", "GET", "/agents/buddy", "", 200, false)
			call("buddy-edit-config", "GET", "/agents/buddy/configuration", "", 200, false)
			call("buddy-profile", "GET", "/agents/buddy", "", 200, false)
			call("config-get", "GET", "/agents/assistant/configuration", "", 200, false)
			call("buddy-config", "GET", "/agents/buddy/configuration", "", 200, false)
			call("config-options", "OPTIONS", "/agents/assistant/configuration", "", 405, false)
			call("avatar-options", "OPTIONS", "/agents/buddy/avatar", "", 405, false)
			call("agent-options", "OPTIONS", "/agents/buddy", "", 405, false)

			db, err = sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			var dump strings.Builder
			rows, err := db.Query(`SELECT 'definition:'||agent_id||'|'||data FROM agent_definitions
				UNION ALL SELECT 'event:'||printf('%06d',seq)||'|'||json_extract(data,'$.type')||'|'||COALESCE(json_extract(data,'$.payload.kind'),'') FROM events WHERE thread_id IN ('assistant','buddy')
				UNION ALL SELECT 'profile:'||id||'|'||data FROM agents WHERE id IN ('assistant','buddy') ORDER BY 1`)
			if err != nil {
				t.Fatal(err)
			}
			for rows.Next() {
				var line string
				if err := rows.Scan(&line); err != nil {
					t.Fatal(err)
				}
				dump.WriteString(line + "\n")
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
				t.Fatalf("agent dumps differ:\nGo   %s\nRust %s", referenceDump, dump.String())
			}
			t.Logf("%d agent-write steps and the stored documents matched the Go server", len(step))
		}) {
			return
		}
	}
}
