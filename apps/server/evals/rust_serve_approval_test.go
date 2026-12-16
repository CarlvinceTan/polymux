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

// TestRustServeApprovalAnswer drives the approval route over card states the
// disk can hold: shape refusals and settled cards replaying. Startup recovery
// expires any card left pending, on both servers, so the expiry pass itself
// is compared here; the option bounds and the missing waiter belong to the
// runtime slice that leaves cards waiting.
func TestRustServeApprovalAnswer(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	card := func(id string, parts string) string {
		return `INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('` + id + `','peer1',1,'assistant','done','{"id":"` + id + `","threadID":"peer1","role":"assistant","status":"done","createdAt":"2026-01-02T03:04:05Z","seq":1,"parts":` + parts + `,"agentID":"peer1"}')`
	}
	approval := func(status string) string {
		return `[{"kind":"approval","approval":{"title":"Delete files?","detail":"Irreversible","status":"` + status + `","options":[{"id":"allow","label":"Allow","outcome":"allow"},{"id":"deny","label":"Deny","outcome":"deny"}]}}]`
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
			seed(`INSERT INTO threads(id,agent_id,title) VALUES('peer1','peer1','Peer chat')`)
			seed(`INSERT INTO thread_members(thread_id,agent_id,position) VALUES('peer1','peer1',0)`)
			seed(card("a1", approval("pending")))
			seed(card("a2", approval("allowed")))
			seed(card("a3", `[{"kind":"approval","approval":{"title":"Silent","status":"pending"}}]`))
			seed(card("a4", `[{"kind":"text","text":"Words"}]`))
			seed(card("a5", `[{"kind":"approval","approval":{"title":"Double","status":"pending","options":[{"id":"allow","label":"Allow","outcome":"allow"}]}},{"kind":"text","text":"extra"}]`))
			if err := db.Close(); err != nil {
				t.Fatal(err)
			}
			bin.env = append(bin.env, "POLYMUX_MODEL_URL=http://127.0.0.1:1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			script := &sidebarScript{t: t, client: client, url: process.url, owner: serveOwner(t, data), ids: map[string]string{}}
			const answer = "/threads/peer1/messages/"

			// The chat gate runs before the body is read.
			script.call("ghost", "POST", "/threads/ghost/messages/a1/approval", `{`, 404)

			// The decoder answers malformed documents.
			script.call("broken", "POST", answer+"a1/approval", `{`, 400)
			script.call("array", "POST", answer+"a1/approval", `[]`, 400)
			script.call("unknown-field", "POST", answer+"a1/approval", `{"nope":1}`, 400)
			script.call("wrong-type", "POST", answer+"a1/approval", `{"optionID":1}`, 400)

			// Shapes Go's ApprovalCard refuses all share one answer.
			script.call("missing", "POST", answer+"a9/approval", `{"optionID":"allow"}`, 409)
			script.call("text-part", "POST", answer+"a4/approval", `{"optionID":"allow"}`, 409)
			script.call("two-parts", "POST", answer+"a5/approval", `{"optionID":"allow"}`, 409)

			// Settled cards replay as stored, whatever the option claims.
			script.call("settled", "POST", answer+"a2/approval", `{"optionID":"allow"}`, 200)

			// Startup recovery already expired the pending cards, so they
			// replay too: no seeded card can leave the waiting state to test
			// the option bounds or the missing waiter, which stay live-only
			// paths. The expiry itself is compared through these replies and
			// the reads below.
			script.call("null", "POST", answer+"a1/approval", `null`, 200)
			script.call("unknown-option", "POST", answer+"a1/approval", `{"optionID":"maybe"}`, 200)
			script.call("no-options", "POST", answer+"a3/approval", `{"optionID":"allow"}`, 200)
			script.call("allow", "POST", answer+"a1/approval", `{"optionID":"allow"}`, 200)
			script.call("deny", "POST", answer+"a1/approval", `{"optionID":"deny"}`, 200)

			script.call("messages", "GET", "/threads/peer1/messages", "", 200)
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
						want = script.steps[i]
					}
					if !reflect.DeepEqual(got, want) {
						t.Fatalf("step %d differs:\nGo   %+v\nRust %+v", i, want, got)
					}
				}
			}
			t.Logf("%d approval steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}
