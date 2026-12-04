//go:build unix

package evals

import (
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

// TestRustServeWrites drives the routine and proactivity write routes against
// both servers and compares every step, so the Rust port must reject and
// accept exactly what Go does. Seeded and created routines stay due in 2100,
// so no scheduler tick ever rewrites them mid-eval.
func TestRustServeWrites(t *testing.T) {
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
			if _, err := db.DB.ExecContext(t.Context(),
				`INSERT INTO agent_definitions(agent_id,data) VALUES('assistant','{"agent":{"id":"assistant","name":"Serve probe","role":"","model":"`+evalModel+
					`","active":false},"prompt":"probe","tools":["read","write"],"skills":["polymux"],"workspace":"/w/assistant","mcp":[]}')`); err != nil {
				t.Fatal(err)
			}
			seed := func(id, status string) {
				payload := `{"at":"2100-01-01T00:00:00Z","intervalSeconds":0,"status":"` + status +
					`","createdAt":"2026-01-01T00:00:00Z","id":"` + id +
					`","agentID":"assistant","trigger":"once","prompt":"Sealed"}`
				if _, err := db.DB.ExecContext(t.Context(),
					`INSERT INTO routines(id,agent_id,next_at,data) VALUES(?,?,NULL,?)`,
					id, agentID, payload); err != nil {
					t.Fatal(err)
				}
			}
			seed("seed-cancelled", "cancelled")
			seed("seed-pending", "pending")
			if err := db.Close(); err != nil {
				t.Fatal(err)
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &sidebarScript{t: t, client: client, url: process.url, owner: serveOwner(t, data), ids: map[string]string{}}

			routines := "/agents/" + agentID + "/routines"
			proactivity := "/agents/" + agentID + "/proactivity"
			create := func(symbol, body string, want int) {
				value := script.call("create "+symbol, "POST", routines, body, want)
				if want == 201 {
					routine, ok := value.(map[string]any)
					if !ok {
						t.Fatalf("create %s replied %T", symbol, value)
					}
					id, _ := routine["id"].(string)
					if len(id) != 32 {
						t.Fatalf("create %s replied id %q", symbol, id)
					}
					script.ids[symbol] = id
				}
			}
			review := func(label, body string, want int) {
				value := script.call(label, "PATCH", proactivity, body, want)
				if object, ok := value.(map[string]any); ok && object["nextAt"] != nil {
					object["nextAt"] = "<nextAt>"
				}
			}

			// Create: the zero body, null body, and every schedule validation.
			create("empty", `{}`, 400)
			create("null", `null`, 400)
			create("blank-prompt", `{"prompt":"  "}`, 400)
			create("long-prompt", `{"prompt":"`+strings.Repeat("x", 4097)+`"}`, 400)
			create("no-schedule", `{"prompt":"x","intervalSeconds":3600}`, 400)
			create("bad-at", `{"prompt":"x","at":"2020-01-01"}`, 400)
			create("past-at", `{"prompt":"x","at":"2020-01-01T00:00:00Z"}`, 400)
			create("bad-interval", `{"prompt":"x","at":"2100-01-01T00:00:00Z","intervalSeconds":30}`, 400)
			create("big-interval", `{"prompt":"x","at":"2100-01-01T00:00:00Z","intervalSeconds":31536001}`, 400)
			create("ok-once", `{"prompt":"Stand up","at":"2100-01-01T00:00:00Z"}`, 201)
			create("ok-interval", `{"prompt":"Stretch","at":"2100-01-01T00:00:00Z","intervalSeconds":3600}`, 201)
			create("ok-null-list", `{"prompt":"Nulls","at":"2100-01-01T00:00:00Z","timezone":null,"crons":null}`, 201)
			create("cron", `{"prompt":"Daily","crons":["0 9 * * *"],"timezone":"America/New_York"}`, 201)
			create("cron-naive", `{"prompt":"Naive","crons":["30 6 * * 1-5"]}`, 201)
			create("cron-fold", `{"prompt":"Fold","crons":["30 1 * * *"],"timezone":"America/New_York"}`, 201)
			// Go resolves zoneinfo paths through the filesystem, so mixed-case
			// names work only where the lookup is case-insensitive.
			caseWant := 201
			if _, err := time.LoadLocation("america/new_york"); err != nil {
				caseWant = 400
			}
			create("cron-case", `{"prompt":"Case","crons":["0 9 * * *"],"timezone":"america/new_york"}`, caseWant)
			create("cron-blank-zone", `{"prompt":"Local","crons":["0 9 * * *"],"timezone":"  "}`, 201)
			create("cron-bad-zone", `{"prompt":"Nope","crons":["0 9 * * *"],"timezone":"Mars/Olympus"}`, 400)
			create("cron-long-zone", `{"prompt":"Long","crons":["0 9 * * *"],"timezone":"`+strings.Repeat("z", 65)+`"}`, 400)
			create("cron-plus-at", `{"prompt":"Both","crons":["0 9 * * *"],"at":"2100-01-01T00:00:00Z"}`, 400)
			create("cron-six", `{"prompt":"Six","crons":["0 0 9 * * *"]}`, 400)
			create("cron-many", `{"prompt":"Many","crons":["0 9 * * *","0 10 * * *","0 11 * * *","0 12 * * *","0 13 * * *","0 14 * * *","0 15 * * *","0 16 * * *","0 17 * * *"]}`, 400)
			create("watch-bad-url", `{"prompt":"Watch","watch":{"url":"ftp://a.b"}}`, 400)
			create("watch-user", `{"prompt":"Watch","watch":{"url":"https://user@a.b"}}`, 400)
			create("watch-fragment", `{"prompt":"Watch","watch":{"url":"https://a.b/x#frag"}}`, 400)
			create("watch-interval", `{"prompt":"Watch","watch":{"url":"https://a.b"},"intervalSeconds":30}`, 400)
			create("watch-daily", `{"prompt":"Watch","watch":{"url":"https://a.b"},"intervalSeconds":86401}`, 400)
			create("watch-pointer", `{"prompt":"Watch","watch":{"url":"https://a.b","jsonPointers":["x"]}}`, 400)
			create("watch-tilde", `{"prompt":"Watch","watch":{"url":"https://a.b","jsonPointers":["/~2"]}}`, 400)
			create("watch-many", `{"prompt":"Watch","watch":{"url":"https://a.b","jsonPointers":["","","","","","","","",""]}}`, 400)

			// Decode parity beyond Go's simple invalid-request path.
			create("unknown-field", `{"prompt":"x","bogus":1}`, 400)
			create("array-body", `[]`, 400)
			create("trailing-brace", `{"prompt":"x"}}`, 400)
			create("two-objects", `{} {}`, 400)
			create("empty-body", ``, 400)
			create("null-list-element", `{"prompt":"Elem","at":"2100-01-01T00:00:00Z","crons":[null]}`, 400)

			// The routineOwner gate runs before the body decoder.
			script.call("create-ghost", "POST", "/agents/ghost/routines", `{"bogus":1}`, 404)
			script.call("patch-ghost-agent", "PATCH", "/agents/ghost/routines/x", `{"bogus":1}`, 404)
			script.call("proactivity-ghost", "PATCH", "/agents/ghost/proactivity", `{}`, 404)

			// Patch: enable, disable, rename, and the pointer semantics.
			script.call("pause", "PATCH", routines+"/{ok-once}", `{"enabled":false}`, 200)
			script.call("pause-again", "PATCH", routines+"/{ok-once}", `{"enabled":false}`, 200)
			script.call("resume", "PATCH", routines+"/{ok-once}", `{"enabled":true}`, 200)
			script.call("rename", "PATCH", routines+"/{ok-once}", `{"prompt":"Sit down"}`, 200)
			script.call("rename-same", "PATCH", routines+"/{ok-once}", `{"prompt":"Sit down"}`, 200)
			script.call("rename-blank", "PATCH", routines+"/{ok-once}", `{"prompt":"  "}`, 400)
			script.call("rename-long", "PATCH", routines+"/{ok-once}", `{"prompt":"`+strings.Repeat("x", 4097)+`"}`, 400)
			script.call("patch-none", "PATCH", routines+"/{ok-once}", `{}`, 200)
			script.call("patch-null", "PATCH", routines+"/{ok-once}", `null`, 200)
			script.call("patch-both", "PATCH", routines+"/{ok-once}", `{"enabled":true,"prompt":"Both"}`, 200)
			script.call("patch-unknown", "PATCH", routines+"/{ok-once}", `{"bogus":1}`, 400)
			script.call("patch-wrong-type", "PATCH", routines+"/{ok-once}", `{"enabled":"yes"}`, 400)
			script.call("patch-decode-first", "PATCH", routines+"/ghost", `{"bogus":1}`, 400)
			script.call("patch-cancelled", "PATCH", routines+"/seed-cancelled", `{"enabled":false}`, 400)
			script.call("patch-pending", "PATCH", routines+"/seed-pending", `{"enabled":true}`, 400)
			script.call("patch-missing", "PATCH", routines+"/ghost", `{"enabled":true}`, 500)

			// Proactivity: bounds, the re-read reply, and ignored nextAt.
			script.call("review-default", "GET", proactivity, "", 200)
			review("review-low", `{"enabled":true,"intervalSeconds":60}`, 400)
			review("review-high", `{"enabled":true,"intervalSeconds":604801}`, 400)
			review("review-on", `{"enabled":true,"intervalSeconds":3600}`, 200)
			review("review-off", `{"enabled":false,"intervalSeconds":7200}`, 200)
			review("review-zero", `{"enabled":true}`, 400)
			review("review-null", `{"enabled":null,"intervalSeconds":null}`, 400)
			review("review-unknown", `{"bogus":1}`, 400)
			review("review-type", `{"enabled":"yes","intervalSeconds":3600}`, 400)
			review("review-restart", `{"enabled":true,"intervalSeconds":7200,"nextAt":"2030-01-01T00:00:00Z"}`, 200)
			value := script.raw("PATCH", proactivity, `{"enabled":true,"intervalSeconds":3600,"nextAt":"2030-01-01T00:00:00Z"}`, 200)
			if object, ok := value.(map[string]any); !ok || object["nextAt"] == "2030-01-01T00:00:00Z" {
				t.Fatalf("proactivity accepted a client nextAt: %v", value)
			}
			script.call("review-read", "GET", proactivity, "", 200)
			if last, ok := script.steps[len(script.steps)-1].(map[string]any); ok {
				if object, ok := last["value"].(map[string]any); ok && object["nextAt"] != nil {
					object["nextAt"] = "<nextAt>"
				}
			}

			// The 64-routine cap: live creations (one fewer where the mixed-case
			// zone is refused) plus the seeded pending row fill to 64.
			live := 9
			if caseWant == 400 {
				live = 8
			}
			for count := live; count < 64; count++ {
				value := script.raw("POST", routines, `{"prompt":"Fill `+strconv.Itoa(count)+`","at":"2100-01-01T00:00:00Z"}`, 201)
				if object, ok := value.(map[string]any); ok {
					if id, _ := object["id"].(string); id != "" {
						script.ids["F"+strconv.Itoa(count)] = id
					}
				}
			}
			script.call("limit", "POST", routines, `{"prompt":"One too many","at":"2100-01-01T00:00:00Z"}`, 500)
			script.call("list", "GET", routines, "", 200)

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
			t.Logf("%d write steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}
