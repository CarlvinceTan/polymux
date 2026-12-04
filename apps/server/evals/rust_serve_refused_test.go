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
	"testing"
	"time"
)

// TestRustServeRefused holds jobs a server cannot run: they end as failed runs
// and the server keeps serving.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeRefused$' .
func TestRustServeRefused(t *testing.T) {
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
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				Fixed(func(*ChatRequest) error { return nil }, TextReply("Orchard here.")),
				Fixed(func(*ChatRequest) error { return nil }, TextReply("Back again.")),
			}}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			configured := bin
			configured.env = []string{"POLYMUX_MODEL_URL=" + provider.URL + "/v1", "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()

			process := startServe(t, configured, home, data)
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			call := func(method, path, body string, want int) []byte {
				t.Helper()
				resp := serveRequest(t, client, method, process.url+path, owner, body, want)
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				return page
			}
			send := func(bot, id string) {
				t.Helper()
				call("POST", "/threads/"+bot+"/messages", fmt.Sprintf(`{"id":%q,"text":"Hello."}`, id), 202)
			}
			var bot struct{ ID string }
			if err := json.Unmarshal(call("POST", "/agents", `{"name":"Orchard"}`, 201), &bot); err != nil {
				t.Fatal(err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			process.stop(t)

			repin := func(provider, model string) {
				t.Helper()
				for _, statement := range []string{
					`UPDATE agent_definitions SET data=json_set(data,'$.agent.provider',?1,'$.agent.model',?2) WHERE agent_id=?3`,
					`UPDATE agents SET data=json_set(data,'$.provider',?1,'$.model',?2) WHERE id=?3`,
				} {
					if _, err := db.Exec(statement, provider, model, bot.ID); err != nil {
						t.Fatal(err)
					}
				}
			}
			// The registry, not the environment, now has to build the model.
			repin("ghost", "m")
			process = startServe(t, bin, home, data)
			for _, id := range []string{"first", "second"} {
				send(bot.ID, id)
				got := awaitServeTurn(t, db, id, "failed", "done")
				var summary, message string
				if err := db.QueryRow(`SELECT json_extract(data,'$.summary'),json_extract(data,'$.error.message') FROM runs WHERE job_id=?`, id).Scan(&summary, &message); err != nil {
					t.Fatal(err)
				}
				seen = append(seen, fmt.Sprintf("%s: %s %s %q %s %q %q", id, got.run, got.reply, got.text, got.code, summary, message))
			}
			process.stop(t)

			// Declared difference: Go runs a routine job; Rust has no routine
			// actor yet, so it fails that run instead of exiting.
			if bin.runtime == "Octet" {
				repin("", evalModel)
				work := fmt.Sprintf(`{"trigger":"routine","message":{"id":"routine","threadID":%q,"role":"user","parts":[{"kind":"text","text":"Brief me."}],"status":"done","createdAt":"2026-01-01T00:00:00Z"},"routineID":"brief"}`, bot.ID)
				if _, err := db.Exec(`INSERT INTO jobs(id,thread_id,request,input,state,delivery,enqueued_seq) VALUES('routine',?,'{}',?,'queued','queue',100)`, bot.ID, work); err != nil {
					t.Fatal(err)
				}
				process = startServe(t, configured, home, data)
				got := awaitServeTurn(t, db, "routine", "failed", "done")
				if got.code != "provider" {
					t.Fatalf("routine = %+v", got)
				}
				send(bot.ID, "after")
				awaitServeTurn(t, db, "after", "completed", "done")
				process.stop(t)
				if err := emulator.Done(); err != nil {
					t.Fatal(err)
				}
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
