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
	"regexp"
	"strings"
	"testing"
	"time"
)

// TestRustServeCheckoutReuse compares when a turn checks its checkout: Go
// prepares it only when a session opens, so a later turn on the same open
// session keeps using the folder it had even if that folder has since gone.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeCheckoutReuse$' .
func TestRustServeCheckoutReuse(t *testing.T) {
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
			respond := func(req *ChatRequest) Response {
				if len(declaredTools(t, req)) == 1 {
					return TextReply("Orchard here.")
				}
				text := requestText(req)
				switch {
				case answered(req, "bash"):
					for _, id := range []string{"call-bash-1", "call-bash-2"} {
						if got := toolContent(req, id); got != "" && !strings.Contains(strings.Join(seen, "\n"), id) {
							seen = append(seen, id+": "+strings.TrimSpace(got))
						}
					}
					return TextReply("Done.")
				case strings.Contains(text, "Second look."):
					return ToolReply("call-bash-2", "bash", map[string]any{"command": "pwd; ls"})
				case strings.Contains(text, "First look."):
					return ToolReply("call-bash-1", "bash", map[string]any{"command": "pwd; ls"})
				}
				return TextReply("NO_RESPONSE")
			}
			steps := make([]Step, 64)
			for i := range steps {
				steps[i] = Step{Response: respond}
			}
			emulator := &Emulator{model: evalModel, key: evalKey, steps: steps}
			provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
			t.Cleanup(provider.Close)
			home := absoluteOctetPath(t, t.TempDir())
			data := filepath.Join(home, "data")
			bin.env = append(bin.env, "POLYMUX_MODEL_URL="+provider.URL+"/v1", "POLYMUX_MODEL="+evalModel, "POLYMUX_MODEL_KEY="+evalKey,
				"POLYMUX_KEYCHAIN_BACKEND=file", "POLYMUX_VAULT_TEST_KEYS="+filepath.Join(home, "vaultkeys"))
			repo := workspaceRepo(t, home)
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
				page, _ := io.ReadAll(resp.Body)
				return page
			}
			var bot struct{ ID string }
			if err := json.Unmarshal(call("create", "POST", "/agents", `{"name":"Orchard","role":"Keeper"}`, 201), &bot); err != nil || bot.ID == "" {
				t.Fatalf("create: %v", err)
			}
			awaitServeTurn(t, db, "created:"+bot.ID, "completed", "done")
			call("configure", "PATCH", "/agents/"+bot.ID+"/configuration",
				fmt.Sprintf(`{"workspace":%q,"tools":["read","write","edit","bash"]}`, repo), 200)
			call("first", "POST", "/threads/"+bot.ID+"/messages", `{"id":"first","text":"First look."}`, 202)
			awaitServeTurn(t, db, "first", "completed", "done")
			// The checkout goes away between turns; Go's open session keeps its folder.
			checkout := filepath.Join(data, "worktrees", bot.ID+"--"+bot.ID)
			if err := os.RemoveAll(checkout); err != nil {
				t.Fatal(err)
			}
			call("second", "POST", "/threads/"+bot.ID+"/messages", `{"id":"second","text":"Second look."}`, 202)
			turn := awaitServeTurn(t, db, "second", "completed", "done")
			seen = append(seen, fmt.Sprintf("second: %s %s %q", turn.run, turn.code, turn.detail))
			_, statErr := os.Stat(checkout)
			seen = append(seen, fmt.Sprintf("checkout recreated: %t", statErr == nil))
			// An edited definition opens a new session, which prepares the folder again.
			call("edit", "PATCH", "/agents/"+bot.ID+"/configuration", fmt.Sprintf(`{"workspace":%q,"tools":["read","write","edit","bash","ls"]}`, repo), 200)
			call("third", "POST", "/threads/"+bot.ID+"/messages", `{"id":"third","text":"Third look."}`, 202)
			third := awaitServeTurn(t, db, "third", "failed", "done")
			seen = append(seen, fmt.Sprintf("third: %s %s %q", third.run, third.code, regexp.MustCompile(`HEAD [0-9a-f]+`).ReplaceAllString(masked(strings.ReplaceAll(third.detail, home, "HOME")), "HEAD COMMIT")))
			process.stop(t)
			compared := normalizeWorkspaceSeen(seen, home, bot.ID, "\x00none")
			if reference == nil {
				reference = compared
			} else if !reflect.DeepEqual(compared, reference) {
				t.Fatalf("Rust:\n%s\n\nGo:\n%s", strings.Join(compared, "\n"), strings.Join(reference, "\n"))
			}
			t.Logf("%s: %s", bin.runtime, strings.Join(compared, " | "))
		}) {
			return
		}
	}
}
