//go:build unix

package evals

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustServeMultiHandback(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	goBin, rustBin, worker = absoluteOctetPath(t, goBin), absoluteOctetPath(t, rustBin), absoluteOctetPath(t, worker)
	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	if err := os.Mkdir(data, 0700); err != nil {
		t.Fatal(err)
	}

	const freshAgent = "z-handback-fresh" // Sorts after agentID for the publication failpoint.
	definitions := []agentruntime.Definition{
		{Agent: contract.Agent{ID: agentID, Name: "Imported chat", Model: evalModel}, Tools: []string{}},
		{Agent: contract.Agent{ID: freshAgent, Name: "Fresh chat", Model: evalModel}, Tools: []string{}},
	}
	agents := filepath.Join(data, "agents.json")
	body, err := json.Marshal(definitions)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(agents, body, 0600); err != nil {
		t.Fatal(err)
	}

	const importedUser, importedReply = "The orchard ledger opens on Go.", "The orchard ledger is open."
	const continuedUser, continuedReply = "Add an amber plum on Rust.", "The amber plum is recorded."
	const freshUser, freshReply = "Start the blue  notebook.\n雪", "The blue notebook is ready.  Café ☕"
	const replayImported, replayFresh = "Read back the orchard ledger.", "Read back the blue notebook."
	const replayImportedReply, replayFreshReply = "The orchard ledger holds one plum.", "The blue notebook holds one entry."
	imported := []string{importedUser, importedReply, continuedUser, continuedReply, replayImported}
	fresh := []string{freshUser, freshReply, replayFresh}
	step := func(reply string, history, other []string) Step {
		return Fixed(func(req *ChatRequest) error {
			return checkMultiHandbackContext(req, history, other)
		}, TextReply(reply))
	}
	provider := StartEmulator([]Step{
		step(importedReply, imported[:1], fresh),
		step(continuedReply, imported[:3], fresh),
		step(freshReply, fresh[:1], imported),
		step(replayImportedReply, imported, fresh),
		step(replayFreshReply, fresh, imported),
	})
	t.Cleanup(func() {
		provider.Close()
		if failures := provider.Failures(); len(failures) > 0 {
			t.Logf("provider fixture failures: %v", failures)
		}
	})
	env := []string{"POLYMUX_MODEL_URL=" + provider.URL, "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}
	goServer := serveBinary{file: goBin, runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
		env:   append(slices.Clone(env), "POLYMUX_AGENTS="+agents)}
	rustServer := func(agent string, options ...string) serveBinary {
		return serveBinary{file: rustBin, runtime: "Octet", env: env,
			flags: append([]string{"--octet-worker", worker, "--octet-agent", agent}, options...)}
	}
	incumbent := startServe(t, goServer, home, data)
	owner := serveOwner(t, data)
	client := &http.Client{Timeout: 5 * time.Second}
	defer client.CloseIdleConnections()
	location := url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=rw&_busy_timeout=500"}
	db, err := sql.Open("sqlite3", location.String())
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	pointer := func(agent string) string {
		t.Helper()
		var path string
		if err := db.QueryRowContext(t.Context(), "SELECT path FROM sessions WHERE agent_id=?", agent).Scan(&path); err != nil {
			t.Fatalf("read %s session pointer: %v", agent, err)
		}
		return path
	}
	send := func(server serveProcess, agent, id, text, reply string) {
		t.Helper()
		body, err := json.Marshal(contract.SendRequest{ID: id, Text: text, AttachmentIDs: []string{}})
		if err != nil {
			t.Fatal(err)
		}
		serveRequest(t, client, "POST", server.url+"/threads/"+agent+"/messages", owner, string(body), 202).Body.Close()
		turn := awaitServeTurn(t, db, id, "completed", "done")
		if turn.text != reply || turn.attempt != 1 {
			t.Fatalf("%s: got reply %q on attempt %d, want %q on attempt one", id, turn.text, turn.attempt, reply)
		}
	}

	send(incumbent, agentID, "handback-go-imported", importedUser, importedReply)
	incumbent.stop(t)
	pig := pointer(agentID)
	before := multiHandbackConversations(t, data)
	if len(before) != 1 || pig != fmt.Sprintf("durable:%d", before[0]) {
		t.Fatalf("Go did not create the original PiG conversation: pointer=%q conversations=%v", pig, before)
	}
	rustA := startServe(t, rustServer(agentID, "--import-pig"), home, data)
	send(rustA, agentID, "handback-rust-imported", continuedUser, continuedReply)
	rustA.stop(t)
	// The experimental Rust host admits turns for one agent per process.
	rustB := startServe(t, rustServer(freshAgent), home, data)
	send(rustB, freshAgent, "handback-rust-fresh", freshUser, freshReply)

	const update = "multi-text-handback-eval"
	tokenFile := filepath.Join(data, "devices", "local-token")
	drain := func(binary string, server serveProcess, options ...string) {
		t.Helper()
		args := []string{"drain", "--url", server.url, "--token-file", tokenFile, "--id", update}
		ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
		defer cancel()
		if out, err := exec.CommandContext(ctx, binary, append(args, options...)...).CombinedOutput(); err != nil {
			t.Fatalf("drain %v: %v: %s", options, err, out)
		}
	}
	drain(rustBin, rustB)
	rustB.stop(t)
	oldA, oldB := pointer(agentID), pointer(freshAgent)
	if oldA == oldB || !strings.HasPrefix(oldA, "octet:") || !strings.HasPrefix(oldB, "octet:") {
		t.Fatalf("expected distinct Octet pointers: %q and %q", oldA, oldB)
	}
	checkSeal := func() {
		t.Helper()
		if value, err := os.ReadFile(filepath.Join(data, "maintenance")); err != nil || string(value) != update {
			t.Fatalf("maintenance seal = %q (%v), want %q", value, err, update)
		}
	}
	checkSeal()

	// Skip only the second update, after the first pointer is visible inside
	// the publishing transaction. A zero-row update must roll the first back.
	trigger := fmt.Sprintf(`CREATE TRIGGER handback_skip_second BEFORE UPDATE OF path ON sessions
		WHEN OLD.agent_id = '%s' AND EXISTS (
			SELECT 1 FROM sessions WHERE agent_id = '%s' AND path GLOB 'durable:*'
		)
		BEGIN SELECT RAISE(IGNORE); END`, freshAgent, agentID)
	execSQL := func(statement string) {
		t.Helper()
		if _, err := db.ExecContext(t.Context(), statement); err != nil {
			t.Fatal(err)
		}
	}
	execSQL(trigger)
	handback := func() ([]byte, error) {
		t.Helper()
		ctx, cancel := context.WithTimeout(t.Context(), 50*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, goBin, "handback-fixture", data, worker, update)
		cmd.Env = []string{"HOME=" + home, "TMPDIR=" + os.TempDir(), "POLYMUX_RUST_HANDBACK_FIXTURE=1"}
		out, err := cmd.CombinedOutput()
		if ctx.Err() != nil {
			t.Fatalf("offline fixture timed out: %s", out)
		}
		return out, err
	}
	out, failure := handback()
	if failure == nil {
		t.Fatalf("handback accepted the skipped second pointer update: %s", out)
	}
	if gotA, gotB := pointer(agentID), pointer(freshAgent); gotA != oldA || gotB != oldB {
		t.Fatalf("failed publication changed pointers: (%q, %q) → (%q, %q); CLI: %s", oldA, oldB, gotA, gotB, out)
	}
	checkSeal()
	allocated := multiHandbackConversations(t, data)
	if len(allocated) != len(before)+1 || !slices.Equal(allocated[:len(before)], before) {
		t.Fatalf("failed publication must stage exactly one fresh PiG conversation: %v → %v; CLI: %v: %s",
			before, allocated, failure, out)
	}
	freshPiG := fmt.Sprintf("durable:%d", allocated[len(before)])
	execSQL("DROP TRIGGER handback_skip_second")

	if out, err := handback(); err != nil {
		t.Fatalf("offline handback retry: %v: %s", err, out)
	}
	if gotA, gotB := pointer(agentID), pointer(freshAgent); gotA != pig || gotB != freshPiG {
		t.Fatalf("retried handback published (%q, %q), want (%q, %q)", gotA, gotB, pig, freshPiG)
	}
	if got := multiHandbackConversations(t, data); !slices.Equal(got, allocated) {
		t.Fatalf("retry allocated additional PiG conversations: %v → %v", allocated, got)
	}
	checkSeal()
	t.Log("second pointer update was skipped; neither pointer published, and the retry reused the one fresh PiG allocation")

	resumed := startServe(t, goServer, home, data)
	drain(goBin, resumed, "--cancel")
	send(resumed, agentID, "handback-go-replay-imported", replayImported, replayImportedReply)
	send(resumed, freshAgent, "handback-go-replay-fresh", replayFresh, replayFreshReply)
	resumed.stop(t)
	if err := provider.Done(); err != nil {
		t.Fatal(err)
	}
	t.Log("Go replayed both histories in order with no messages from the other chat")
}

func checkMultiHandbackContext(req *ChatRequest, history, other []string) error {
	var count int
	for _, message := range req.Messages {
		text := contentText(message.Content)
		for _, foreign := range other {
			if strings.Contains(text, foreign) {
				return fmt.Errorf("provider saw text from the other chat: %q", foreign)
			}
		}
		if message.Role == "system" || message.Role == "developer" {
			continue
		}
		if count >= len(history) {
			return fmt.Errorf("provider got extra history: %s %q", message.Role, text)
		}
		want := history[count]
		role := "assistant"
		if count%2 == 0 {
			role = "user"
			// The host can prepend time and policy context to a user message.
			prefix, ok := strings.CutSuffix(text, want)
			if ok {
				for _, fixture := range history {
					if strings.Contains(prefix, fixture) {
						return fmt.Errorf("provider saw duplicate chat text in the user prefix: %q", fixture)
					}
				}
				text = want
			}
		}
		if message.Role != role || text != want {
			return fmt.Errorf("provider message %d = %s %q, want %s %q", count, message.Role, text, role, want)
		}
		count++
	}
	if count != len(history) {
		return fmt.Errorf("provider got %d chat messages, want %d", count, len(history))
	}
	return nil
}

func multiHandbackConversations(t *testing.T, data string) []int64 {
	t.Helper()
	location := url.URL{Scheme: "file", Path: filepath.Join(data, "durable.db"), RawQuery: "mode=ro"}
	db, err := sql.Open("sqlite", location.String())
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	rows, err := db.QueryContext(t.Context(), "SELECT id FROM conversations ORDER BY id")
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var ids []int64
	for rows.Next() {
		var id int64
		if err := rows.Scan(&id); err != nil {
			t.Fatal(err)
		}
		ids = append(ids, id)
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return ids
}
