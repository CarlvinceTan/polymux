//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

// TestRustServeMCPHTTP compares status probes of Streamable HTTP MCP servers
// (JSON and SSE replies, session ids, pagination) and filled secret headers,
// plus the live speech gates.
func TestRustServeMCPHTTP(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}

	var mu sync.Mutex
	authorized := map[string]bool{}
	fixture := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mode := strings.TrimPrefix(r.URL.Path, "/")
		if r.Method != http.MethodPost {
			w.WriteHeader(http.StatusMethodNotAllowed)
			return
		}
		if mode == "secret" || mode == "foreign" {
			if r.Header.Get("Authorization") != "Bearer tok-123" {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			mu.Lock()
			authorized[mode] = true
			mu.Unlock()
		}
		var request struct {
			ID     any    `json:"id"`
			Method string `json:"method"`
			Params struct {
				Cursor string `json:"cursor"`
			} `json:"params"`
		}
		if json.NewDecoder(r.Body).Decode(&request) != nil || request.ID == nil {
			w.WriteHeader(http.StatusAccepted)
			return
		}
		var result any
		switch request.Method {
		case "initialize":
			w.Header().Set("Mcp-Session-Id", "session-1")
			result = map[string]any{"protocolVersion": "2025-06-18", "capabilities": map[string]any{"tools": map[string]any{}}, "serverInfo": map[string]any{"name": "fixture", "version": "1"}}
		case "tools/list":
			if r.Header.Get("Mcp-Session-Id") != "session-1" {
				w.WriteHeader(http.StatusNotFound)
				return
			}
			tool := func(name string) map[string]any {
				return map[string]any{"name": name, "inputSchema": map[string]any{"type": "object"}}
			}
			if request.Params.Cursor == "" {
				result = map[string]any{"tools": []any{tool("first"), tool("browser_open")}, "nextCursor": "two"}
			} else {
				result = map[string]any{"tools": []any{tool("second")}}
			}
		default:
			result = map[string]any{}
		}
		page, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": request.ID, "result": result})
		if mode == "sse" {
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprintf(w, "event: message\ndata: %s\n\n", page)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.Write(page)
	}))
	defer fixture.Close()

	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID, "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			mu.Lock()
			clear(authorized)
			mu.Unlock()
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			card := func(id, name, origin string) string {
				return `INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('` + id + `','peer1',0,'assistant','done','{"id":"` + id + `","threadID":"peer1","role":"assistant","agentID":"peer1","parts":[{"kind":"credential","credential":{"name":"` + name + `","label":"` + name + `","kind":"api","origin":"` + origin + `","header":"Authorization","scheme":"Bearer","status":"pending"}}],"createdAt":"2026-01-01T00:00:00Z","status":"done","seq":0}')`
			}
			for _, statement := range []string{
				`INSERT INTO agents(id,data) VALUES('peer1','{"id":"peer1","name":"Peer","role":"","model":"m","active":false}')`,
				`INSERT INTO threads(id,agent_id,last_seq) VALUES('peer1','peer1',0)`,
				`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('peer1','peer1',0)`,
				`INSERT INTO agent_definitions(agent_id,data) VALUES('peer1','{"agent":{"id":"peer1","name":"Peer","role":"","model":"m","active":false},"prompt":"assist","tools":[],"mcp":[{"name":"secret","url":"` + fixture.URL + `/secret","headers":{"Authorization":"Bearer {{secret:own}}"}},{"name":"foreign","url":"` + fixture.URL + `/foreign","headers":{"Authorization":"Bearer {{secret:other}}"}}]}')`,
				card("c-own", "own", fixture.URL),
				card("c-other", "other", "https://api.example"),
			} {
				if _, err := db.Exec(statement); err != nil {
					t.Fatal(err)
				}
			}
			db.Close()
			if err := os.MkdirAll(filepath.Join(data, "agents", "peer1"), 0o700); err != nil {
				t.Fatal(err)
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)

			var steps []string
			call := func(label, method, path, body string, want int, headers ...string) string {
				t.Helper()
				request, err := http.NewRequestWithContext(t.Context(), method, process.url+path, strings.NewReader(body))
				if err != nil {
					t.Fatal(err)
				}
				request.Header.Set("Authorization", "Bearer "+owner)
				for i := 0; i+1 < len(headers); i += 2 {
					request.Header.Set(headers[i], headers[i+1])
				}
				response, err := client.Do(request)
				if err != nil {
					t.Fatal(err)
				}
				defer response.Body.Close()
				page, err := io.ReadAll(response.Body)
				if err != nil {
					t.Fatal(err)
				}
				if response.StatusCode != want {
					t.Fatalf("%s replied HTTP %d, want %d: %s", label, response.StatusCode, want, page)
				}
				return string(page)
			}
			record := func(label, page string) {
				steps = append(steps, label+" "+strings.ReplaceAll(page, fixture.URL, "FIXTURE"))
			}

			for _, id := range []string{"c-own", "c-other"} {
				call(id, "POST", "/threads/peer1/messages/"+id+"/credential", `{"value":"tok-123"}`, 200)
			}
			add := func(name, mode, extra string) {
				call("add-"+name, "POST", "/mcp/servers", `{"name":"`+name+`","url":"`+fixture.URL+"/"+mode+`"`+extra+`}`, 200)
				call("bind-"+name, "PATCH", "/agents/peer1/mcp/"+name, `{"enabled":true}`, 200)
			}
			add("plain", "json", "")
			add("stream", "sse", "")
			add("native", "json", `,"nativeOnly":true`)

			page := call("status", "GET", "/agents/peer1/mcp/status", "", 200)
			if !strings.Contains(page, `"connected":true`) {
				t.Fatalf("nothing connected: %s", page)
			}
			record("status", page)
			mu.Lock()
			record("authorized", fmt.Sprint(authorized["secret"], authorized["foreign"]))
			if !authorized["secret"] || authorized["foreign"] {
				t.Errorf("secret headers reached %v", authorized)
			}
			mu.Unlock()

			record("speech-browser", call("speech-browser", "GET", "/speech/live", "", 403, "Origin", "https://app.polymux.test"))
			record("speech-keyless", call("speech-keyless", "GET", "/speech/live", "", 409))

			if reference == nil {
				reference = steps
				return
			}
			if strings.Join(steps, "\n") != strings.Join(reference, "\n") {
				t.Fatalf("differs:\nGo\n%s\nRust\n%s", strings.Join(reference, "\n"), strings.Join(steps, "\n"))
			}
		}) {
			return
		}
	}
}
