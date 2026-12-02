//go:build darwin

package evals

import (
	"bufio"
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"net/http/httputil"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServerOctetPackagedApp(t *testing.T) {
	binary, worker := reactionBinaries(t)
	app := os.Getenv("POLYMUX_PACKAGED_APP")
	if app == "" {
		t.Skip("set POLYMUX_PACKAGED_APP to a disposable Debug Polymux.app from scripts/check.sh")
	}
	app = absoluteOctetPath(t, app)
	launcher, err := filepath.Abs("../../../scripts/run.sh")
	if err != nil {
		t.Fatal(err)
	}
	var referenceAgents, referenceThreads, referenceSidebar, referenceReplay, referenceRead any
	replayPath := "/threads/" + agentID + "/events"
	readPath := "/threads/" + agentID + "/read"
	for i, runtime := range []string{"go", "rust"} {
		if !t.Run(runtime, func(t *testing.T) {
			dir, db, def := reactionDB(t)
			other := contract.Agent{ID: "aaa", Name: "Startup probe", Role: "Second list entry", Model: evalModel}
			if err := db.Register(t.Context(), []contract.Agent{other}); err != nil {
				t.Fatal(err)
			}
			pairs, err := device.Open(t.Context(), dir, "127.0.0.1")
			if err != nil {
				t.Fatal(err)
			}
			defer pairs.Close()
			token, err := pairs.IssueAppToken(t.Context(), "Packaged app probe")
			if err != nil {
				t.Fatal(err)
			}
			tokenFile := filepath.Join(dir, "app-token")
			if err := os.WriteFile(tokenFile, []byte(token), 0600); err != nil {
				t.Fatal(err)
			}
			const provider = "http://127.0.0.1:1/v1"
			// Compare the same Go-initialized profile, as in a server upgrade.
			api, err := server.New(t.Context(), db, server.Config{
				DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def, {Agent: other}},
				Factory: newOctetFactory(dir, provider, evalModel), Devices: device.New(pairs),
				Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
			})
			if err != nil {
				t.Fatal(err)
			}
			seedAppThreads(t, db)
			seedAppSidebar(t, db, other.ID)
			assertServerRead(t, filepath.Join(dir, "db"), agentID, 0)
			var base string
			var stop func()
			if i == 0 {
				server := httptest.NewServer(api.Handler())
				base, stop = server.URL, func() { server.CloseClientConnections(); api.Close(); server.Close() }
			} else {
				if err := errors.Join(api.Close(), pairs.Close(), db.Close()); err != nil {
					t.Fatal(err)
				}
				profile := []byte(`{"system_prompt":"","tools":[]}`)
				base, stop = startRustHTTP(t, binary, worker, dir, provider, profile, "--octet-http-auth")
			}
			defer stop()
			proxy, traffic := recordAppStartup(t, base)
			defer func() { proxy.CloseClientConnections(); proxy.Close() }()
			ctx, cancel := context.WithTimeout(t.Context(), 40*time.Second)
			defer cancel()
			cmd := exec.CommandContext(ctx, launcher, "--against", proxy.URL, tokenFile)
			cmd.Env = append(os.Environ(), "POLYMUX_E2E_PREBUILT=1", "POLYMUX_E2E_APP="+app)
			cmd.Stderr = os.Stderr
			cmd.Cancel = func() error { return cmd.Process.Signal(syscall.SIGTERM) }
			cmd.WaitDelay = 20 * time.Second
			output, err := cmd.StdoutPipe()
			if err != nil {
				t.Fatal(err)
			}
			if err := cmd.Start(); err != nil {
				t.Fatal(err)
			}
			exited := make(chan error, 1)
			client := make(chan string, 1)
			var instance string
			go func() {
				lines := bufio.NewScanner(output)
				for lines.Scan() {
					line := lines.Text()
					fmt.Fprintln(os.Stdout, line)
					if data, ok := strings.CutPrefix(line, "  data:   "); ok {
						instance = filepath.Dir(data)
						client <- filepath.Join(instance, "client")
					}
				}
				exited <- cmd.Wait()
				close(exited)
			}()
			defer func() {
				cancel()
				if err := <-exited; err != nil && !errors.Is(err, context.Canceled) {
					t.Errorf("packaged app launcher cleanup: %v", err)
				}
				if instance != "" {
					if _, err := os.Stat(instance); !errors.Is(err, os.ErrNotExist) {
						t.Errorf("disposable app instance was not removed: %s (%v)", instance, err)
					}
				}
			}()
			var agents, threads, sidebar, replay, read *appRequest
			for agents == nil || threads == nil || sidebar == nil || replay == nil || read == nil {
				select {
				case row := <-traffic:
					switch row.path {
					case "/agents":
						if agents == nil {
							agents = &row
						}
					case "/threads":
						if threads == nil {
							threads = &row
						}
					case "/sidebar":
						sidebar = &row
					case replayPath:
						if row.after == "0" {
							replay = &row
						}
					case readPath:
						if row.readSeq == 1 {
							read = &row
						}
					}
				case err := <-exited:
					t.Fatalf("packaged app launcher stopped before startup traffic: %v", err)
				case <-ctx.Done():
					t.Fatalf("packaged app did not request startup routes: agents=%v threads=%v sidebar=%v replay=%v read=%v", agents != nil, threads != nil, sidebar != nil, replay != nil, read != nil)
				}
			}
			t.Logf("packaged app startup: GET /agents %d, GET /threads %d, GET /sidebar %d", agents.status, threads.status, sidebar.status)
			var got []contract.Agent
			err = json.Unmarshal(agents.body, &got)
			if agents.status != http.StatusOK || err != nil || len(got) != 2 || got[0].ID != agentID || got[1].ID != other.ID {
				t.Fatalf("packaged app received incompatible GET /agents: %d, %s (%v)", agents.status, agents.body, err)
			}
			var wire any
			if err := json.Unmarshal(agents.body, &wire); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				referenceAgents = wire
			} else if !reflect.DeepEqual(referenceAgents, wire) {
				t.Fatalf("the packaged app received different agent records:\nGo   %v\nRust %v", referenceAgents, wire)
			}
			var chats []contract.Thread
			err = json.Unmarshal(threads.body, &chats)
			if threads.status != http.StatusOK || err != nil || len(chats) != 4 ||
				chats[0].ID != agentID || chats[0].UnreadCount != 1 || chats[0].LastMessage == nil ||
				chats[1].ID != other.ID || chats[1].Runs == nil ||
				chats[2].ID != "invalid-date" || chats[3].ID != "pinned-old" {
				t.Fatalf("packaged app received incompatible GET /threads: %d, %s (%v)", threads.status, threads.body, err)
			}
			if err := json.Unmarshal(threads.body, &wire); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				referenceThreads = wire
			} else if !reflect.DeepEqual(referenceThreads, wire) {
				t.Fatalf("the packaged app received different thread records:\nGo   %v\nRust %v", referenceThreads, wire)
			}
			var layout contract.SidebarSnapshot
			err = json.Unmarshal(sidebar.body, &layout)
			if sidebar.status != http.StatusOK || sidebar.cacheControl != "no-store" || err != nil ||
				layout.Cursor != 42 || len(layout.Sections) != 2 || len(layout.Placements) != 2 ||
				layout.Sections[0].ID != "probe-section" || layout.Sections[0].ChatCount != 1 ||
				layout.Sections[1].ChatCount != 4 || layout.Placements[0].ThreadID != other.ID ||
				layout.Placements[0].SectionID == nil || *layout.Placements[0].SectionID != "probe-section" ||
				layout.Placements[1].ThreadID != agentID {
				t.Fatalf("packaged app received incompatible GET /sidebar: %d, %q, %s (%v)", sidebar.status, sidebar.cacheControl, sidebar.body, err)
			}
			if err := json.Unmarshal(sidebar.body, &wire); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				referenceSidebar = wire
			} else if !reflect.DeepEqual(referenceSidebar, wire) {
				t.Fatalf("the packaged app received different sidebar snapshots:\nGo   %v\nRust %v", referenceSidebar, wire)
			}
			var events []contract.Event
			err = json.Unmarshal(replay.body, &events)
			if replay.status != http.StatusOK || err != nil || len(events) != 1 ||
				events[0].Type != contract.EventTypeMessageDone || events[0].Message == nil ||
				events[0].Message.ID != "saved-reply" || events[0].Seq != 1 {
				t.Fatalf("packaged app received incompatible chat replay: %d, %s (%v)", replay.status, replay.body, err)
			}
			if err := json.Unmarshal(replay.body, &wire); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				referenceReplay = wire
			} else if !reflect.DeepEqual(referenceReplay, wire) {
				t.Fatalf("the packaged app received different chat replay:\nGo   %v\nRust %v", referenceReplay, wire)
			}
			var ack contract.Thread
			err = json.Unmarshal(read.body, &ack)
			if read.status != http.StatusOK || err != nil || ack.ID != agentID || ack.LastReadSeq != 1 ||
				ack.LastSeq != 1 || ack.UnreadCount != 0 || ack.LastMessage != nil {
				t.Fatalf("packaged app received incompatible read acknowledgement: %d, %s (%v)", read.status, read.body, err)
			}
			if err := json.Unmarshal(read.body, &wire); err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				referenceRead = wire
			} else if !reflect.DeepEqual(referenceRead, wire) {
				t.Fatalf("the packaged app received different read acknowledgements:\nGo   %v\nRust %v", referenceRead, wire)
			}
			assertServerRead(t, filepath.Join(dir, "db"), agentID, 1)
			t.Log("packaged app acknowledged chat cursor 1")
			select {
			case dir := <-client:
				assertAppCache(t, ctx, dir, chats, layout)
			case <-ctx.Done():
				t.Fatal("launcher did not report the disposable cache directory")
			}
			checkReadRequests(t, base, token, filepath.Join(dir, "db"))
		}) {
			return
		}
	}
}

func checkReadRequests(t *testing.T, base, token, db string) {
	t.Helper()
	client := &http.Client{Timeout: 3 * time.Second}
	const hidden = "hidden-old"
	for _, row := range []struct {
		thread, request, code, message string
		status                         int
		read                           int64
	}{
		{hidden, `{"seq":-1}`, "cursor", "Invalid read cursor.", 400, 0},
		{hidden, `{"seq":1.0}`, "invalid_request", "Invalid JSON request.", 400, 0},
		{hidden, `{"seq":9223372036854775808}`, "invalid_request", "Invalid JSON request.", 400, 0},
		{hidden, `{"seq":4,"extra":1}`, "invalid_request", "Invalid JSON request.", 400, 0},
		{hidden, `{"seq":4} {}`, "invalid_request", "Expected one JSON object.", 400, 0},
		{hidden, `{"seq":4}` + strings.Repeat(" ", 1<<20), "invalid_request", "Expected one JSON object.", 400, 0},
		{hidden, strings.Repeat(" ", 1<<20) + `{"seq":4}`, "invalid_request", "Invalid JSON request.", 400, 0},
		{"missing", `!`, "not_found", "Conversation not found.", 404, 0},
		{hidden, `null`, "", "", 200, 0},
		{hidden, `{"SEQ":-0,"ſEQ":3,"seq":null}`, "", "", 200, 3},
		{hidden, `{"seq":9223372036854775807}`, "", "", 200, 5},
		{hidden, `{"seq":1}`, "", "", 200, 5},
		{hidden, `{"seq":5}`, "", "", 200, 5},
	} {
		req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, base+"/threads/"+row.thread+"/read", strings.NewReader(row.request))
		if err != nil {
			t.Fatal(err)
		}
		req.Header.Set("Authorization", "Bearer "+token)
		req.Header.Set("X-Polymux-Client", "polymux-kit")
		resp, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
		_ = resp.Body.Close()
		if err != nil || resp.StatusCode != row.status {
			t.Fatalf("read %.80q returned HTTP %d %s (%v), want %d", row.request, resp.StatusCode, body, err, row.status)
		}
		if row.code != "" {
			var got contract.Error
			if err := json.Unmarshal(body, &got); err != nil || got.Code != row.code || got.Message != row.message {
				t.Fatalf("read %.80q error response: %s (%v)", row.request, body, err)
			}
		} else {
			var got contract.Thread
			if err := json.Unmarshal(body, &got); err != nil || got.ID != hidden || got.LastReadSeq != row.read ||
				got.LastSeq != 5 || got.Task == nil || got.Task.Status != "done" || got.Runs == nil {
				t.Fatalf("read %.80q thread response: %s (%v)", row.request, body, err)
			}
		}
		assertServerRead(t, db, hidden, row.read)
	}
}

func assertServerRead(t *testing.T, file, thread string, want int64) {
	t.Helper()
	db, err := sql.Open("sqlite3", (&url.URL{Scheme: "file", Path: file, RawQuery: "mode=ro"}).String())
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	var read int64
	if err := db.QueryRowContext(t.Context(), `SELECT last_read_seq FROM threads WHERE id=?`, thread).Scan(&read); err != nil || read != want {
		t.Fatalf("server thread %q read cursor = %d, want %d (%v)", thread, read, want, err)
	}
}

func assertAppCache(t *testing.T, parent context.Context, dir string, want []contract.Thread, sidebar contract.SidebarSnapshot) {
	t.Helper()
	files, err := filepath.Glob(filepath.Join(dir, "server-*", "cache.sqlite"))
	if err != nil || len(files) != 1 {
		t.Fatalf("expected one packaged-app cache in %s: %v (%v)", dir, files, err)
	}
	cache, err := sql.Open("sqlite3", (&url.URL{Scheme: "file", Path: files[0], RawQuery: "mode=ro"}).String())
	if err != nil {
		t.Fatal(err)
	}
	defer cache.Close()
	ctx, cancel := context.WithTimeout(parent, 6*time.Second)
	defer cancel()
	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()
	var data []byte
	var got []contract.Thread
	var layout contract.SidebarSnapshot
	var cursor int64
	var message contract.Message
	for {
		err := cache.QueryRowContext(ctx, `SELECT json FROM metadata WHERE key='threads'`).Scan(&data)
		if err == nil && json.Unmarshal(data, &got) == nil && len(got) == len(want) {
			err = cache.QueryRowContext(ctx, `SELECT json FROM metadata WHERE key='sidebar'`).Scan(&data)
			if err == nil && json.Unmarshal(data, &layout) == nil && reflect.DeepEqual(sidebar, layout) {
				err = cache.QueryRowContext(ctx, `SELECT m.json,c.seq FROM messages m JOIN cursors c USING(thread_id) WHERE m.id='saved-reply'`).Scan(&data, &cursor)
				if err == nil && json.Unmarshal(data, &message) == nil && cursor == 1 && reflect.DeepEqual(want[0].LastMessage, &message) {
					break
				}
			}
		}
		select {
		case <-ticker.C:
		case <-ctx.Done():
			t.Fatalf("packaged app didn't persist matching startup data: %s (%v)", data, err)
		}
	}
	for i, thread := range got {
		if thread.ID != want[i].ID || thread.LastSeq != want[i].LastSeq ||
			(i != 0 && thread.UnreadCount != want[i].UnreadCount) {
			t.Fatalf("packaged app persisted incompatible thread at index %d: %+v", i, thread)
		}
	}
	t.Logf("packaged app cached %d chats, sidebar cursor %d and replayed message %q at chat cursor %d", len(got), layout.Cursor, message.ID, cursor)
}

func seedAppSidebar(t *testing.T, db *store.Store, chat string) {
	t.Helper()
	ctx := t.Context()
	const stamp = "2020-01-01T00:00:00Z"
	if _, err := db.DB.ExecContext(ctx, `UPDATE sections SET created_at=?,updated_at=?`, stamp, stamp); err != nil {
		t.Fatal(err)
	}
	if _, err := db.DB.ExecContext(ctx, `INSERT INTO sections(id,name,position,created_at,updated_at) VALUES('probe-section','Startup section',-100,?,?)`, stamp, stamp); err != nil {
		t.Fatal(err)
	}
	if _, err := db.DB.ExecContext(ctx, `UPDATE threads SET section_id='probe-section',section_order=1.5 WHERE id=?`, chat); err != nil {
		t.Fatal(err)
	}
	if _, err := db.DB.ExecContext(ctx, `INSERT INTO sidebar_events(seq,actor_id,at,data) VALUES(42,'',0,'{}')`); err != nil {
		t.Fatal(err)
	}
}

func seedAppThreads(t *testing.T, db *store.Store) {
	t.Helper()
	ctx := t.Context()
	old := "2020-01-01T00:00:00Z"
	for _, row := range []struct {
		id, updated string
		pinned      *string
	}{{"hidden-old", old, nil}, {"invalid-date", "invalid", nil}, {"pinned-old", old, &old}} {
		if _, err := db.DB.ExecContext(ctx, `INSERT INTO threads(id,agent_id,title) VALUES(?,?,?)`, row.id, agentID, row.id); err != nil {
			t.Fatal(err)
		}
		if _, err := db.DB.ExecContext(ctx, `INSERT INTO thread_members(thread_id,agent_id,position) VALUES(?,?,0)`, row.id, agentID); err != nil {
			t.Fatal(err)
		}
		if _, err := db.DB.ExecContext(ctx, `INSERT INTO task_threads(thread_id,description,status,pinned_at,updated_at) VALUES(?,?,'done',?,?)`, row.id, "Probe task", row.pinned, row.updated); err != nil {
			t.Fatal(err)
		}
	}
	text := "Saved reply"
	message := contract.Message{ID: "saved-reply", ThreadID: agentID, Role: "assistant", Status: "done",
		CreatedAt: old, Parts: []contract.Part{{Kind: "text", Text: &text}}}
	if _, err := db.Append(ctx, contract.Event{ConversationID: agentID, Type: "message.done", CreatedAt: old}, &message); err != nil {
		t.Fatal(err)
	}
	for range 5 {
		if _, err := db.Append(ctx, contract.Event{ConversationID: "hidden-old", Type: contract.EventTypeMessageRead, CreatedAt: old}, nil); err != nil {
			t.Fatal(err)
		}
	}
}

type appRequest struct {
	path         string
	status       int
	cacheControl string
	after        string
	readSeq      int64
	body         []byte
}

type appReadKey struct{}

func recordAppStartup(t *testing.T, target string) (*httptest.Server, <-chan appRequest) {
	t.Helper()
	upstream, err := url.Parse(target)
	if err != nil {
		t.Fatal(err)
	}
	proxy := httputil.NewSingleHostReverseProxy(upstream)
	proxy.FlushInterval = -1
	traffic := make(chan appRequest, 16)
	proxy.ModifyResponse = func(resp *http.Response) error {
		req := resp.Request
		if req.Header.Get("X-Polymux-Client") != "polymux-kit" {
			return nil
		}
		path := req.URL.Path
		switch {
		case req.Method == http.MethodPost && path == "/threads/"+agentID+"/read":
		case req.Method == http.MethodGet && (path == "/agents" || path == "/threads" || path == "/sidebar" || path == "/threads/"+agentID+"/events"):
		default:
			return nil
		}
		const limit = 1 << 20
		body, err := io.ReadAll(io.LimitReader(resp.Body, limit+1))
		_ = resp.Body.Close()
		if err != nil {
			return err
		}
		if len(body) > limit {
			return errors.New("startup fixture received an oversized response")
		}
		resp.Body = io.NopCloser(bytes.NewReader(body))
		readSeq, _ := req.Context().Value(appReadKey{}).(int64)
		row := appRequest{path: path, status: resp.StatusCode, cacheControl: resp.Header.Get("Cache-Control"), after: req.URL.Query().Get("after"), readSeq: readSeq, body: body}
		select {
		case traffic <- row:
		default:
		}
		return nil
	}
	return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPost && r.URL.Path == "/threads/"+agentID+"/read" {
			body, err := io.ReadAll(http.MaxBytesReader(w, r.Body, 1<<20))
			_ = r.Body.Close()
			if err != nil {
				http.Error(w, "could not record read request", http.StatusBadRequest)
				return
			}
			var read contract.ReadRequest
			_ = json.Unmarshal(body, &read)
			r = r.WithContext(context.WithValue(r.Context(), appReadKey{}, read.Seq))
			r.Body = io.NopCloser(bytes.NewReader(body))
		}
		proxy.ServeHTTP(w, r)
	})), traffic
}
