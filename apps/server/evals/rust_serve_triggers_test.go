//go:build unix

package evals

import (
	"encoding/json"
	"io"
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

// TestRustServeTriggerIngest drives the adapter-facing event route: accepted
// events queue deterministic job ids, replays return the stored job, conflicts
// answer 500, and the enabled, source, member-cap and text bounds refuse with
// Go's 400. The trigger agents have no definitions, so neither runtime claims
// the seeded jobs and the thread reads stay comparable.
func TestRustServeTriggerIngest(t *testing.T) {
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
			db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
			if err != nil {
				t.Fatal(err)
			}
			seed := func(statement string) {
				if _, err := db.DB.ExecContext(t.Context(), statement); err != nil {
					t.Fatal(err)
				}
			}
			seed(`INSERT INTO agents(id,data) VALUES('peer1','{"id":"peer1","name":"Peer","role":"","model":"` + evalModel + `","active":false}')`)
			seed(`INSERT INTO agents(id,data) VALUES('nobody','{"id":"nobody","name":"Nobody","role":"","model":"` + evalModel + `","active":false}')`)
			seed(`INSERT INTO threads(id,agent_id,title) VALUES('peer1','peer1','Peer chat')`)
			seed(`INSERT INTO triggers(id,agent_id,data) VALUES('t1','assistant','{"id":"t1","agentID":"assistant","source":"webhook","prompt":"Handle the event.","enabled":true}')`)
			seed(`INSERT INTO triggers(id,agent_id,data) VALUES('t2','assistant','{"id":"t2","agentID":"assistant","source":"webhook","prompt":"Handle it.","enabled":false}')`)
			seed(`INSERT INTO triggers(id,agent_id,data) VALUES('t3','nobody','{"id":"t3","agentID":"nobody","source":"webhook","prompt":"Capped.","enabled":true}')`)
			seed(`INSERT INTO triggers(id,agent_id,data) VALUES('t4','peer1','{"id":"t4","agentID":"peer1","source":"webhook","prompt":"Ship it.","enabled":true}')`)
			for count := 1; count <= 32; count++ {
				seed(`INSERT INTO jobs(id,thread_id,request,state) VALUES('cap` + strconv.Itoa(count) + `','nobody','{}','done')`)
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

			// The accept path: the job id derives from the trigger and event
			// ids, so both servers must reply byte-identically.
			script.call("accept", "POST", "/triggers/t4/events", `{"id":"e1","source":"webhook","text":"Deploy finished"}`, 200)
			script.call("conflict", "POST", "/triggers/t4/events", `{"id":"e1","source":"webhook","text":"Different payload"}`, 500)
			script.call("replay", "POST", "/triggers/t4/events", `{"id":"e1","source":"webhook","text":"Deploy finished"}`, 200)
			script.call("accept-two", "POST", "/triggers/t4/events", `{"id":"e2","source":"webhook","text":"Rollback ready"}`, 200)
			script.call("chats", "GET", "/threads", "", 200)

			// The gates: unknown bindings and disabled, foreign-source or
			// saturated triggers all answer through Go's paths.
			script.call("unknown", "POST", "/triggers/t9/events", `{"id":"e1","source":"webhook","text":"hi"}`, 500)
			script.call("disabled", "POST", "/triggers/t2/events", `{"id":"e1","source":"webhook","text":"hi"}`, 400)
			script.call("source", "POST", "/triggers/t1/events", `{"id":"e1","source":"github","text":"hi"}`, 400)

			// The saturation cap runs last: the seeded jobs flip from done to
			// queued over an idle second connection, a state the serve
			// startup gate already accepted them as.
			filler, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
			if err != nil {
				t.Fatal(err)
			}
			if _, err := filler.DB.ExecContext(t.Context(), `UPDATE jobs SET state='queued' WHERE thread_id='nobody'`); err != nil {
				t.Fatal(err)
			}
			if err := filler.Close(); err != nil {
				t.Fatal(err)
			}
			script.call("capped", "POST", "/triggers/t3/events", `{"id":"e1","source":"webhook","text":"hi"}`, 400)

			// Bounds mirror Store.Ingest's checks.
			script.call("empty-id", "POST", "/triggers/t4/events", `{"id":"","source":"webhook","text":"hi"}`, 400)
			script.call("long-id", "POST", "/triggers/t4/events", `{"id":"`+strings.Repeat("i", 257)+`","source":"webhook","text":"hi"}`, 400)
			script.call("empty-source", "POST", "/triggers/t4/events", `{"id":"e9","source":"","text":"hi"}`, 400)
			script.call("long-source", "POST", "/triggers/t4/events", `{"id":"e9","source":"`+strings.Repeat("s", 129)+`","text":"hi"}`, 400)
			script.call("empty-text", "POST", "/triggers/t4/events", `{"id":"e9","source":"webhook","text":""}`, 400)
			script.call("blank-text", "POST", "/triggers/t4/events", `{"id":"e9","source":"webhook","text":"  \t "}`, 400)
			script.call("long-text", "POST", "/triggers/t4/events", `{"id":"e9","source":"webhook","text":"`+strings.Repeat("t", 16385)+`"}`, 400)

			// The decoder still answers first for malformed documents, while
			// nulls leave Go's zero value and fail the bounds.
			script.call("broken", "POST", "/triggers/t4/events", `{`, 400)
			script.call("array", "POST", "/triggers/t4/events", `[]`, 400)
			script.call("unknown-field", "POST", "/triggers/t4/events", `{"nope":1}`, 400)
			script.call("wrong-type", "POST", "/triggers/t4/events", `{"id":123}`, 400)
			script.call("null", "POST", "/triggers/t4/events", `null`, 400)
			script.call("nulls", "POST", "/triggers/t4/events", `{"id":null,"source":"webhook","text":"hi"}`, 400)

			// Adapters arrive without browser fingerprints.
			script.fingerprint("origin", "/triggers/t4/events", `{"id":"e9","source":"webhook","text":"hi"}`, "Origin", "https://evil.example", 403)
			script.fingerprint("site", "/triggers/t4/events", `{"id":"e9","source":"webhook","text":"hi"}`, "Sec-Fetch-Site", "cross-site", 403)

			script.call("sidebar", "GET", "/sidebar", "", 200)

			for _, step := range script.steps {
				maskClock(step)
			}
			sortThreadLists(script.steps)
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
			t.Logf("%d trigger steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}

// fingerprint replays a trigger request carrying one browser fingerprint
// header, which Go rejects before it reads the body.
func (s *sidebarScript) fingerprint(label, path, body, header, value string, want int) {
	s.t.Helper()
	request, err := http.NewRequestWithContext(s.t.Context(), "POST", s.url+s.real(path), strings.NewReader(body))
	if err != nil {
		s.t.Fatal(err)
	}
	request.Header.Set("Authorization", "Bearer "+s.owner)
	request.Header.Set(header, value)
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
		s.t.Fatalf("%s replied HTTP %d, want %d: %s", path, resp.StatusCode, want, page)
	}
	var decoded any
	if len(page) > 0 {
		if err := json.Unmarshal(page, &decoded); err != nil {
			decoded = strings.TrimSpace(string(page))
		}
	}
	s.steps = append(s.steps, map[string]any{"label": label, "method": "POST", "path": path, "value": decoded})
}

// maskClock hides the wall clocks, which only prove a row was written.
func maskClock(value any) {
	switch typed := value.(type) {
	case map[string]any:
		delete(typed, "createdAt")
		delete(typed, "updatedAt")
		for _, item := range typed {
			maskClock(item)
		}
	case []any:
		for _, item := range typed {
			maskClock(item)
		}
	}
}
