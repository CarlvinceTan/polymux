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
	var referenceAgents, referenceThreads any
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
			cmd.WaitDelay = 10 * time.Second
			output, err := cmd.StdoutPipe()
			if err != nil {
				t.Fatal(err)
			}
			if err := cmd.Start(); err != nil {
				t.Fatal(err)
			}
			exited := make(chan error, 1)
			client := make(chan string, 1)
			go func() {
				lines := bufio.NewScanner(output)
				for lines.Scan() {
					line := lines.Text()
					fmt.Fprintln(os.Stdout, line)
					if data, ok := strings.CutPrefix(line, "  data:   "); ok {
						client <- filepath.Join(filepath.Dir(data), "client")
					}
				}
				exited <- cmd.Wait()
				close(exited)
			}()
			defer func() {
				cancel()
				<-exited
			}()
			var agents, threads, sidebar *appRequest
			for agents == nil || threads == nil || sidebar == nil {
				select {
				case row := <-traffic:
					switch row.path {
					case "/agents":
						agents = &row
					case "/threads":
						threads = &row
					case "/sidebar":
						sidebar = &row
					}
				case err := <-exited:
					t.Fatalf("packaged app launcher stopped before startup traffic: %v", err)
				case <-ctx.Done():
					t.Fatalf("packaged app did not request startup routes: agents=%v threads=%v sidebar=%v", agents != nil, threads != nil, sidebar != nil)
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
			select {
			case dir := <-client:
				assertCachedThreads(t, ctx, dir, chats)
			case <-ctx.Done():
				t.Fatal("launcher did not report the disposable cache directory")
			}
		}) {
			return
		}
	}
}

func assertCachedThreads(t *testing.T, parent context.Context, dir string, want []contract.Thread) {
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
	for {
		err := cache.QueryRowContext(ctx, `SELECT json FROM metadata WHERE key='threads'`).Scan(&data)
		if err == nil {
			err = json.Unmarshal(data, &got)
			if err == nil && len(got) == len(want) {
				break
			}
		}
		select {
		case <-ticker.C:
		case <-ctx.Done():
			t.Fatalf("packaged app didn't persist the startup threads: %s (%v)", data, err)
		}
	}
	for i, thread := range got {
		if thread.ID != want[i].ID || thread.LastSeq != want[i].LastSeq || thread.UnreadCount != want[i].UnreadCount {
			t.Fatalf("packaged app persisted incompatible thread at index %d: %+v", i, thread)
		}
	}
	t.Logf("packaged app cached %d chats", len(got))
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
	if _, err := db.Append(ctx, contract.Event{ConversationID: agentID, Type: "message.done"}, &message); err != nil {
		t.Fatal(err)
	}
}

type appRequest struct {
	path   string
	status int
	body   []byte
}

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
		if req.Method != http.MethodGet || req.Header.Get("X-Polymux-Client") != "polymux-kit" {
			return nil
		}
		path := req.URL.Path
		if path != "/agents" && path != "/threads" && path != "/sidebar" {
			return nil
		}
		row := appRequest{path: path, status: resp.StatusCode}
		if path != "/sidebar" {
			const limit = 1 << 20
			body, err := io.ReadAll(io.LimitReader(resp.Body, limit+1))
			_ = resp.Body.Close()
			if err != nil {
				return err
			}
			if len(body) > limit {
				return errors.New("startup fixture received an oversized list")
			}
			resp.Body = io.NopCloser(bytes.NewReader(body))
			row.body = body
		}
		select {
		case traffic <- row:
		default:
		}
		return nil
	}
	return httptest.NewServer(proxy), traffic
}
