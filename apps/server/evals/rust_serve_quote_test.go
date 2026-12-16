//go:build unix

package evals

import (
	"database/sql"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"strings"
	"testing"
	"time"
)

// TestRustServeQuote compares quoted replies: the admission refusals, the
// replay of one quoted send, and the user blocks the model receives.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeQuote$' .
func TestRustServeQuote(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	var reference []string
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG"},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			var seen []string
			runHash := regexp.MustCompile(`run:[0-9a-f]{64}`)
			// asks records the quote block of the newest user message.
			asks := func(reply string) Step {
				return Fixed(func(req *ChatRequest) error {
					text := contentText(req.Messages[len(req.Messages)-1].Content)
					if at := strings.Index(text, "The user is replying"); at >= 0 {
						quoted, _, _ := strings.Cut(text[at:], "Open work")
						seen = append(seen, "model: "+runHash.ReplaceAllString(quoted, "run:HASH"))
					}
					return nil
				}, TextReply(reply))
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: []Step{
				asks("Plums <& pears>\xe2\x80\xa8ripe."), asks("Whole."), asks("Part."), asks("Own."),
			}}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			seedServeAgent(t, data)
			writable, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			_, err = writable.Exec(`INSERT INTO agent_definitions(agent_id,data) VALUES(?,?)`, agentID,
				`{"agent":{"id":"`+agentID+`","name":"Serve probe","role":"","model":"`+evalModel+`","active":false},"prompt":"assist","tools":[]}`)
			writable.Close()
			if err != nil {
				t.Fatal(err)
			}
			process := startServe(t, bin, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=5000")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			stamp := regexp.MustCompile(`"(createdAt|seq)":("[^"]*"|\d+)`)
			send := func(label, body string, want int) {
				t.Helper()
				resp := serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", owner, body, want)
				defer resp.Body.Close()
				page, err := io.ReadAll(resp.Body)
				if err != nil {
					t.Fatal(err)
				}
				shown := stamp.ReplaceAllString(runHash.ReplaceAllString(string(page), "run:HASH"), `"$1":0`)
				seen = append(seen, fmt.Sprintf("%s: %d %s", label, resp.StatusCode, shown))
			}
			send("first", `{"id":"first","text":"What is ripe?"}`, 202)
			target := awaitServeTurn(t, db, "first", "completed", "done").replyID
			quote := func(id, extra string) string {
				return fmt.Sprintf(`{"id":%q,"text":"Which ones?"%s}`, id, extra)
			}
			to := fmt.Sprintf(`,"replyToID":%q`, target)
			send("unknown target", quote("a", `,"replyToID":"missing"`), 400)
			send("empty target", quote("b", `,"replyToID":""`), 400)
			send("part without target", quote("c", `,"replyPart":0`), 400)
			send("part out of range", quote("d", to+`,"replyPart":7`), 400)
			send("negative part", quote("e", to+`,"replyPart":-1`), 400)
			for _, turn := range [][2]string{{"whole", to}, {"part", to + `,"replyPart":0`}, {"own", `,"replyToID":"first"`}} {
				send(turn[0], quote(turn[0], turn[1]), 202)
				awaitServeTurn(t, db, turn[0], "completed", "done")
			}
			send("replay", quote("whole", to), 200)
			send("changed quote", quote("whole", to+`,"replyPart":0`), 409)
			if err := emulator.Done(); err != nil {
				t.Fatal(err)
			}
			quotes := 0
			for _, line := range seen {
				if strings.HasPrefix(line, "model: ") {
					quotes++
					t.Log(line)
				}
			}
			if quotes != 3 {
				t.Fatalf("model saw %d quote blocks, want 3", quotes)
			}
			if reference == nil {
				reference = seen
			} else if !reflect.DeepEqual(seen, reference) {
				for i := range min(len(seen), len(reference)) {
					if seen[i] != reference[i] {
						t.Errorf("Rust = %q\nGo = %q", seen[i], reference[i])
					}
				}
				t.Fatalf("recorded %d vs %d", len(seen), len(reference))
			}
		}) {
			return
		}
	}
}
