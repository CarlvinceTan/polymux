//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeQueuedIntro(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	const (
		introJob = "created:" + agentID
		greeting = "Hello! I'm here.\n\nWhat would you like me to help with?"
		nextID   = "after-intro"
		nextText = "What did you say to introduce yourself?"
		answer   = "I asked what you would like help with."
	)
	var reference []introHistory
	for _, bin := range []serveBinary{
		{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}},
		{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID}},
	} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			home := t.TempDir()
			data, hidden := seedQueuedIntro(t, home)
			provider := StartEmulator([]Step{
				Fixed(nil, TextReply(greeting)),
				Fixed(nil, TextReply(answer)),
			})
			t.Cleanup(provider.Close)
			bin.env = []string{"POLYMUX_MODEL_URL=" + provider.URL, "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey}
			client := &http.Client{Timeout: 8 * time.Second}
			defer client.CloseIdleConnections()
			file := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
			db, err := sql.Open("sqlite3", file)
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()

			process := startServe(t, bin, home, data)
			owner := serveOwner(t, data)
			intro := awaitServeTurn(t, db, introJob, "completed", "done")
			if intro.text != greeting || intro.reply != "done" || intro.attempt != 1 {
				t.Fatalf("queued introduction did not settle: %+v", intro)
			}
			pointer := checkServeIntro(t, client, process, owner, db, intro, hidden)
			process.stop(t)

			process = startServe(t, bin, home, data)
			if got := awaitServeTurn(t, db, introJob, "completed", "done"); got != intro {
				t.Fatalf("restart changed the introduction: %+v -> %+v", intro, got)
			}
			if got := checkServeIntro(t, client, process, owner, db, intro, hidden); got != pointer {
				t.Fatalf("restart changed the saved session: %s -> %s", pointer, got)
			}
			if provider.Count() != 1 {
				t.Fatalf("restart replayed the introduction: %d requests", provider.Count())
			}
			body, err := json.Marshal(contract.SendRequest{ID: nextID, Text: nextText, AttachmentIDs: []string{}})
			if err != nil {
				t.Fatal(err)
			}
			endpoint := process.url + "/threads/" + agentID + "/messages"
			serveRequest(t, client, "POST", endpoint, owner, string(body), 202).Body.Close()
			next := awaitServeTurn(t, db, nextID, "completed", "done")
			if next.text != answer || next.reply != "done" {
				t.Fatalf("next turn did not settle: %+v", next)
			}
			serveRequest(t, client, "POST", endpoint, owner, string(body), 200).Body.Close()
			checkServeEvents(t, client, process, owner, intro, next)
			process.stop(t)
			if err := provider.Done(); err != nil || provider.Count() != 2 {
				t.Fatalf("intro or next turn was replayed: %d requests (%v)", provider.Count(), err)
			}

			requests := provider.Requests()
			initial := serveIntroHistory(requests[0].Messages)
			history := serveIntroHistory(requests[1].Messages)
			wantIntro := introHistory{"user", []string{"<clock>", hidden}}
			wantReply := introHistory{"assistant", []string{greeting}}
			if !reflect.DeepEqual(initial, []introHistory{wantIntro}) ||
				len(history) != 3 || !reflect.DeepEqual(history[:2], []introHistory{wantIntro, wantReply}) ||
				history[2].role != "user" || !strings.Contains(strings.Join(history[2].parts, "\n"), nextText) {
				t.Fatalf("provider context did not preserve intro and reply: initial=%+v next=%+v", initial, history)
			}
			// The new turn's tools, system prompt and request-time memory are outside this slice.
			if bin.runtime == "PiG" {
				reference = history[:2]
			} else if !reflect.DeepEqual(history[:2], reference) {
				t.Fatalf("prior provider turns differ: Go %+v, Rust %+v", reference, history[:2])
			}
			t.Log("one hidden intro, one persisted greeting; restart and duplicate POST retain the original provider history")
		}) {
			return
		}
	}
}

func TestRustServeQueuedIntroCrash(t *testing.T) {
	binary, worker := reactionBinaries(t)
	const job = "created:" + agentID
	home := t.TempDir()
	data, hidden := seedQueuedIntro(t, home)
	held, closed := make(chan struct{}), make(chan struct{})
	provider := StartEmulator([]Step{
		Fixed(nil, HoldReply("", nil, func() { close(held) }, func() { close(closed) })),
		Fixed(nil, TextReply("Continued without repeating the introduction.")),
	})
	t.Cleanup(provider.Close)
	bin := serveBinary{
		file: absoluteOctetPath(t, binary), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID},
		env:   []string{"POLYMUX_MODEL_URL=" + provider.URL, "POLYMUX_MODEL=" + evalModel, "POLYMUX_MODEL_KEY=" + evalKey},
	}
	file := (&url.URL{Scheme: "file", Path: filepath.Join(data, "polymux.db"), RawQuery: "mode=ro&_busy_timeout=500"}).String()
	db, err := sql.Open("sqlite3", file)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	process := startServe(t, bin, home, data)
	owner := serveOwner(t, data)
	waitServeSignal(t, held, "provider did not receive the introduction")
	before := awaitServeTurn(t, db, job, "running", "running")
	var path string
	if err := db.QueryRowContext(t.Context(), "SELECT path FROM sessions WHERE agent_id=?", agentID).Scan(&path); err != nil ||
		!strings.HasPrefix(path, "octet:") {
		t.Fatalf("provider started before the session was committed: %q (%v)", path, err)
	}
	crashServe(t, process)
	waitServeSignal(t, closed, "provider connection survived host crash")

	process = startServe(t, bin, home, data)
	failed := awaitServeTurn(t, db, job, "failed", "done")
	if failed.reply != "error" || failed.code != "provider" || failed.id != before.id ||
		failed.replyID != before.replyID || failed.attempt != before.attempt+1 || provider.Count() != 1 {
		t.Fatalf("interrupted introduction was not settled without replay: before=%+v after=%+v requests=%d", before, failed, provider.Count())
	}
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	const next = `{"id":"after-crashed-intro","text":"Continue after the interruption.","attachmentIDs":[]}`
	serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", owner, next, 202).Body.Close()
	followup := awaitServeTurn(t, db, "after-crashed-intro", "completed", "done")
	checkServeEvents(t, client, process, owner, failed, followup)
	process.stop(t)
	if err := provider.Done(); err != nil || provider.Count() != 2 {
		t.Fatalf("unexpected provider requests after interruption: %d (%v)", provider.Count(), err)
	}
	requests := provider.Requests()
	if !strings.Contains(requestText(requests[0]), hidden) || !strings.Contains(requestText(requests[1]), "Continue after the interruption.") {
		t.Fatal("provider did not receive the intended turns")
	}
}

func seedQueuedIntro(t *testing.T, home string) (data, hidden string) {
	t.Helper()
	data = filepath.Join(home, "data")
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	agent := contract.Agent{ID: agentID, Name: "Serve probe", Model: evalModel}
	def, err := json.Marshal(agentruntime.Definition{Agent: agent, Tools: []string{}})
	if err != nil {
		t.Fatal(err)
	}
	if err := db.CreateDefinition(t.Context(), agent, def, nil, nil, contract.Agent{}); err != nil {
		t.Fatal(err)
	}
	job := "created:" + agentID
	work, err := db.Work(t.Context(), job)
	if err != nil {
		t.Fatal(err)
	}
	var state string
	if err := db.DB.QueryRowContext(t.Context(), "SELECT state FROM jobs WHERE id=?", job).Scan(&state); err != nil ||
		state != "queued" || work.Trigger != "created" {
		t.Fatalf("Go did not queue a created job: %s %+v (%v)", state, work, err)
	}
	return data, store.Text(work.Message)
}

func checkServeIntro(t *testing.T, client *http.Client, process serveProcess, owner string, db *sql.DB, intro serveTurn, hidden string) string {
	t.Helper()
	resp := serveRequest(t, client, "GET", process.url+"/threads/"+agentID+"/events?limit=100", owner, "", 200)
	defer resp.Body.Close()
	var events []contract.Event
	if err := json.NewDecoder(resp.Body).Decode(&events); err != nil {
		t.Fatal(err)
	}
	var terminal, replies int
	for _, event := range events {
		if event.Run != nil && event.Run.ID == intro.id {
			if event.Run.SourceMessageID != nil || event.Run.Trigger != "created" {
				t.Fatalf("introduction has a visible source or wrong trigger: %+v", event.Run)
			}
			if event.Type == "run.done" {
				terminal++
				if event.Run.Status != "completed" || event.Run.Outcome == nil || *event.Run.Outcome != "introduced" ||
					event.Run.Summary != "Reply complete" {
					t.Fatalf("wrong intro run outcome: %+v", event.Run)
				}
			}
		}
		if event.Message == nil {
			continue
		}
		if event.Message.ID == "created:"+agentID || strings.Contains(store.Text(*event.Message), hidden) {
			t.Fatal("hidden intro appeared in the event stream")
		}
		if event.Message.ID == intro.replyID {
			if event.Message.ReplyToID != nil || event.Message.Role != "assistant" {
				t.Fatalf("intro reply links to a visible message: %+v", event.Message)
			}
			if event.Type == "message.done" {
				replies++
			}
		}
	}
	if terminal != 1 || replies != 1 {
		t.Fatalf("introduction emitted %d terminal run events and %d terminal replies", terminal, replies)
	}
	var path string
	if err := db.QueryRowContext(t.Context(), "SELECT path FROM sessions WHERE agent_id=?", agentID).Scan(&path); err != nil ||
		!strings.HasPrefix(path, "durable:") && !strings.HasPrefix(path, "octet:") {
		t.Fatalf("introduction did not save an established session: %q (%v)", path, err)
	}
	var count int
	if err := db.QueryRowContext(t.Context(), "SELECT count(*) FROM messages WHERE thread_id=?", agentID).Scan(&count); err != nil || count != 1 {
		t.Fatalf("introduction persisted %d visible messages, want only the greeting (%v)", count, err)
	}
	return path
}

type introHistory struct {
	role  string
	parts []string
}

var introClock = regexp.MustCompile(`Current UTC time: \d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ \([A-Za-z]+\)`)

func serveIntroHistory(messages []ChatMessage) []introHistory {
	var history []introHistory
	for _, message := range messages {
		if message.Role == "user" || message.Role == "assistant" {
			var text string
			var parts []string
			if json.Unmarshal(message.Content, &text) == nil {
				parts = []string{text}
			} else {
				var blocks []struct{ Type, Text string }
				if json.Unmarshal(message.Content, &blocks) != nil {
					return nil
				}
				for _, block := range blocks {
					if block.Type != "text" {
						return nil
					}
					parts = append(parts, block.Text)
				}
			}
			for i := range parts {
				parts[i] = introClock.ReplaceAllString(parts[i], "<clock>")
			}
			history = append(history, introHistory{message.Role, parts})
		}
	}
	return history
}
