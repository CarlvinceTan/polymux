//go:build linux

package evals

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// From this directory, with POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and
// POLYMUX_OCTET_HOST set to native binaries:
//
//	go test -count=1 -v -tags sqlite_fts5 $(go list -f '{{join .GoFiles " "}}') scenarios_test.go rust_serve_test.go rust_serve_turn_test.go rust_serve_registry_test.go rust_serve_multi_bot_test.go -run '^TestRustServeMultiBot$'
func TestRustServeMultiBot(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST to native binaries")
	}
	home := t.TempDir()
	data := filepath.Join(home, "data")
	seal := filepath.Join(data, "maintenance")
	const update = "multi-bot-registry-eval"
	const a, b = "orchard", "notebook"
	bots := [2]multiBot{
		{id: a, transcript: []string{
			"Open the orchard ledger.", "The orchard ledger is open.",
			"Add a green  plum.\nCafé", "The green plum is recorded.",
			"Read back the orchard ledger.", "The orchard has one plum.",
		}},
		{id: b, transcript: []string{
			"Open the blue notebook.", "The blue notebook is open.",
			"Add an entry for 雪.", "The snow entry is recorded.",
			"Read back the blue notebook.", "The notebook has one entry.",
		}},
	}
	held, released, closed := make(chan struct{}), make(chan struct{}), make(chan struct{})
	first := HoldReply(bots[0].transcript[3], released, func() { close(held) }, func() { close(closed) })
	responses := [2]Response{first, TextReply(bots[1].transcript[3])}
	gates := [2]<-chan struct{}{nil, held}
	for i := range bots {
		bots[i].startProvider(t, bots[1-i], seal, responses[i], gates[i])
	}
	seedMultiBots(t, data, bots[:])

	pig := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	octet := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agents", a + "," + b}}
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	location := url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}
	db, err := sql.Open("sqlite3", location.String())
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	incumbent := startServe(t, pig, home, data)
	owner := serveOwner(t, data)
	send := func(server serveProcess, bot multiBot, turn, status int) {
		t.Helper()
		body, err := json.Marshal(contract.SendRequest{ID: bot.job(turn), Text: bot.transcript[2*turn]})
		if err != nil {
			t.Fatal(err)
		}
		serveRequest(t, client, "POST", server.url+"/threads/"+bot.id+"/messages", owner, string(body), status).Body.Close()
	}
	finish := func(bot multiBot, turn int) serveTurn {
		t.Helper()
		got := awaitServeTurn(t, db, bot.job(turn), "completed", "done")
		if got.reply != "done" || got.attempt != 1 || got.text != bot.transcript[2*turn+1] {
			t.Fatalf("%s: unexpected persisted reply: %+v", bot.job(turn), got)
		}
		return got
	}
	maintenance := func(server serveProcess, action, want string) string {
		t.Helper()
		body, _ := json.Marshal(map[string]string{"id": update, "action": action})
		res := serveRequest(t, client, "POST", server.url+"/maintenance", owner, string(body), 200)
		defer res.Body.Close()
		var status struct {
			State, Instance string
			Active, Blocked int
		}
		if err := json.NewDecoder(res.Body).Decode(&status); err != nil || status.State != want ||
			status.Instance == "" || (want == "ready" && (status.Active != 0 || status.Blocked != 0)) {
			t.Fatalf("maintenance %s = %+v (%v), want %q", action, status, err, want)
		}
		return status.Instance
	}
	pointers := func(prefix string) [2]string {
		t.Helper()
		var paths [2]string
		for i, bot := range bots {
			err := db.QueryRowContext(t.Context(), "SELECT path FROM sessions WHERE agent_id=?", bot.id).Scan(&paths[i])
			if err != nil || !strings.HasPrefix(paths[i], prefix) {
				t.Fatalf("%s pointer = %q (%v), want %s", bot.id, paths[i], err, prefix)
			}
		}
		if paths[0] == paths[1] {
			t.Fatalf("both agents share a session: %q", paths[0])
		}
		return paths
	}
	checkSealed := func(before [2]string) {
		t.Helper()
		if contents, err := os.ReadFile(seal); err != nil || string(contents) != update {
			t.Fatalf("maintenance seal = %q (%v), want %q", contents, err, update)
		}
		if got := pointers("durable:"); got != before {
			t.Fatalf("session pointers changed while sealed: %q → %q", before, got)
		}
		for _, bot := range bots {
			var state string
			err := db.QueryRowContext(t.Context(), "SELECT state FROM jobs WHERE id=?", bot.job(1)).Scan(&state)
			if err != nil || state != "queued" || bot.provider.Count() != 1 {
				t.Fatalf("%s while sealed: job=%q (%v), requests=%d", bot.id, state, err, bot.provider.Count())
			}
		}
	}

	var originals [2]serveTurn
	for i, bot := range bots {
		send(incumbent, bot, 0, 202)
		originals[i] = finish(bot, 0)
	}
	before := pointers("durable:")
	maintenance(incumbent, "begin", "draining")
	for _, bot := range bots {
		send(incumbent, bot, 1, 202)
	}
	goInstance := maintenance(incumbent, "seal", "ready")
	checkSealed(before)
	incumbent.stop(t)

	importer := octet
	importer.flags = append(importer.flags, "--import-pig")
	candidate := startServe(t, importer, home, data)
	if got := maintenance(candidate, "confirm", "ready"); got == goInstance {
		t.Fatal("Rust reused the Go maintenance instance")
	}
	for _, bot := range bots {
		send(candidate, bot, 2, 503)
	}
	checkSealed(before)
	t.Log("both followups remained queued with their original PiG pointers under the inherited seal")

	maintenance(candidate, "cancel", "running")
	serveRequest(t, client, "POST", candidate.url+"/threads/shelf/messages", owner,
		`{"id":"unlisted-attempt","text":"Leave the shelf alone."}`, 404).Body.Close()
	var unlistedJobs int
	if err := db.QueryRowContext(t.Context(), "SELECT count(*) FROM jobs WHERE thread_id='shelf'").Scan(&unlistedJobs); err != nil || unlistedJobs != 0 {
		t.Fatalf("unlisted bot jobs = %d (%v)", unlistedJobs, err)
	}
	waitServeSignal(t, held, "orchard provider did not reach its held turn")
	doneB := finish(bots[1], 1)
	select {
	case <-closed:
		t.Fatal("orchard provider closed before the notebook finished")
	default:
	}
	awaitServeTurn(t, db, bots[0].job(1), "running", "running")
	close(released)
	doneA := finish(bots[0], 1)
	saved := pointers("octet:")
	candidate.stop(t)
	t.Log("the notebook finished while the orchard provider was held; both imported their own ordered transcript")

	alias := filepath.Join(data, "octet", "shelf.jsonl")
	if err := os.Symlink(strings.TrimPrefix(saved[0], "octet:"), alias); err != nil {
		t.Fatal(err)
	}
	writable, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer writable.Close()
	if err := writable.SaveSession(t.Context(), "shelf", "octet:"+alias); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 8*time.Second)
	out, err := octet.command(ctx, home, data).CombinedOutput()
	cancel()
	if err == nil || !strings.Contains(string(out), "missing or linked Octet transcript") {
		t.Fatalf("unlisted transcript alias was not refused: %v\n%s", err, out)
	}
	if _, err := writable.DB.ExecContext(t.Context(), "DELETE FROM sessions WHERE agent_id='shelf'"); err != nil {
		t.Fatal(err)
	}
	if err := writable.Close(); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(alias); err != nil {
		t.Fatal(err)
	}

	restarted := startServe(t, octet, home, data)
	if got := pointers("octet:"); got != saved {
		t.Fatalf("restart changed the Octet pointers: %q → %q", saved, got)
	}
	for i, bot := range bots {
		if got := finish(bot, 0); got != originals[i] {
			t.Fatalf("restart or migration changed the original %s reply: %+v → %+v", bot.id, originals[i], got)
		}
		send(restarted, bot, 2, 202)
		finish(bot, 2)
	}
	if got := pointers("octet:"); got != saved {
		t.Fatalf("restarted turns changed the Octet pointers: %q → %q", saved, got)
	}
	if got := [2]serveTurn{finish(bots[0], 1), finish(bots[1], 1)}; got != [2]serveTurn{doneA, doneB} {
		t.Fatalf("restart changed an imported followup: %+v", got)
	}
	restarted.stop(t)
	for _, bot := range bots {
		if err := bot.provider.Done(); err != nil {
			t.Fatalf("%s provider: %v", bot.id, err)
		}
	}
	t.Log("both restarted bots reused their own Octet histories and pinned provider, model, header and scoped key")
}

type multiBot struct {
	id         string
	transcript []string
	provider   *Emulator
}

func (b multiBot) job(turn int) string { return fmt.Sprintf("%s-%d", b.id, turn+1) }

func (b multiBot) model() string { return b.id + "-model" }

func (b multiBot) key() string { return "disposable-" + b.id + "-key" }

func (b *multiBot) startProvider(t *testing.T, other multiBot, seal string, followup Response, gate <-chan struct{}) {
	t.Helper()
	provider := &Emulator{model: b.model(), key: b.key()}
	for turn, reply := range []Response{TextReply(b.transcript[1]), followup, TextReply(b.transcript[5])} {
		provider.steps = append(provider.steps, Fixed(func(req *ChatRequest) error {
			if turn > 0 {
				if _, err := os.Stat(seal); !os.IsNotExist(err) {
					return fmt.Errorf("provider asked before activation: %v", err)
				}
			}
			if turn == 1 && gate != nil {
				// The notebook must finish within the orchard's held request.
				select {
				case <-gate:
				case <-t.Context().Done():
					return t.Context().Err()
				case <-time.After(12 * time.Second):
					return fmt.Errorf("orchard provider did not enter the hold")
				}
			}
			return checkMultiBotHistory(req, b.transcript[:2*turn+1], other.transcript)
		}, reply))
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if got := r.Header.Values("X-Multi-Bot"); len(got) != 1 || got[0] != b.id {
			provider.mu.Lock()
			provider.fail(fmt.Sprintf("registry header = %q, want [%q]", got, b.id))
			provider.mu.Unlock()
			http.Error(w, "wrong fixture header", 400)
			return
		}
		provider.serve(w, r)
	}))
	provider.URL = server.URL + "/v1"
	b.provider = provider
	t.Cleanup(func() {
		server.Close()
		if failures := provider.Failures(); len(failures) > 0 {
			t.Logf("%s provider fixture failures: %v", b.id, failures)
		}
	})
}

func checkMultiBotHistory(req *ChatRequest, history, other []string) error {
	var index int
	for _, msg := range req.Messages {
		text := contentText(msg.Content)
		for _, foreign := range other {
			if strings.Contains(text, foreign) {
				return fmt.Errorf("saw text from the other chat: %q", foreign)
			}
		}
		if msg.Role == "system" || msg.Role == "developer" {
			continue
		}
		if index >= len(history) {
			return fmt.Errorf("extra history: %s %q", msg.Role, text)
		}
		want, role := history[index], "assistant"
		if index%2 == 0 {
			role = "user"
			// Go and Rust prepend product and clock context to user turns.
			prefix, ok := strings.CutSuffix(text, want)
			if ok {
				for _, marker := range history {
					if strings.Contains(prefix, marker) {
						return fmt.Errorf("repeated conversation text in the user prefix: %q", marker)
					}
				}
				text = want
			}
		}
		if msg.Role != role || text != want {
			return fmt.Errorf("message %d = %s %q, want %s %q", index, msg.Role, text, role, want)
		}
		index++
	}
	if index != len(history) {
		return fmt.Errorf("saw %d transcript messages, want %d", index, len(history))
	}
	return nil
}

func seedMultiBots(t *testing.T, data string, bots []multiBot) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	prefs, err := settings.Open(filepath.Join(data, "settings.json"))
	if err != nil {
		t.Fatal(err)
	}
	reg := providers.Registry{Settings: prefs, Secrets: providers.NewKeychain(filepath.Join(data, "provider-keys"))}
	var definitions []providers.Provider
	for _, bot := range bots {
		agent := contract.Agent{ID: bot.id, Name: bot.id, Model: bot.model(), Provider: bot.id,
			Reasoning: "off", Fallback: &contract.AgentFallback{Mode: "off"}}
		body, err := json.Marshal(agentruntime.Definition{Agent: agent, Tools: []string{}})
		if err != nil {
			t.Fatal(err)
		}
		if err := db.SaveDefinition(t.Context(), agent, body); err != nil {
			t.Fatal(err)
		}
		definitions = append(definitions, providers.Provider{
			ID: bot.id, Name: bot.id, Type: "custom", Enabled: true, BaseURL: bot.provider.URL,
			Headers:     map[string]string{"X-Multi-Bot": bot.id},
			Connections: []contract.ProviderConnection{{ID: bot.id, Enabled: true}},
			Models: []providers.Model{
				{ID: bot.model(), Tags: []string{"text"}, Enabled: true, ContextWindow: 32768},
				{ID: "never-use-default", Tags: []string{"text"}, Enabled: true},
			},
		})
	}
	idle := contract.Agent{ID: "shelf", Name: "Shelf", Provider: bots[0].id, Model: bots[0].model(),
		Reasoning: "off", Fallback: &contract.AgentFallback{Mode: "off"}}
	body, err := json.Marshal(agentruntime.Definition{Agent: idle, Tools: []string{}})
	if err != nil {
		t.Fatal(err)
	}
	if err := db.SaveDefinition(t.Context(), idle, body); err != nil {
		t.Fatal(err)
	}
	if err := reg.Save(definitions); err != nil {
		t.Fatal(err)
	}
	provider, model := bots[0].id, "never-use-default"
	if _, err := prefs.Update(contract.SettingsPatch{DefaultProvider: &provider, DefaultModel: &model}); err != nil {
		t.Fatal(err)
	}
	for _, bot := range bots {
		if err := reg.SetKey(bot.id, bot.key()); err != nil {
			t.Fatal(err)
		}
	}
}
