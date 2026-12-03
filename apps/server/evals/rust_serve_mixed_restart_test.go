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

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeMixedRestart(t *testing.T) {
	t.Run("first_crash", func(t *testing.T) { mixedRestart(t, false) })
	t.Run("after_requeue", func(t *testing.T) { mixedRestart(t, true) })
}

func mixedRestart(t *testing.T, requeued bool) {
	t.Helper()
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST to native binaries")
	}
	home := t.TempDir()
	data := filepath.Join(home, "data")
	dbFile := filepath.Join(data, "polymux.db")
	bots := []multiBot{
		{id: agentID, transcript: []string{
			"Open the terrarium log.", "The terrarium log is open.",
			"Record a new fern.",
		}},
		{id: "almanac", transcript: []string{
			"Open the tide almanac.", "The tide almanac is open.",
			"Record high tide at 08:30.", "High tide at 08:30 is recorded.",
		}},
	}
	a, b := &bots[0], &bots[1]
	held, closed := make(chan struct{}), make(chan struct{})
	startMixedRestartProvider(t, a, b, HoldReply("", nil, func() { close(held) }, func() { close(closed) }))
	startMixedRestartProvider(t, b, a, TextReply(b.transcript[3]))
	seedMultiBots(t, data, bots)

	location := url.URL{Scheme: "file", Path: dbFile, RawQuery: "mode=ro&_busy_timeout=500"}
	db, err := sql.Open("sqlite3", location.String())
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	pig := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	incumbent := startServe(t, pig, home, data)
	owner := serveOwner(t, data)
	request := func(bot *multiBot, turn int) contract.SendRequest {
		return contract.SendRequest{ID: bot.job(turn), Text: bot.transcript[2*turn], AttachmentIDs: []string{}}
	}
	send := func(server serveProcess, bot *multiBot, turn, status int) {
		t.Helper()
		body, err := json.Marshal(request(bot, turn))
		if err != nil {
			t.Fatal(err)
		}
		serveRequest(t, client, "POST", server.url+"/threads/"+bot.id+"/messages", owner, string(body), status).Body.Close()
	}
	finish := func(bot *multiBot, turn int) serveTurn {
		t.Helper()
		got := awaitServeTurn(t, db, bot.job(turn), "completed", "done")
		if got.reply != "done" || got.attempt != 1 || got.text != bot.transcript[2*turn+1] {
			t.Fatalf("%s persisted the wrong reply: %+v", bot.job(turn), got)
		}
		return got
	}
	pointer := func(bot *multiBot, prefix string) string {
		t.Helper()
		var got string
		err := db.QueryRowContext(t.Context(), "SELECT path FROM sessions WHERE agent_id=?", bot.id).Scan(&got)
		if err != nil || !strings.HasPrefix(got, prefix) {
			t.Fatalf("%s session = %q (%v), want %s pointer", bot.id, got, err, prefix)
		}
		return got
	}
	unsealed := func() {
		t.Helper()
		if _, err := os.Stat(filepath.Join(data, "maintenance")); !os.IsNotExist(err) {
			t.Fatalf("expected an unsealed profile: maintenance stat returned %v", err)
		}
	}

	send(incumbent, a, 0, 202)
	firstA := finish(a, 0)
	send(incumbent, b, 0, 202)
	firstB := finish(b, 0)
	pigB := pointer(b, "durable:")
	if pigA := pointer(a, "durable:"); pigA == pigB {
		t.Fatalf("Go shared a PiG session between the two bots: %q", pigA)
	}
	incumbent.stop(t)
	unsealed()

	rust := absoluteOctetPath(t, rustBin)
	octetWorker := absoluteOctetPath(t, worker)
	single := startServe(t, serveBinary{file: rust, runtime: "Octet single-bot",
		flags: []string{"--octet-worker", octetWorker, "--octet-agent", a.id, "--import-pig"}}, home, data)
	send(single, a, 1, 202)
	waitServeSignal(t, held, "A's provider did not reach the interrupted turn")
	running := awaitServeTurn(t, db, a.job(1), "running", "running")
	octetA := pointer(a, "octet:")
	if got := pointer(b, "durable:"); got != pigB {
		t.Fatalf("single-bot import changed B's PiG pointer: %q → %q", pigB, got)
	}
	crashServe(t, single)
	waitServeSignal(t, closed, "A's provider connection survived the crash")
	if got := awaitServeTurn(t, db, a.job(1), "running", "running"); got != running {
		t.Fatalf("the crashed turn changed before recovery: %+v → %+v", running, got)
	}
	if got := pointer(a, "octet:"); got != octetA {
		t.Fatalf("A's interrupted turn changed its Octet pointer: %q → %q", octetA, got)
	}

	// Add B's queued turn with the Go store, while neither server owns the profile.
	queueMixedRestartTurn(t, dbFile, b.id, request(b, 1))
	unsealed()
	t.Log("crashed profile is unsealed: A is Octet with a running turn; B is PiG with a queued turn")
	multi := serveBinary{file: rust, runtime: "Octet multi-bot",
		flags: []string{"--octet-worker", octetWorker, "--octet-agents", a.id + "," + b.id, "--import-pig"}}
	marker := filepath.Join(data, "maintenance")
	if err := os.WriteFile(marker, []byte("test-mixed-crash-seal"), 0600); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 8*time.Second)
	out, err := multi.command(ctx, home, data).CombinedOutput()
	cancel()
	if err == nil || !strings.Contains(string(out), "refusing sealed startup") {
		t.Fatalf("inconsistent seal did not block startup: %v\n%s", err, out)
	}
	if got := pointer(b, "durable:"); got != pigB {
		t.Fatalf("sealed refusal changed B's PiG pointer: %q → %q", pigB, got)
	}
	if got := awaitServeTurn(t, db, a.job(1), "running", "running"); got != running {
		t.Fatalf("sealed refusal settled A's turn: %+v → %+v", running, got)
	}
	if err := os.Remove(marker); err != nil {
		t.Fatal(err)
	}
	wantRun, wantCode := "failed", "provider"
	if requeued {
		// Materialize the exact durable boundary after the first recovery
		// requeues A, but before a worker claims it for a second attempt.
		storeRequeuedTurn(t, dbFile, running, a.job(1))
		wantRun, wantCode = "interrupted", "interrupted"
	}
	restarted := startServe(t, multi, home, data)
	failed := awaitServeTurn(t, db, a.job(1), wantRun, "done")
	if failed.reply != "error" || failed.code != wantCode ||
		(!requeued && !strings.Contains(failed.detail, "The host stopped while the model was answering")) ||
		failed.attempt != running.attempt+1 || failed.id != running.id || failed.replyID != running.replyID {
		t.Fatalf("restart did not settle A's original interrupted turn: before=%+v after=%+v", running, failed)
	}
	send(restarted, a, 1, 200)
	finish(b, 1)
	if got := pointer(a, "octet:"); got != octetA {
		t.Fatalf("restart changed A's Octet pointer: %q → %q", octetA, got)
	}
	if got := pointer(b, "octet:"); got == octetA {
		t.Fatalf("B imported into A's Octet session: %q", got)
	}
	if got := awaitServeTurn(t, db, a.job(1), wantRun, "done"); got != failed {
		t.Fatalf("retry changed A's settled turn: %+v → %+v", failed, got)
	}
	if got := finish(a, 0); got != firstA {
		t.Fatalf("restart changed A's original reply: %+v → %+v", firstA, got)
	}
	if got := finish(b, 0); got != firstB {
		t.Fatalf("restart changed B's original reply: %+v → %+v", firstB, got)
	}
	checkServeEvents(t, client, restarted, owner, firstA, failed)
	restarted.stop(t)
	for _, bot := range bots {
		if err := bot.provider.Done(); err != nil || bot.provider.Count() != 2 {
			t.Fatalf("%s: expected exactly two provider requests, got %d (%v)", bot.id, bot.provider.Count(), err)
		}
	}
	t.Log("A settled once without replay; B imported its own history and answered its queued turn with its own provider credentials")
}

func storeRequeuedTurn(t *testing.T, file string, turn serveTurn, job string) {
	t.Helper()
	s, err := store.Open(t.Context(), file)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	run, err := s.Run(t.Context(), turn.id)
	if err != nil {
		t.Fatal(err)
	}
	run.Status, run.Activity, run.Summary = "resuming", "", "Resuming from the saved tool result"
	run.Attempt++
	run.Error, run.FinishedAt = nil, nil
	if err := s.RunEvent(t.Context(), "run.update", &run, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := s.DB.ExecContext(t.Context(), "UPDATE jobs SET state='queued' WHERE id=?", job); err != nil {
		t.Fatal(err)
	}
}

func queueMixedRestartTurn(t *testing.T, dbFile, agent string, req contract.SendRequest) {
	t.Helper()
	db, err := store.Open(t.Context(), dbFile)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	_, created, err := db.Accept(t.Context(), store.SendInput{
		ThreadID: agent, Request: req, Parts: []contract.Part{{Kind: contract.PartKindText, Text: &req.Text}},
		Targets: []string{agent}, Routing: "mentions", QueueOnly: true,
	})
	if err != nil || !created {
		t.Fatalf("could not queue %s: created=%t (%v)", req.ID, created, err)
	}
	var state string
	if err := db.DB.QueryRowContext(t.Context(), "SELECT state FROM jobs WHERE id=?", req.ID).Scan(&state); err != nil || state != "queued" {
		t.Fatalf("%s job state = %q (%v), want queued", req.ID, state, err)
	}
}

func startMixedRestartProvider(t *testing.T, bot, other *multiBot, followup Response) {
	t.Helper()
	emulator := &Emulator{model: bot.model(), key: bot.key()}
	for turn, reply := range []Response{TextReply(bot.transcript[1]), followup} {
		emulator.steps = append(emulator.steps, Fixed(func(req *ChatRequest) error {
			return checkMultiBotHistory(req, bot.transcript[:2*turn+1], other.transcript)
		}, reply))
	}
	emulator.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if got := r.Header.Values("X-Multi-Bot"); len(got) != 1 || got[0] != bot.id {
			emulator.mu.Lock()
			emulator.fail(fmt.Sprintf("registry header = %q, want [%q]", got, bot.id))
			emulator.mu.Unlock()
			http.Error(w, "wrong fixture header", 400)
			return
		}
		emulator.serve(w, r)
	}))
	emulator.URL = emulator.server.URL + "/v1"
	bot.provider = emulator
	t.Cleanup(func() {
		emulator.Close()
		if failures := emulator.Failures(); len(failures) != 0 {
			t.Logf("%s provider fixture failures: %v", bot.id, failures)
		}
	})
}
