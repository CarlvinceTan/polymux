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
	"reflect"
	"strings"
	"testing"
	"time"
)

// TestRustServeRoster starts both servers on an empty profile and creates,
// renames, stops and deletes bots while they run. Every live bot must answer
// without a restart, before and after one.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeRoster$' .
func TestRustServeRoster(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker)}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			// asks expects the next model request to carry the marker.
			asks := func(marker string, reply Response) Step {
				return Fixed(func(req *ChatRequest) error {
					if !strings.Contains(requestText(req), marker) {
						return fmt.Errorf("model request omitted %q", marker)
					}
					return nil
				}, reply)
			}
			opened := [2]chan struct{}{make(chan struct{}), make(chan struct{})}
			held := func(i int) Response {
				return HoldReply("Still working", make(chan struct{}), func() { close(opened[i]) }, nil)
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				asks("You were just created.", TextReply("Orchard here.")),
				asks("You were just created.", TextReply("Notebook here.")),
				asks("Count the plums.", TextReply("One plum.")),
				asks("Open the notebook.", TextReply("It is open.")),
				asks("Count again.", TextReply("Still one plum.")),
				asks("Take your time.", held(0)),
				asks("Never mind that.", TextReply("Dropped it.")),
				asks("Prune the tree.", held(1)),
				asks("Add a snow entry.", TextReply("Added.")),
				asks("Read it back.", TextReply("One snow entry.")),
				asks("You were just created.", TextReply("Shelf here.")),
			}}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			process := startServe(t, bin, home, data)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()

			call := func(label, method, path, body string, want int) []byte {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, want)
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				seen = append(seen, fmt.Sprintf("%s: %d", label, resp.StatusCode))
				return page
			}
			settled := func(label, job, run string, status string) {
				t.Helper()
				got := awaitServeTurn(t, db, job, run, "done")
				if got.reply != status {
					t.Fatalf("%s reply = %+v, want %s", label, got, status)
				}
				seen = append(seen, fmt.Sprintf("%s: %s %s %q %s", label, got.run, got.reply, got.text, got.code))
			}
			create := func(label, name string) string {
				t.Helper()
				var bot struct{ ID string }
				if err := json.Unmarshal(call(label, "POST", "/agents", `{"name":"`+name+`"}`, 201), &bot); err != nil || bot.ID == "" {
					t.Fatalf("%s: %v", label, err)
				}
				settled(label+" intro", "created:"+bot.ID, "completed", "done")
				return bot.ID
			}
			send := func(label, bot, id, text string, want int) {
				t.Helper()
				call(label, "POST", "/threads/"+bot+"/messages", fmt.Sprintf(`{"id":%q,"text":%q}`, id, text), want)
			}
			say := func(label, bot, id, text string) {
				t.Helper()
				send(label, bot, id, text, 202)
				settled(label+" reply", id, "completed", "done")
			}

			orchard := create("orchard", "Orchard")
			notebook := create("notebook", "Notebook")
			say("orchard turn", orchard, "plums", "Count the plums.")
			say("notebook turn", notebook, "open", "Open the notebook.")
			call("rename", "PATCH", "/agents/"+orchard, `{"name":"Grove"}`, 200)
			say("renamed turn", orchard, "again", "Count again.")

			send("slow turn", orchard, "slow", "Take your time.", 202)
			waitServeSignal(t, opened[0], "the slow turn never reached the model")
			call("stop", "POST", "/threads/"+orchard+"/stop", "", 200)
			settled("stopped reply", "slow", "cancelled", "error")
			say("after stop", orchard, "drop", "Never mind that.")

			send("doomed turn", orchard, "prune", "Prune the tree.", 202)
			waitServeSignal(t, opened[1], "the doomed turn never reached the model")
			call("delete mid-turn", "DELETE", "/agents/"+orchard, "", 200)
			send("deleted bot", orchard, "gone", "Anyone there?", 404)
			say("survivor", notebook, "snow", "Add a snow entry.")

			process.stop(t)
			process = startServe(t, bin, home, data)
			say("after restart", notebook, "back", "Read it back.")
			create("created after restart", "Shelf")
			process.stop(t)
			if err := emulator.Done(); err != nil {
				t.Fatal(err)
			}
			if reference == nil {
				reference = seen
			} else if !reflect.DeepEqual(seen, reference) {
				t.Fatalf("Rust = %q\nGo = %q", seen, reference)
			}
		}) {
			return
		}
	}
}
