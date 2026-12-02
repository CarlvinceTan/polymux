//go:build darwin

package evals

import (
	"bufio"
	"context"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/server"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServerOctetAuth(t *testing.T) {
	binary, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if binary == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST to the experimental binaries")
	}
	seed := makeAuthSeed(t)
	missing := t.TempDir()
	db, err := store.Open(t.Context(), filepath.Join(missing, "db"))
	if err != nil {
		t.Fatal(err)
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	cmd := exec.CommandContext(ctx, binary, "--fixture", filepath.Join(missing, "db"), agentID, "--octet-http-auth", worker, "http://127.0.0.1:1/v1", evalModel)
	out, startErr := cmd.Output()
	if startErr == nil || ctx.Err() != nil || len(out) != 0 {
		cancel()
		t.Fatalf("auth fixture did not fail closed with missing pairing DB: %v", startErr)
	}
	cancel()

	var profile []byte
	type evidence struct {
		accepted string
		trace    []string
		provider string
	}
	var results [2]evidence
	for n, name := range []string{"go", "rust"} {
		if !t.Run(name, func(t *testing.T) {
			dir := absoluteOctetPath(t, t.TempDir())
			path := filepath.Join(dir, "devices")
			if err := os.Mkdir(path, 0700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(path, "pairing.db"), seed.db, 0600); err != nil {
				t.Fatal(err)
			}
			pairs, err := device.Open(t.Context(), dir, "localhost")
			if err != nil {
				t.Fatal(err)
			}
			defer pairs.Close()
			db, err := store.Open(t.Context(), filepath.Join(dir, "db"))
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			def := agentruntime.Definition{Agent: contract.Agent{ID: agentID, Name: "Polly", Model: evalModel}, Tools: []string{}}
			if err := db.Register(t.Context(), []contract.Agent{def.Agent}); err != nil {
				t.Fatal(err)
			}
			opened, release := make(chan struct{}), make(chan struct{})
			provider := StartEmulator([]Step{{Response: func(*ChatRequest) Response {
				close(opened)
				<-release
				return TextReply(firstReply)
			}}})
			defer provider.Close()
			allow := sync.OnceFunc(func() { close(release) })
			var base string
			var stop func()
			defer func() {
				allow()
				if stop != nil {
					stop()
				}
			}()
			if n == 0 {
				api, err := server.New(t.Context(), db, server.Config{
					DataDir: dir, Model: evalModel, Definitions: []agentruntime.Definition{def},
					Factory: newOctetFactory(dir, provider.URL, evalModel), Devices: device.New(pairs),
					Log: slog.New(slog.NewTextHandler(io.Discard, nil)),
				})
				if err != nil {
					t.Fatal(err)
				}
				web := httptest.NewServer(api.Handler())
				base, stop = web.URL, func() { web.Close(); api.Close() }
			} else {
				base, stop = startRustHTTP(t, binary, worker, dir, provider.URL, profile, "--octet-http-auth")
			}
			cursor, start := octetCursor(t, db), time.Now()
			routes := []authProbe{
				{http.MethodPost, "/threads/" + agentID + "/messages", `{"id":"fresh-user","text":"Fresh user text"}`},
				{http.MethodGet, "/threads/" + agentID + "/stream", ""},
				{http.MethodGet, "/threads/" + agentID + "/events", ""},
			}
			for _, header := range []string{"", "Bearer " + seed.unknown, "Bearer " + seed.revoked, "bearer " + seed.valid} {
				for _, route := range routes {
					checkAuthDenial(t, base, route, header, http.StatusUnauthorized, "device unauthorized\n")
				}
			}
			checkAuthDenial(t, base, authProbe{http.MethodPost, routes[0].path, "{"}, "", http.StatusUnauthorized, "device unauthorized\n")
			checkAuthDenial(t, base, authProbe{http.MethodGet, "/threads/absent/stream?after=invalid", ""}, "", http.StatusUnauthorized, "device unauthorized\n")
			for _, route := range routes {
				checkAuthDenial(t, base, route, "Bearer "+seed.peer, http.StatusForbidden, "route unavailable to this device\n")
			}
			checkPaired(t, pairs, seed.validID, false)
			checkPaired(t, pairs, seed.revokedID, false)
			checkPaired(t, pairs, seed.peerID, true)
			var rows int
			if err := db.DB.QueryRow(`SELECT (SELECT count(*) FROM jobs)+(SELECT count(*) FROM messages)+
				(SELECT count(*) FROM runs)+(SELECT count(*) FROM proactivity)`).Scan(&rows); err != nil ||
				rows != 0 || octetCursor(t, db) != cursor || provider.Count() != 0 {
				t.Fatalf("denied calls changed chat state: rows=%d (%v)", rows, err)
			}

			request := contract.SendRequest{ID: firstJob, Text: freshInput}
			accepted := postOctetText(t, base, request, http.StatusAccepted, seed.valid)
			select {
			case <-opened:
			case <-time.After(5 * time.Second):
				t.Fatalf("authorized job did not reach the provider: %v", provider.Failures())
			}
			if got := postOctetText(t, base, request, http.StatusOK, seed.valid); got != accepted {
				t.Fatal("authorized retry changed the admitted message")
			}
			trace := readOctetTurn(t, base, cursor, start, "completed", &turnTiming{}, allow, seed.valid)
			if replay := fetchOctetEvents(t, base, cursor, start, seed.valid); len(trace) != 11 || !slices.Equal(trace, replay) {
				t.Fatalf("authorized stream has %d events or differs from replay", len(trace))
			}
			checkHTTPJob(t, db, firstJob, freshInput, firstReply, 1, 1, true)
			checkPaired(t, pairs, seed.validID, true)
			work, err := db.Work(t.Context(), firstJob)
			if err != nil || work.DeviceID != seed.validID {
				t.Fatalf("work did not retain the authenticated device ID (%v)", err)
			}
			if err := provider.Done(); err != nil {
				t.Fatal(err)
			}
			req := provider.Requests()[0]
			if n == 0 {
				profile = requestProfile(t, req)
			}
			normalizeDirectRequest(t, req, start, "", freshInput)
			results[n] = evidence{normalizeOctetEvent(t, accepted, start), trace, string(req.raw)}
			revokeOpenSSE(t, base, dir, seed.validID, seed.valid, octetCursor(t, db))
			for _, route := range routes {
				checkAuthDenial(t, base, route, "Bearer "+seed.valid, http.StatusUnauthorized, "device unauthorized\n")
			}
			if octetCursor(t, db) != cursor+int64(len(trace)) {
				t.Fatal("revoked requests changed the journal")
			}
			t.Log("POST, SSE and replay: missing/invalid/revoked 401, peer 403; valid POST 202, retry 200 and 11 stream events; revoked idle SSE closed")
		}) {
			return
		}
	}
	if results[0].accepted != results[1].accepted || results[0].provider != results[1].provider ||
		!slices.Equal(results[0].trace, results[1].trace) {
		for i := range min(len(results[0].trace), len(results[1].trace)) {
			if results[0].trace[i] != results[1].trace[i] {
				t.Fatalf("auth SSE event %d differs:\nGo %s\nRust %s", i+1, results[0].trace[i], results[1].trace[i])
			}
		}
		t.Fatalf("auth differential mismatch: POST=%v provider=%v", results[0].accepted == results[1].accepted, results[0].provider == results[1].provider)
	}
}

type authSeed struct {
	db                            []byte
	valid, revoked, peer, unknown string
	validID, revokedID, peerID    string
}

func makeAuthSeed(t *testing.T) authSeed {
	t.Helper()
	dir, ctx := t.TempDir(), t.Context()
	pairs, err := device.Open(ctx, dir, "localhost")
	if err != nil {
		t.Fatal(err)
	}
	defer pairs.Close()
	var seed authSeed
	seed.valid, err = pairs.IssueAppToken(ctx, "Fixture app")
	if err != nil {
		t.Fatal(err)
	}
	seed.revoked, err = pairs.IssueAppToken(ctx, "Revoked app")
	if err != nil {
		t.Fatal(err)
	}
	invite, err := pairs.IssueGrant(ctx, device.Grant{Name: "Fixture peer", Role: device.RolePeer})
	if err != nil {
		t.Fatal(err)
	}
	seed.peer, seed.unknown = device.NewToken(), device.NewToken()
	if err := pairs.RedeemInvite(ctx, invite, seed.peer); err != nil {
		t.Fatal(err)
	}
	rows, err := pairs.List(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for _, row := range rows {
		switch row.Name {
		case "Fixture app":
			seed.validID = row.ID
		case "Revoked app":
			seed.revokedID = row.ID
		case "Fixture peer":
			seed.peerID = row.ID
		}
	}
	if seed.validID == "" || seed.revokedID == "" || seed.peerID == "" {
		t.Fatal("missing seeded device")
	}
	if err := pairs.Revoke(ctx, seed.revokedID); err != nil {
		t.Fatal(err)
	}
	if err := pairs.Close(); err != nil {
		t.Fatal(err)
	}
	seed.db, err = os.ReadFile(filepath.Join(dir, "devices", "pairing.db"))
	if err != nil {
		t.Fatal(err)
	}
	return seed
}

func checkPaired(t *testing.T, pairs *device.Store, id string, want bool) {
	t.Helper()
	pair, err := pairs.Device(t.Context(), id)
	if err != nil || pair.Paired != want {
		t.Fatalf("paired=%v, want %v (%v)", pair.Paired, want, err)
	}
}

type authProbe struct{ method, path, body string }

func checkAuthDenial(t *testing.T, base string, probe authProbe, header string, status int, body string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, probe.method, base+probe.path, strings.NewReader(probe.body))
	if err != nil {
		t.Fatal(err)
	}
	if header != "" {
		req.Header.Set("Authorization", header)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	raw, err := io.ReadAll(resp.Body)
	if err != nil || resp.StatusCode != status || string(raw) != body ||
		resp.Header.Get("Content-Type") != "text/plain; charset=utf-8" || resp.Header.Get("X-Content-Type-Options") != "nosniff" {
		t.Fatalf("%s %s denied: status %s, body %q, want %d and %q (%v)", probe.method, probe.path, resp.Status, raw, status, body, err)
	}
}

func revokeOpenSSE(t *testing.T, base, dir, id, token string, cursor int64) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, fmt.Sprintf("%s/threads/%s/stream?after=%d", base, agentID, cursor-1), nil)
	if err != nil {
		t.Fatal(err)
	}
	octetBearer(req, []string{token})
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK || resp.Header.Get("Content-Type") != "text/event-stream" {
		t.Fatalf("revocation probe could not open SSE: %s", resp.Status)
	}
	stream := bufio.NewReader(resp.Body)
	for {
		line, err := stream.ReadString('\n')
		if err != nil {
			t.Fatalf("no SSE event before revocation: %v", err)
		}
		if line == "\n" {
			break
		}
	}
	// A different store cannot notify Go's in-process guards and exercises the database watch.
	other, err := device.Open(ctx, dir, "localhost")
	if err != nil {
		t.Fatal(err)
	}
	defer other.Close()
	if err := other.Revoke(ctx, id); err != nil {
		t.Fatal(err)
	}
	if data, err := io.ReadAll(stream); err != nil || len(data) != 0 {
		t.Fatalf("revoked stream did not reach clean EOF: bytes=%d (%v)", len(data), err)
	}
}
