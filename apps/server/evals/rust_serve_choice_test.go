//go:build unix

package evals

import (
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// TestRustServeChoiceAnswer drives the question-card answer route: an option
// closes the card with a message.done event and the chosen label continues as
// a user message that queues a run, dismissals stop there, and replays answer
// from the card itself. The card agent has no definition, so neither runtime
// claims the continuation and the reads stay comparable.
func TestRustServeChoiceAnswer(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	card := func(id string, parts, agent string) string {
		if agent == "" {
			return `INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('` + id + `','peer1',1,'assistant','done','{"id":"` + id + `","threadID":"peer1","role":"assistant","status":"done","createdAt":"2026-01-02T03:04:05Z","seq":1,"parts":` + parts + `}')`
		}
		return `INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('` + id + `','peer1',1,'assistant','done','{"id":"` + id + `","threadID":"peer1","role":"assistant","status":"done","createdAt":"2026-01-02T03:04:05Z","seq":1,"parts":` + parts + `,"agentID":"` + agent + `"}')`
	}
	options := `[{"id":"yes","label":"Yes"},{"id":"no","label":"No"}]`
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
			seed(card("c1", `[{"kind":"choice","question":"Pick one","options":`+options+`,"allowText":true}]`, "peer1"))
			seed(card("c2", `[{"kind":"choice","question":"Pick again","options":`+options+`}]`, "peer1"))
			seed(card("c3", `[{"kind":"text","text":"Just words"}]`, "peer1"))
			seed(card("c5", `[{"kind":"choice","question":"Dismiss me","options":`+options+`}]`, "peer1"))
			seed(card("c6", `[{"kind":"choice","question":"Type it","options":[{"id":"yes","label":"Yes"}],"allowText":true}]`, "peer1"))
			seed(card("c7", `[{"kind":"choice","question":"No text","options":`+options+`}]`, "peer1"))
			seed(card("c8", `[{"kind":"choice","question":"Orphan","options":`+options+`}]`, ""))
			seed(card("c9", `[{"kind":"choice","question":"Stranger","options":`+options+`}]`, "assistant"))
			seed(card("install_plugin:notes", `[{"kind":"choice","question":"Install?","options":[{"id":"_install","label":"Install"}]}]`, "peer1"))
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

			// The decoder answers first, and a null body leaves Go's zero
			// option, which matches no card.
			script.call("broken", "POST", answer+"c1/answer", `{`, 400)
			script.call("array", "POST", answer+"c1/answer", `[]`, 400)
			script.call("unknown-field", "POST", answer+"c1/answer", `{"nope":1}`, 400)
			script.call("wrong-type", "POST", answer+"c1/answer", `{"optionID":1}`, 400)
			script.call("null", "POST", answer+"c1/answer", `null`, 409)
			script.call("null-option", "POST", answer+"c1/answer", `{"optionID":null}`, 409)

			// The chat gate runs before the body is read.
			script.call("ghost", "POST", "/threads/ghost/messages/c1/answer", `{`, 404)
			script.call("missing-card", "POST", answer+"c4/answer", `{"optionID":"yes"}`, 409)
			script.call("text-part", "POST", answer+"c3/answer", `{"optionID":"yes"}`, 409)
			script.call("no-agent", "POST", answer+"c8/answer", `{"optionID":"yes"}`, 409)

			// An asking bot that left the chat refuses without committing:
			// the retry still finds an unanswered card.
			script.call("stranger", "POST", answer+"c9/answer", `{"optionID":"yes"}`, 409)
			script.call("stranger-again", "POST", answer+"c9/answer", `{"optionID":"yes"}`, 409)

			// Free text only where the card offers it.
			script.call("no-text-offer", "POST", answer+"c7/answer", `{"optionID":"_text","text":"hi"}`, 409)
			script.call("blank-text", "POST", answer+"c7/answer", `{"optionID":"_text","text":"  "}`, 409)
			script.call("type-it", "POST", answer+"c6/answer", `{"optionID":"_text","text":"  typed  "}`, 200)

			// A named option carries no text, and bounds mirror the store.
			script.call("option-with-text", "POST", answer+"c2/answer", `{"optionID":"yes","text":"x"}`, 409)
			script.call("unknown-option", "POST", answer+"c2/answer", `{"optionID":"maybe"}`, 409)
			script.call("long-option", "POST", answer+"c2/answer", `{"optionID":"`+strings.Repeat("o", 65)+`"}`, 409)
			script.call("long-text", "POST", answer+"c2/answer", `{"optionID":"_text","text":"`+strings.Repeat("t", 8193)+`"}`, 409)
			script.call("pick-yes", "POST", answer+"c1/answer", `{"optionID":"yes"}`, 200)

			// The answer commits: replays answer from the card.
			script.call("replay", "POST", answer+"c1/answer", `{"optionID":"yes"}`, 200)
			script.call("replay-blank", "POST", answer+"c1/answer", `{"optionID":"yes","text":"  "}`, 200)
			script.call("replay-text", "POST", answer+"c1/answer", `{"optionID":"yes","text":"more"}`, 409)
			script.call("re-other", "POST", answer+"c1/answer", `{"optionID":"no"}`, 409)
			script.call("dismiss", "POST", answer+"c5/answer", `{"optionID":"_dismissed"}`, 200)
			script.call("dismiss-text", "POST", answer+"c5/answer", `{"optionID":"_dismissed","text":"late"}`, 409)
			script.call("dismiss-replay", "POST", answer+"c5/answer", `{"optionID":"_dismissed"}`, 200)

			// Install cards commit like any other, then Go's plugin host
			// refuses the adoption this server cannot answer.
			script.call("install", "POST", answer+"install_plugin:notes/answer", `{"optionID":"_install"}`, 409)
			script.call("install-replay", "POST", answer+"install_plugin:notes/answer", `{"optionID":"_install"}`, 409)
			script.call("c2", "POST", answer+"c2/answer", `{"optionID":"no"}`, 200)

			// The journal left the same rows: cards, continuation messages,
			// and the queued runs waiting on their unregistered bot.
			script.call("messages", "GET", "/threads/peer1/messages", "", 200)
			script.call("runs", "GET", "/threads", "", 200)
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
			t.Logf("%d choice steps matched the Go server", len(script.steps))
		}) {
			return
		}
	}
}
