//go:build unix

package evals

import (
	"bufio"
	"encoding/json"
	"fmt"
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

func TestRustServeSidebarSections(t *testing.T) {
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
				`INSERT INTO threads(id,agent_id) VALUES('work',?);
				 INSERT INTO thread_members(thread_id,agent_id,position) VALUES('work',?,0);
				 INSERT INTO agents(id,data) VALUES('pal','{"id":"pal","name":"Pal","model":"`+evalModel+`"}');
				 INSERT INTO agent_definitions(agent_id,data) VALUES('pal','{"agent":{"id":"pal","name":"Pal","model":"`+evalModel+`"},"prompt":"pal","tools":[]}');
				 INSERT INTO threads(id,agent_id) VALUES('pal','pal');
				 INSERT INTO thread_members(thread_id,agent_id,position) VALUES('pal','pal',0)`, agentID, agentID)
			_ = db.Close()
			if err != nil {
				t.Fatal(err)
			}
			bin.env = append([]string{}, bin.env...)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			if bin.runtime == "PiG" {
				bin.env = append(bin.env, "POLYMUX_AGENTS="+filepath.Join(data, "agents.json"))
			}
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &sidebarScript{t: t, client: client, url: process.url, owner: serveOwner(t, data), ids: map[string]string{}}
			script.run()
			process.stop(t)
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
			t.Logf("%d sidebar steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}

type sidebarScript struct {
	t      *testing.T
	client *http.Client
	url    string
	owner  string
	ids    map[string]string
	steps  []any
}

func (s *sidebarScript) real(path string) string {
	for symbol, value := range s.ids {
		path = strings.ReplaceAll(path, "{"+symbol+"}", value)
	}
	return path
}

func (s *sidebarScript) raw(method, path, body string, want int) any {
	s.t.Helper()
	path = s.real(path)
	body = s.real(body)
	request, err := http.NewRequestWithContext(s.t.Context(), method, s.url+path, strings.NewReader(body))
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
		s.t.Fatalf("%s %s replied HTTP %d, want %d: %s", method, path, resp.StatusCode, want, page)
	}
	var value any
	if len(page) > 0 {
		if err := json.Unmarshal(page, &value); err != nil {
			value = strings.TrimSpace(string(page))
		}
	}
	if allow := resp.Header.Get("Allow"); allow != "" {
		s.steps = append(s.steps, map[string]any{"allow": allow})
	}
	return value
}

func (s *sidebarScript) call(label, method, path, body string, want int) any {
	s.t.Helper()
	value := s.raw(method, path, body, want)
	s.steps = append(s.steps, map[string]any{
		"label":  label,
		"method": method,
		"path":   path,
		"value":  value,
	})
	return value
}

func (s *sidebarScript) create(symbol, body string, want int) {
	s.t.Helper()
	value := s.call("create "+symbol, "POST", "/sections", body, want)
	if want == 201 {
		section, ok := value.(map[string]any)
		if !ok {
			s.t.Fatalf("section create replied %T", value)
		}
		id, _ := section["id"].(string)
		if id == "" {
			s.t.Fatalf("section create replied no id: %v", value)
		}
		s.ids[symbol] = id
	}
}

func (s *sidebarScript) run() {
	s.call("sections", "GET", "/sections", "", 200)
	s.create("S1", `{"name":"Work"}`, 201)
	s.call("reuse", "POST", "/sections", `{"name":"work"}`, 200)
	s.call("trim", "POST", "/sections", `{"name":"  Work  "}`, 200)
	s.call("empty", "POST", "/sections", `{"name":""}`, 400)
	s.call("long", "POST", "/sections", `{"name":"`+strings.Repeat("x", 41)+`"}`, 400)
	s.call("newline", "POST", "/sections", `{"name":"a\nb"}`, 400)
	s.create("S2", `{"name":"Play","afterID":"{S1}"}`, 201)
	s.call("bad-anchor", "POST", "/sections", `{"name":"Games","afterID":"ghost"}`, 400)
	s.call("sections", "GET", "/sections", "", 200)

	s.call("rename", "PATCH", "/sections/{S1}", `{"name":"Work2"}`, 200)
	s.call("taken", "PATCH", "/sections/{S1}", `{"name":"play"}`, 409)
	s.call("collapse", "PATCH", "/sections/{S1}", `{"collapsed":true}`, 200)
	s.call("same", "PATCH", "/sections/{S1}", `{"collapsed":true}`, 200)
	s.call("no-field", "PATCH", "/sections/{S1}", `{}`, 400)
	s.call("unknown", "PATCH", "/sections/{S1}", `{"bogus":1}`, 400)
	s.call("fixed", "PATCH", "/sections/__unassigned__", `{"name":"x"}`, 400)
	s.call("ghost", "PATCH", "/sections/ghost", `{"collapsed":true}`, 404)

	s.call("pin", "PATCH", "/threads/work/placement", `{"pinned":true}`, 200)
	s.call("pin-move", "PATCH", "/threads/work/placement", `{"sectionID":"{S1}"}`, 400)
	s.call("pin-both", "PATCH", "/threads/work/placement", `{"pinned":true,"sectionID":"{S1}"}`, 400)
	s.call("unpin", "PATCH", "/threads/work/placement", `{"pinned":false}`, 200)
	s.call("move", "PATCH", "/threads/work/placement", `{"sectionID":"{S1}"}`, 200)
	s.call("ghost-section", "PATCH", "/threads/work/placement", `{"sectionID":"ghost"}`, 404)
	s.call("number-section", "PATCH", "/threads/work/placement", `{"sectionID":5}`, 400)
	s.call("ghost-thread", "PATCH", "/threads/ghost/placement", `{"pinned":true}`, 404)
	s.call("to-main", "PATCH", "/threads/work/placement", `{"sectionID":null}`, 200)
	s.call("threads", "GET", "/threads", "", 200)
	s.call("sections", "GET", "/sections", "", 200)

	s.call("section-order", "POST", "/sidebar/reorder", `{"kind":"sections","id":"{S2}","beforeID":"{S1}"}`, 200)
	s.call("bad-kind", "POST", "/sidebar/reorder", `{"kind":"bogus","id":"{S2}"}`, 400)
	s.call("both-anchors", "POST", "/sidebar/reorder", `{"kind":"sections","id":"{S1}","beforeID":"{S2}","afterID":"{S2}"}`, 400)
	s.call("ghost-item", "POST", "/sidebar/reorder", `{"kind":"sections","id":"ghost","afterID":"{S1}"}`, 404)
	s.call("wrong-list", "POST", "/sidebar/reorder", `{"kind":"chats","id":"{S2}"}`, 404)
	s.call("chat-order", "POST", "/sidebar/reorder", `{"kind":"chats","id":"assistant","afterID":"work"}`, 200)
	s.create("S4", `{"name":"Trips"}`, 201)
	s.call("move-pal", "PATCH", "/threads/pal/placement", `{"sectionID":"{S4}"}`, 200)
	s.call("chats-missing", "DELETE", "/sections/ghost?chats=1", "", 404)
	s.call("chats-unassigned", "DELETE", "/sections/__unassigned__?chats=1", "", 400)
	s.call("chats-go", "DELETE", "/sections/{S4}?chats=1", "", 200)
	s.call("gone-trips", "DELETE", "/sections/{S4}", "", 404)
	s.call("move-home", "PATCH", "/threads/assistant/placement", `{"sectionID":"{S1}"}`, 200)
	s.call("chats-off", "DELETE", "/sections/{S1}?chats=no", "", 200)
	s.call("threads", "GET", "/threads", "", 200)

	s.call("delete", "DELETE", "/sections/{S2}", "", 200)
	s.call("gone", "DELETE", "/sections/{S2}", "", 404)
	s.call("fixed", "DELETE", "/sections/__unassigned__", "", 400)
	s.call("sections", "GET", "/sections", "", 200)

	const manifest = `{"schemaVersion":1,"source":"grokbot","sections":[{"id":"gx1","name":"Imported","collapsed":false,"threadIDs":["pal"]},{"id":"__agents__","name":"Agents","collapsed":false,"threadIDs":["work"]},{"id":"gx2","name":"Pinned Lane","collapsed":true,"threadIDs":["ghost-chat"]}],"pinnedThreadIDs":["assistant","nobody"]}`
	s.call("import-preview", "POST", "/sidebar/import", `{"manifest":`+manifest+`,"apply":false}`, 200)
	s.call("import-quiet", "GET", "/threads", "", 200)
	s.call("import-apply", "POST", "/sidebar/import", `{"manifest":`+manifest+`,"apply":true}`, 200)
	s.call("import-sections", "GET", "/sections", "", 200)
	s.call("import-threads", "GET", "/threads", "", 200)
	s.call("source-get", "GET", "/sidebar/sources/grokbot", "", 200)
	s.call("source-missing", "GET", "/sidebar/sources/claude", "", 404)
	s.call("import-taken", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[{"id":"gx3","name":"imported","collapsed":false,"threadIDs":[]}],"pinnedThreadIDs":[]},"apply":true}`, 409)
	s.call("import-bad-source", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"claude","sections":[],"pinnedThreadIDs":[]},"apply":true}`, 400)
	s.call("import-no-manifest", "POST", "/sidebar/import", `{"apply":true}`, 400)
	s.call("import-null-sections", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":null,"pinnedThreadIDs":[]},"apply":true}`, 400)
	s.call("import-null-threads", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[{"id":"gx9","name":"Nine","collapsed":false,"threadIDs":null}],"pinnedThreadIDs":[]},"apply":false}`, 400)
	s.call("import-null-collapse", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[{"id":"gx9","name":"Nine","collapsed":null,"threadIDs":[]}],"pinnedThreadIDs":[]},"apply":false}`, 400)
	s.call("import-bad-schema", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":2,"source":"grokbot","sections":[],"pinnedThreadIDs":[]},"apply":false}`, 400)
	s.call("import-empty-id", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[{"id":"","name":"Nine","collapsed":false,"threadIDs":[]}],"pinnedThreadIDs":[]},"apply":false}`, 400)
	s.call("import-fixed-id", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[{"id":"__unassigned__","name":"Nine","collapsed":false,"threadIDs":[]}],"pinnedThreadIDs":[]},"apply":false}`, 400)
	s.call("import-dup-id", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[{"id":"gx9","name":"Nine","collapsed":false,"threadIDs":[]},{"id":"gx9","name":"Tine","collapsed":false,"threadIDs":[]}],"pinnedThreadIDs":[]},"apply":false}`, 400)
	s.call("import-dup-thread", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[{"id":"gx9","name":"Nine","collapsed":false,"threadIDs":["pal"]},{"id":"gy9","name":"Tine","collapsed":false,"threadIDs":["pal"]}],"pinnedThreadIDs":[]},"apply":false}`, 400)
	s.call("import-pinned-twice", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[{"id":"gx9","name":"Nine","collapsed":false,"threadIDs":["pal"]}],"pinnedThreadIDs":["pal"]},"apply":false}`, 400)
	s.call("import-space-name", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[{"id":"gx9","name":" Padded ","collapsed":false,"threadIDs":[]}],"pinnedThreadIDs":[]},"apply":false}`, 400)
	s.call("import-unknown-field", "POST", "/sidebar/import", `{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[],"pinnedThreadIDs":[],"bogus":1},"apply":false}`, 400)

	var bulk strings.Builder
	bulk.WriteString(`{"manifest":{"schemaVersion":1,"source":"grokbot","sections":[`)
	for i := range 30 {
		if i > 0 {
			bulk.WriteString(",")
		}
		fmt.Fprintf(&bulk, `{"id":"bulk%d","name":"Bulk %d","collapsed":false,"threadIDs":[]}`, i, i)
	}
	bulk.WriteString(`],"pinnedThreadIDs":[]},"apply":true}`)
	s.call("import-limit", "POST", "/sidebar/import", bulk.String(), 409)

	s.call("import-reapply", "POST", "/sidebar/import", `{"manifest":`+manifest+`,"apply":true}`, 200)
	s.call("import-stable", "GET", "/sections", "", 200)
	s.call("import-again", "GET", "/threads", "", 200)

	snapshot := s.call("sidebar", "GET", "/sidebar", "", 200)
	cursor, _ := snapshot.(map[string]any)["cursor"].(float64)
	s.call("events", "GET", "/sidebar/events?after=0", "", 200)
	s.call("events-done", "GET", fmt.Sprintf("/sidebar/events?after=%d", int(cursor)), "", 200)

	s.raw("PUT", "/sections", `{}`, 405)
	s.raw("GET", "/sections/{S1}", "", 405)
	s.raw("GET", "/threads/work/placement", "", 405)
	s.raw("POST", "/sidebar/events", `{}`, 405)
	s.raw("GET", "/sidebar/reorder", "", 405)
	s.raw("GET", "/sidebar/import", "", 405)
	s.raw("POST", "/sidebar/sources/grokbot", `{}`, 405)
	s.raw("GET", "/sidebar/sources", "", 404)

	s.stream(int(cursor))
	s.call("sections", "GET", "/sections", "", 200)
}

func (s *sidebarScript) stream(after int) {
	s.t.Helper()
	request, err := http.NewRequestWithContext(s.t.Context(), "GET", fmt.Sprintf("%s/sidebar/stream?after=%d", s.url, after), nil)
	if err != nil {
		s.t.Fatal(err)
	}
	request.Header.Set("Authorization", "Bearer "+s.owner)
	resp, err := s.client.Do(request)
	if err != nil {
		s.t.Fatal(err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != 200 || !strings.HasPrefix(resp.Header.Get("Content-Type"), "text/event-stream") {
		s.t.Fatalf("sidebar stream replied HTTP %d (%s)", resp.StatusCode, resp.Header.Get("Content-Type"))
	}
	s.create("S3", `{"name":"Streamed"}`, 201)
	frame := map[string]any{}
	scanner := bufio.NewScanner(resp.Body)
	for scanner.Scan() {
		line := scanner.Text()
		switch {
		case strings.HasPrefix(line, "id: "):
			frame["id"] = line[4:]
		case strings.HasPrefix(line, "event: "):
			frame["event"] = line[7:]
		case strings.HasPrefix(line, "data: "):
			var event any
			if err := json.Unmarshal([]byte(line[6:]), &event); err != nil {
				s.t.Fatal(err)
			}
			frame["data"] = event
			s.steps = append(s.steps, map[string]any{"label": "frame", "value": frame})
			return
		}
	}
	s.t.Fatalf("no sidebar stream frame arrived: %v", scanner.Err())
}

func maskSidebar(value any, ids map[string]string) any {
	switch typed := value.(type) {
	case map[string]any:
		masked := map[string]any{}
		for key, item := range typed {
			if key == "createdAt" || key == "updatedAt" {
				continue
			}
			masked[key] = maskSidebar(item, ids)
		}
		return masked
	case []any:
		masked := make([]any, 0, len(typed))
		for _, item := range typed {
			masked = append(masked, maskSidebar(item, ids))
		}
		return masked
	case string:
		for symbol, id := range ids {
			if typed == id {
				return "<" + symbol + ">"
			}
		}
		return typed
	default:
		return value
	}
}
