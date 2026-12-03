//go:build linux

package evals

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

const firstBotRequest = `{"name":"First Bot"}`

// Run on Linux with the server and worker binaries set. From apps/server/evals:
//
//	go test -count=1 -v -tags sqlite_fts5 $(go list -f '{{join .GoFiles " "}}') scenarios_test.go rust_serve_test.go rust_serve_turn_test.go rust_serve_registry_test.go rust_serve_first_bot_test.go -run '^TestRustServeFirstBot$'
func TestRustServeFirstBot(t *testing.T) {
	rustBin, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	bin := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{
		"--octet-worker", absoluteOctetPath(t, worker), "--octet-first-bot",
	}}
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()

	t.Run("create and reconnect", func(t *testing.T) {
		const (
			greeting = "Hello! What would you like my role to be?"
			question = "Can you help me organize my notes?"
			answer   = "Yes, I can help you organize your notes."
			nextID   = "first-bot-followup"
		)
		emulator := &Emulator{model: evalModel, key: registryKey, steps: []Step{
			Fixed(func(req *ChatRequest) error {
				if !strings.Contains(requestText(req), "You were just created.") {
					return fmt.Errorf("first model request did not contain the creation prompt")
				}
				return nil
			}, TextReply(greeting)),
			Fixed(func(req *ChatRequest) error {
				if !slices.ContainsFunc(req.Messages, func(msg ChatMessage) bool {
					return msg.Role == "assistant" && contentText(msg.Content) == greeting
				}) || !strings.Contains(requestText(req), question) {
					return fmt.Errorf("post-restart model request omitted the greeting or follow-up")
				}
				return nil
			}, TextReply(answer)),
		}}
		provider := httptest.NewServer(http.HandlerFunc(emulator.serve))
		t.Cleanup(provider.Close)
		home, data := seedFirstBotProfile(t, provider.URL+"/v1/")
		process := startServe(t, bin, home, data)
		owner := serveOwner(t, data)
		db := firstBotDB(t, data)
		firstBotCounts(t, db, 0, 0)
		var agents []contract.Agent
		firstBotRead(t, client, process.url+"/agents", owner, &agents)
		if agents == nil || len(agents) != 0 {
			t.Fatalf("empty profile /agents = %+v, want []", agents)
		}
		serveRequest(t, client, "POST", process.url+"/agents", "", firstBotRequest, http.StatusUnauthorized).Body.Close()
		firstBotCounts(t, db, 0, 0)

		setDefault := fmt.Sprintf(`{"defaultProvider":%q,"defaultModel":%q,"defaultReasoning":"off"}`, registryID, evalModel)
		serveRequest(t, client, "PATCH", process.url+"/settings", owner, setDefault, http.StatusOK).Body.Close()

		const maintenanceID = "disposable-first-bot-drain"
		serveRequest(t, client, "POST", process.url+"/maintenance", owner,
			`{"id":"`+maintenanceID+`","action":"begin"}`, http.StatusOK).Body.Close()
		firstBotRefused(t, client, process.url, owner, "draining")
		firstBotCounts(t, db, 0, 0)
		serveRequest(t, client, "POST", process.url+"/maintenance", owner,
			`{"id":"`+maintenanceID+`","action":"cancel"}`, http.StatusOK).Body.Close()

		start := make(chan struct{})
		results := make(chan firstBotResult, 2)
		for range cap(results) {
			go func() {
				<-start
				results <- firstBotCreate(t.Context(), client, process.url, owner)
			}()
		}
		close(start)
		var bot contract.Agent
		var statuses []int
		for range cap(results) {
			result := <-results
			if result.err != nil {
				t.Fatal(result.err)
			}
			statuses = append(statuses, result.status)
			if result.status == http.StatusCreated {
				if err := json.Unmarshal(result.body, &bot); err != nil {
					t.Fatalf("POST /agents 201 did not return an Agent: %s (%v)", result.body, err)
				}
			}
		}
		slices.Sort(statuses)
		if !slices.Equal(statuses, []int{http.StatusCreated, http.StatusConflict}) {
			t.Fatalf("concurrent POST /agents returned %v, want [201 409]", statuses)
		}
		if bot.ID == "" || bot.Name != "First Bot" || bot.Provider != registryID || bot.Model != evalModel ||
			bot.Reasoning != "off" || bot.Fallback == nil || bot.Fallback.Mode != "off" {
			t.Fatalf("created Agent did not pin the selected model with reasoning and fallback off: %+v", bot)
		}
		introID := "created:" + bot.ID
		intro := awaitServeTurn(t, db, introID, "completed", "done")
		if intro.text != greeting || intro.reply != "done" || intro.attempt != 1 {
			t.Fatalf("persisted introduction = %+v, want one completed greeting", intro)
		}
		firstBotCounts(t, db, 1, 1)
		process.stop(t)

		process = startServe(t, bin, home, data)
		firstBotRead(t, client, process.url+"/agents", owner, &agents)
		if len(agents) != 1 || agents[0].ID != bot.ID || agents[0].Name != bot.Name {
			t.Fatalf("restart /agents = %+v, want first bot %q", agents, bot.ID)
		}
		messagesURL := process.url + "/threads/" + url.PathEscape(bot.ID) + "/messages"
		var messages []contract.Message
		firstBotRead(t, client, messagesURL, owner, &messages)
		if len(messages) != 1 || messages[0].ID != intro.replyID ||
			messages[0].Role != contract.MessageRoleAssistant || store.Text(messages[0]) != greeting {
			t.Fatalf("restarted chat = %+v, want the original greeting alone", messages)
		}
		body := fmt.Sprintf(`{"id":%q,"text":%q,"attachmentIDs":[]}`, nextID, question)
		serveRequest(t, client, "POST", messagesURL, owner, body, http.StatusAccepted).Body.Close()
		next := awaitServeTurn(t, db, nextID, "completed", "done")
		if next.text != answer || next.reply != "done" {
			t.Fatalf("persisted follow-up = %+v, want %q", next, answer)
		}
		firstBotRead(t, client, messagesURL, owner, &messages)
		if len(messages) != 3 || messages[0].ID != intro.replyID || messages[1].ID != nextID || messages[2].ID != next.replyID ||
			store.Text(messages[0]) != greeting || store.Text(messages[1]) != question || store.Text(messages[2]) != answer {
			t.Fatalf("chat after follow-up = %+v, want one greeting followed by the new exchange", messages)
		}
		firstBotCounts(t, db, 1, 2)
		process.stop(t)
		if err := emulator.Done(); err != nil || emulator.Count() != 2 {
			t.Fatalf("model calls = %d (%v), want exactly one introduction and one follow-up", emulator.Count(), err)
		}
	})

	for _, name := range []string{"invalid default", "missing scoped key"} {
		t.Run(name, func(t *testing.T) {
			home, data := seedFirstBotProfile(t, "http://127.0.0.1:1/v1/")
			switch name {
			case "invalid default":
				prefs, err := settings.Open(filepath.Join(data, "settings.json"))
				if err != nil {
					t.Fatal(err)
				}
				entries := prefs.Providers()
				// Leave the valid alternate model enabled; creation must not use it.
				for i := range entries[0].Models {
					if entries[0].Models[i].ID == "different-default-model" {
						entries[0].Models[i].Enabled = false
					}
				}
				registry := providers.Registry{Settings: prefs}
				if err := registry.Save(entries); err != nil {
					t.Fatal(err)
				}
			case "missing scoped key":
				keys := providers.NewKeychain(filepath.Join(data, "provider-keys"))
				if err := keys.Delete(registryID); err != nil {
					t.Fatal(err)
				}
			}
			process := startServe(t, bin, home, data)
			owner := serveOwner(t, data)
			firstBotRefused(t, client, process.url, owner, name)
			firstBotCounts(t, firstBotDB(t, data), 0, 0)
			process.stop(t)
		})
	}
}

func seedFirstBotProfile(t *testing.T, endpoint string) (home, data string) {
	t.Helper()
	home = t.TempDir()
	data = filepath.Join(home, "data")
	staging := filepath.Join(home, "registry-seed")
	seedRegistryAgent(t, staging, endpoint, "off", "custom")
	if err := os.Mkdir(data, 0700); err != nil {
		t.Fatal(err)
	}
	// Transfer only the Go registry and Linux scoped secrets. The server creates
	// the SQLite profile itself; it has never contained a seeded or deleted bot.
	for _, entry := range []string{"settings.json", "provider-keys"} {
		if err := os.Rename(filepath.Join(staging, entry), filepath.Join(data, entry)); err != nil {
			t.Fatal(err)
		}
	}
	return home, data
}

type firstBotResult struct {
	status int
	body   []byte
	err    error
}

func firstBotCreate(ctx context.Context, client *http.Client, base, owner string) firstBotResult {
	req, err := http.NewRequestWithContext(ctx, "POST", base+"/agents", strings.NewReader(firstBotRequest))
	if err != nil {
		return firstBotResult{err: err}
	}
	req.Header.Set("Authorization", "Bearer "+owner)
	req.Header.Set("Content-Type", "application/json")
	resp, err := client.Do(req)
	if err != nil {
		return firstBotResult{err: err}
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	return firstBotResult{status: resp.StatusCode, body: body, err: err}
}

func firstBotRefused(t *testing.T, client *http.Client, base, owner, why string) {
	t.Helper()
	result := firstBotCreate(t.Context(), client, base, owner)
	if result.err != nil || result.status < 400 {
		t.Fatalf("POST /agents should refuse %s: HTTP %d %s (%v)", why, result.status, result.body, result.err)
	}
}

func firstBotRead(t *testing.T, client *http.Client, endpoint, owner string, dest any) {
	t.Helper()
	resp := serveRequest(t, client, "GET", endpoint, owner, "", http.StatusOK)
	defer resp.Body.Close()
	if err := json.NewDecoder(resp.Body).Decode(dest); err != nil {
		t.Fatalf("decode %s: %v", endpoint, err)
	}
}

func firstBotDB(t *testing.T, data string) *sql.DB {
	t.Helper()
	db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=500")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	return db
}

func firstBotCounts(t *testing.T, db *sql.DB, wantAgents, wantJobs int) {
	t.Helper()
	var agents, threads, definitions, jobs int
	err := db.QueryRowContext(t.Context(), `SELECT
		(SELECT count(*) FROM agents), (SELECT count(*) FROM threads),
		(SELECT count(*) FROM agent_definitions), (SELECT count(*) FROM jobs)`).
		Scan(&agents, &threads, &definitions, &jobs)
	if err != nil || agents != wantAgents || threads != wantAgents || definitions != wantAgents || jobs != wantJobs {
		t.Fatalf("SQLite: agents=%d threads=%d definitions=%d jobs=%d (%v), want %d of each bot row and %d jobs",
			agents, threads, definitions, jobs, err, wantAgents, wantJobs)
	}
}
