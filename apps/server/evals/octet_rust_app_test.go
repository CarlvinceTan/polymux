//go:build darwin

package evals

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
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
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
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
	var reference any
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
			var base string
			var stop func()
			if i == 0 {
				server := httptest.NewServer(api.Handler())
				base, stop = server.URL, func() { server.CloseClientConnections(); api.Close(); server.Close() }
			} else {
				api.Close()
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
			cmd.Stdout, cmd.Stderr = os.Stdout, os.Stderr
			cmd.Cancel = func() error { return cmd.Process.Signal(syscall.SIGTERM) }
			cmd.WaitDelay = 10 * time.Second
			if err := cmd.Start(); err != nil {
				t.Fatal(err)
			}
			exited := make(chan error, 1)
			go func() { exited <- cmd.Wait(); close(exited) }()
			defer func() {
				cancel()
				<-exited
			}()
			var agents, threads *appRequest
			for agents == nil || threads == nil {
				select {
				case row := <-traffic:
					switch row.path {
					case "/agents":
						agents = &row
					case "/threads":
						threads = &row
					}
				case err := <-exited:
					t.Fatalf("packaged app launcher stopped before startup traffic: %v", err)
				case <-ctx.Done():
					t.Fatalf("packaged app did not request both startup lists: agents=%v threads=%v", agents != nil, threads != nil)
				}
			}
			t.Logf("packaged app startup: GET /agents %d, GET /threads %d", agents.status, threads.status)
			if i == 0 && threads.status != http.StatusOK {
				t.Fatalf("Go did not establish the startup baseline: threads HTTP %d", threads.status)
			}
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
				reference = wire
			} else if !reflect.DeepEqual(reference, wire) {
				t.Fatalf("the packaged app received different agent records:\nGo   %v\nRust %v", reference, wire)
			}
		}) {
			return
		}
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
		if path != "/agents" && path != "/threads" {
			return nil
		}
		row := appRequest{path: path, status: resp.StatusCode}
		if path == "/agents" {
			const limit = 1 << 20
			body, err := io.ReadAll(io.LimitReader(resp.Body, limit+1))
			_ = resp.Body.Close()
			if err != nil {
				return err
			}
			if len(body) > limit {
				return errors.New("startup fixture received an oversized agent list")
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
