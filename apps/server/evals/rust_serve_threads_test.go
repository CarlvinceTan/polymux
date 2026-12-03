//go:build unix

package evals

import (
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// TestRustServeThreadWrites drives group creation, chat edits and task edits
// against both servers and compares every step, including the sidebar event
// stream the writes leave behind.
func TestRustServeThreadWrites(t *testing.T) {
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
			seed(`INSERT INTO agent_definitions(agent_id,data) VALUES('assistant','{"agent":{"id":"assistant","name":"Serve probe","role":"","model":"` + evalModel + `","active":false},"prompt":"probe","tools":[]}')`)
			seed(`INSERT INTO agents(id,data) VALUES('peer1','{"id":"peer1","name":"Peer","role":"","model":"` + evalModel + `","active":false}')`)
			seed(`INSERT INTO agent_definitions(agent_id,data) VALUES('peer1','{"agent":{"id":"peer1","name":"Peer","role":"","model":"` + evalModel + `","active":false},"prompt":"peer","tools":[]}')`)
			seed(`INSERT INTO sections(id,name,position,collapsed,created_at,updated_at) VALUES('s1','Alpha',0,0,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')`)
			for count := 1; count <= 11; count++ {
				seed(`INSERT INTO threads(id,agent_id,title) VALUES('t` + strconv.Itoa(count) + `','assistant','T` + strconv.Itoa(count) + `')`)
			}
			seed(`INSERT INTO threads(id,agent_id,title) VALUES('task1','assistant','Sealed task')`)
			seed(`INSERT INTO task_threads(thread_id,description,status,pinned_at,updated_at) VALUES('task1','Ship it','open',NULL,'2026-01-01T00:00:00Z')`)
			if err := db.Close(); err != nil {
				t.Fatal(err)
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &sidebarScript{t: t, client: client, url: process.url, owner: serveOwner(t, data), ids: map[string]string{}}
			script.ids["assistant"] = agentID
			script.ids["peer"] = "peer1"

			create := func(symbol, body string, want int) {
				value := script.call("create "+symbol, "POST", "/threads", body, want)
				if want == 201 {
					object, ok := value.(map[string]any)
					if !ok {
						t.Fatalf("create %s replied %T", symbol, value)
					}
					id, _ := object["id"].(string)
					if len(id) != 32 {
						t.Fatalf("create %s replied id %q", symbol, id)
					}
					script.ids[symbol] = id
				}
			}

			// Creation: the member gate runs before the store.
			create("ghost", `{"agentIDs":["ghost","assistant"]}`, 400)
			create("solo", `{"agentIDs":["assistant"]}`, 400)
			create("dupe", `{"agentIDs":["assistant","assistant"]}`, 400)
			create("null-element", `{"agentIDs":[null,"assistant"]}`, 400)
			create("bad-section", `{"agentIDs":["assistant","peer1"],"sectionID":"nope"}`, 404)
			create("long-title", `{"agentIDs":["assistant","peer1"],"title":"`+strings.Repeat("x", 129)+`"}`, 400)
			create("empty", `{}`, 400)
			create("null", `null`, 400)
			create("unknown-field", `{"bogus":1}`, 400)
			create("array", `[]`, 400)
			create("trailing", `{"agentIDs":["assistant","peer1"]}}`, 400)
			create("quiet", `{"agentIDs":["assistant","peer1"],"sectionID":"s1"}`, 201)
			create("swap", `{"agentIDs":["peer1","assistant"],"title":"  Swap  "}`, 201)

			// Chat edits on the main chat.
			script.call("patch-none", "PATCH", "/threads/assistant", `{}`, 400)
			script.call("patch-null", "PATCH", "/threads/assistant", `null`, 400)
			script.call("patch-blank-title", "PATCH", "/threads/assistant", `{"title":"  "}`, 400)
			script.call("patch-long-title", "PATCH", "/threads/assistant", `{"title":"`+strings.Repeat("x", 129)+`"}`, 400)
			script.call("patch-title", "PATCH", "/threads/assistant", `{"title":"  Renamed  "}`, 200)
			script.call("patch-restore", "PATCH", "/threads/assistant", `{"title":"Serve probe"}`, 200)
			script.call("patch-ghost", "PATCH", "/threads/ghost", `{"title":"x"}`, 404)
			script.call("patch-ghost-pin", "PATCH", "/threads/ghost", `{"pinned":true}`, 404)
			script.call("patch-main-members", "PATCH", "/threads/assistant", `{"agentIDs":["assistant","peer1"]}`, 400)
			script.call("patch-negative-order", "PATCH", "/threads/assistant", `{"pinOrder":-1}`, 400)
			script.call("patch-unknown", "PATCH", "/threads/assistant", `{"bogus":1}`, 400)

			// Pins: the twelfth sticks and the thirteenth answers 409.
			for count := 1; count <= 10; count++ {
				script.raw("PATCH", "/threads/t"+strconv.Itoa(count), `{"pinned":true}`, 200)
			}
			script.call("pin-main", "PATCH", "/threads/assistant", `{"pinned":true}`, 200)
			script.call("pin-group", "PATCH", "/threads/{quiet}", `{"pinned":true}`, 200)
			script.call("pin-too-many", "PATCH", "/threads/t11", `{"pinned":true}`, 409)
			script.call("unpin-one", "PATCH", "/threads/t1", `{"pinned":false}`, 200)
			script.call("pin-now-free", "PATCH", "/threads/t11", `{"pinned":true}`, 200)
			script.call("unpin-two", "PATCH", "/threads/t2", `{"pinned":false}`, 200)
			script.call("pin-order", "PATCH", "/threads/{swap}", `{"pinned":true,"pinOrder":0.5}`, 200)
			script.call("pin-order-negative", "PATCH", "/threads/{swap}", `{"pinOrder":-0.5}`, 400)
			script.call("pin-order-move", "PATCH", "/threads/{swap}", `{"pinOrder":7}`, 200)

			// Group members: only the store's agents may join, one at least.
			script.call("members-ghost", "PATCH", "/threads/{quiet}", `{"agentIDs":["ghost"]}`, 400)
			script.call("members-empty", "PATCH", "/threads/{quiet}", `{"agentIDs":[]}`, 400)
			script.call("members-null", "PATCH", "/threads/{quiet}", `{"agentIDs":[null]}`, 400)
			script.call("members-too-many", "PATCH", "/threads/{quiet}", `{"agentIDs":["assistant","peer1","assistant","peer1","assistant","peer1","assistant","peer1","assistant","peer1","assistant","peer1","assistant","peer1","assistant","peer1","assistant"]}`, 400)
			script.call("members-solo", "PATCH", "/threads/{quiet}", `{"agentIDs":["peer1"]}`, 200)
			script.call("members-title", "PATCH", "/threads/{quiet}", `{"title":"Solo"}`, 200)

			// Tasks: the status check runs before the thread is looked up.
			script.call("task-bad-status", "PATCH", "/threads/ghost/task", `{"status":"bogus"}`, 400)
			script.call("task-ghost", "PATCH", "/threads/ghost/task", `{}`, 404)
			script.call("task-main", "PATCH", "/threads/assistant/task", `{"pinned":true}`, 404)
			script.call("task-unknown", "PATCH", "/threads/task1/task", `{"bogus":1}`, 400)
			script.call("task-none", "PATCH", "/threads/task1/task", `{}`, 200)
			script.call("task-done", "PATCH", "/threads/task1/task", `{"status":"done"}`, 200)
			script.call("task-pin", "PATCH", "/threads/task1/task", `{"pinned":true}`, 200)
			script.call("task-pin-again", "PATCH", "/threads/task1/task", `{"pinned":true}`, 200)
			script.call("task-unpin", "PATCH", "/threads/task1/task", `{"pinned":false}`, 200)
			script.call("task-open", "PATCH", "/threads/task1/task", `{"status":"open"}`, 200)

			// The reads the writes leave behind: chats, sidebar and its events.
			script.call("chats", "GET", "/threads", "", 200)
			script.call("sidebar", "GET", "/sidebar", "", 200)
			script.call("events", "GET", "/sidebar/events?after=0", "", 200)

			for _, step := range script.steps {
				pinTaskTimes(step)
			}
			for i, step := range script.steps {
				script.steps[i] = maskSidebar(step, script.ids)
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
			t.Logf("%d thread steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}

// pinTaskTimes hides the task clock, which no step compares.
func pinTaskTimes(value any) {
	switch typed := value.(type) {
	case map[string]any:
		if task, ok := typed["task"].(map[string]any); ok {
			if task["pinnedAt"] != nil {
				task["pinnedAt"] = "<pinnedAt>"
			}
		}
		if object, ok := typed["value"].(map[string]any); ok {
			pinTaskTimes(object)
		}
		for _, item := range typed {
			pinTaskTimes(item)
		}
	case []any:
		for _, item := range typed {
			pinTaskTimes(item)
		}
	}
}

// sortThreadLists orders id-keyed lists by their masked ids, so a server's
// random thread ids cannot shift an array's shape. Pin and section order are
// already pinned field by field in each PATCH reply.
func sortThreadLists(steps []any) {
	for _, step := range steps {
		sortThreadValue(step)
	}
}

func sortThreadValue(value any) {
	switch typed := value.(type) {
	case map[string]any:
		for _, key := range []string{"placements", "threads", "value"} {
			if list, ok := typed[key].([]any); ok {
				sort.SliceStable(list, func(i, j int) bool {
					return threadKey(list[i]) < threadKey(list[j])
				})
			}
		}
		for _, item := range typed {
			sortThreadValue(item)
		}
	case []any:
		for _, item := range typed {
			sortThreadValue(item)
		}
	}
}

func threadKey(value any) string {
	if object, ok := value.(map[string]any); ok {
		for _, key := range []string{"threadID", "id"} {
			if text, ok := object[key].(string); ok {
				return text
			}
		}
	}
	return ""
}
