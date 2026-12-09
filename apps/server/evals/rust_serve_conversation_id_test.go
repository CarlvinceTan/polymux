//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
)

// TestRustServeConversationID makes many bots one after another through both servers, restarting each server halfway,
// and compares the output cap every provider request carries. PiG's fallback layer sizes a reply by what the window
// leaves after the transcript, and the transcript is counted with the conversation's number in the system message
// (Go's durable store hands out that number from one counter that every record draws on), so a number with another
// digit changes the request. With the window set low enough that the cap is the room left, the caps are the
// conversation numbers' digit counts: they cross 10, 100 and 1000 and a restart here, and the bots' names vary the
// prompt's length so that a digit more or less moves the cap whichever way the prompt rounds.
func TestRustServeConversationID(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_GATEWAY_SERVER"), os.Getenv("POLYMUX_RUST_DEBUG_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_GATEWAY_SERVER (built with -tags polymux_test_gateway), POLYMUX_RUST_DEBUG_SERVER and POLYMUX_OCTET_HOST")
	}
	const bots = 56
	var caps [2][]string
	var numbers [2][]int64
	for index, bin := range []struct{ name, file string }{{"PiG", goBin}, {"Octet", rustBin}} {
		gateway := &gatewayEmulator{}
		server := httptest.NewUnstartedServer(gateway)
		server.Config.SetKeepAlivesEnabled(false)
		server.Start()
		t.Cleanup(server.Close)
		serve := serveBinary{file: absoluteOctetPath(t, bin.file), runtime: bin.name, env: []string{"POLYMUX_TEST_PROVIDER_URL=" + server.URL,
			// The task tool's description names the installed external agents, which the ACP registry fetch decides
			// by timing. Keep both servers offline so the registry stays empty for the whole run.
			"HTTPS_PROXY=http://127.0.0.1:1", "https_proxy=http://127.0.0.1:1"}}
		if bin.name == "PiG" {
			serve.flags = []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		} else {
			serve.flags = []string{"--octet-worker", absoluteOctetPath(t, worker), "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		}
		t.Run(bin.name, func(t *testing.T) {
			// The host prompt names the data directory, so both servers get names of one length.
			label := map[string]string{"PiG": "cid-pig--", "Octet": "cid-octet"}[bin.name]
			dir := filepath.Join(os.TempDir(), label+strconv.FormatInt(time.Now().UnixNano(), 10))
			if err := os.MkdirAll(dir, 0o700); err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = os.RemoveAll(dir) })
			home := absoluteOctetPath(t, dir)
			data := filepath.Join(home, "data")
			seedGatewayProvider(t, data, 40000)
			process := startServe(t, serve, home, data)
			client := &http.Client{Timeout: 20 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			open := func() *sql.DB {
				db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=500")
				if err != nil {
					t.Fatal(err)
				}
				return db
			}
			db := open()
			defer func() { db.Close() }()
			record := func(label string) {
				for n, request := range gateway.take() {
					cap := "none"
					if options, ok := request.Body["options"].(map[string]any); ok {
						if value, ok := options["maxTokens"]; ok {
							cap = fmt.Sprint(value)
						}
					}
					caps[index] = append(caps[index], fmt.Sprintf("%s request %d: cap %s", label, n, cap))
				}
			}
			for i := 0; i < bots; i++ {
				if i == bots/2 {
					process.stop(t)
					db.Close()
					process = startServe(t, serve, home, data)
					owner = serveOwner(t, data)
					db = open()
					caps[index] = append(caps[index], "restart")
				}
				name := strings.Repeat("x", i%7+1) + string(rune('a'+i/7))
				gateway.script(gatewayText("Hello."))
				var bot struct{ ID string }
				page := serveRequest(t, client, "POST", process.url+"/agents", owner, fmt.Sprintf(`{"name":%q,"role":"Keeper"}`, name), http.StatusCreated)
				if err := json.NewDecoder(page.Body).Decode(&bot); err != nil || bot.ID == "" {
					t.Fatalf("create %s: %v", name, err)
				}
				page.Body.Close()
				if out := awaitGatewayRun(t, db, "created:"+bot.ID); out.run != "completed" {
					t.Fatalf("%s intro: %+v", name, out)
				}
				record(fmt.Sprintf("bot %d intro", i))
				turn := func(id string, text string, steps ...gatewayStep) {
					t.Helper()
					gateway.script(steps...)
					body, _ := json.Marshal(contract.SendRequest{ID: id, Text: text})
					serveRequest(t, client, "POST", process.url+"/threads/"+bot.ID+"/messages", owner, string(body), http.StatusAccepted).Body.Close()
					if out := awaitGatewayRun(t, db, id); out.run != "completed" {
						t.Fatalf("%s: %+v", id, out)
					}
				}
				turn(fmt.Sprintf("hi-%d", i), "Hello there.", gatewayText("Hi."))
				record(fmt.Sprintf("bot %d text", i))
				if i == 1 {
					serveRequest(t, client, "PATCH", process.url+"/agents/"+bot.ID+"/configuration", owner, `{"tools":["read","bash","find"]}`, 200).Body.Close()
					turn("tools-1", "After a tool change.", gatewayText("Sure."))
					record("bot 1 after tools change")
					turn("tools-2", "Once more.", gatewayText("Sure."))
					record("bot 1 after tools change again")
				}
				if i%7 == 3 {
					// Tools taken away, then new ones declared and an existing one kept in place.
					serveRequest(t, client, "PATCH", process.url+"/agents/"+bot.ID+"/configuration", owner, `{"tools":["read"]}`, 200).Body.Close()
					turn(fmt.Sprintf("fewer-%d", i), "With fewer tools.", gatewayText("Sure."))
					record(fmt.Sprintf("bot %d fewer tools", i))
					serveRequest(t, client, "PATCH", process.url+"/agents/"+bot.ID+"/configuration", owner, `{"tools":["read","write","edit","bash"]}`, 200).Body.Close()
					turn(fmt.Sprintf("more-%d", i), "With more tools.", gatewayText("Sure."))
					record(fmt.Sprintf("bot %d more tools", i))
				}
				if i%2 == 0 {
					turn(fmt.Sprintf("read-%d", i), "Look something up.", gatewayTool("call_1", "read", map[string]any{"path": "no-such-file.txt"}), gatewayText("Done."))
					record(fmt.Sprintf("bot %d tool", i))
				}
			}
			process.stop(t)
			numbers[index] = conversationNumbers(t, bin.name, data)
		})
	}
	if len(caps[0]) == 0 || len(caps[0]) != len(caps[1]) {
		t.Fatalf("PiG made %d requests, Octet %d", len(caps[0]), len(caps[1]))
	}
	for i := range caps[0] {
		if caps[0][i] != caps[1][i] {
			t.Errorf("PiG %q, Octet %q", caps[0][i], caps[1][i])
		}
	}
	// The numbers themselves: every conversation of Go's durable store against the Rust server's ledger.
	if fmt.Sprint(numbers[0]) != fmt.Sprint(numbers[1]) {
		t.Errorf("conversation numbers differ:\nPiG   %v\nOctet %v", numbers[0], numbers[1])
	}
	digits := map[int]bool{}
	for _, number := range numbers[0] {
		digits[len(strconv.FormatInt(number, 10))] = true
	}
	if len(numbers[0]) != bots || !digits[1] || !digits[2] || !digits[3] || !digits[4] {
		t.Fatalf("the run did not cross 10, 100 and 1000: %d conversations, digits %v", len(numbers[0]), digits)
	}
	// The window must have held the cap to the transcript, or no digit could show in a request.
	distinct := map[string]bool{}
	for _, line := range caps[0] {
		if strings.Contains(line, " intro request 0") {
			_, cap, _ := strings.Cut(line, ": ")
			distinct[cap] = true
		}
	}
	if len(distinct) < 3 {
		t.Fatalf("only %d different caps on the bots' first requests: the digits never moved the request", len(distinct))
	}
}

// conversationNumbers reads the numbers the server gave its conversations, in order: Go's from its durable store, the
// Rust server's from the ledger it keeps beside the data.
func conversationNumbers(t *testing.T, runtime, data string) []int64 {
	t.Helper()
	var numbers []int64
	if runtime == "PiG" {
		db, err := sql.Open("sqlite3", "file:"+filepath.Join(data, "durable.db")+"?mode=ro")
		if err != nil {
			t.Fatal(err)
		}
		defer db.Close()
		rows, err := db.Query("SELECT id FROM conversations ORDER BY id")
		if err != nil {
			t.Fatal(err)
		}
		defer rows.Close()
		for rows.Next() {
			var id int64
			if err := rows.Scan(&id); err != nil {
				t.Fatal(err)
			}
			numbers = append(numbers, id)
		}
		return numbers
	}
	raw, err := os.ReadFile(filepath.Join(data, ".pig-mints.json"))
	if err != nil {
		t.Fatal(err)
	}
	var ledger struct {
		Conversations map[string]struct {
			ID int64 `json:"id"`
		} `json:"conversations"`
	}
	if err := json.Unmarshal(raw, &ledger); err != nil {
		t.Fatal(err)
	}
	for _, conversation := range ledger.Conversations {
		numbers = append(numbers, conversation.ID)
	}
	slices.Sort(numbers)
	return numbers
}

// seedGatewayProvider registers the Radius test provider and makes it the default, with the model's window as given.
func seedGatewayProvider(t *testing.T, data string, window int64) {
	t.Helper()
	prefs, err := settings.Open(filepath.Join(data, "settings.json"))
	if err != nil {
		t.Fatal(err)
	}
	reg := providers.Registry{Settings: prefs, Secrets: providers.NewKeychain(filepath.Join(data, "provider-keys"))}
	if err := reg.Save([]providers.Provider{{
		ID: "radius-probe", Name: "Radius", Type: "radius", Enabled: true,
		Connections: []contract.ProviderConnection{{ID: "radius-probe", Enabled: true}},
		Models:      []providers.Model{{ID: "balanced", Tags: []string{"text"}, Enabled: true, ContextWindow: window}},
	}}); err != nil {
		t.Fatal(err)
	}
	if err := reg.SetKey("radius-probe", "radius-disposable-key-1234"); err != nil {
		t.Fatal(err)
	}
	providerID, defaultModel := "radius-probe", "balanced"
	if _, err := prefs.Update(contract.SettingsPatch{DefaultProvider: &providerID, DefaultModel: &defaultModel}); err != nil {
		t.Fatal(err)
	}
}
