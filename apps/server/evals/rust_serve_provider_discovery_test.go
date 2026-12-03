//go:build linux

package evals

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustServeProviderDiscovery(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	goServe := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	rustServe := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-first-bot"}}
	client := &http.Client{Timeout: 14 * time.Second}
	defer client.CloseIdleConnections()

	const credential = "discovery-disposable-key"
	const id = "discovery-fixture"
	const route = "/providers/" + id + "/test"
	const keyRoute = "/providers/" + id + "/connections/" + id + "/key"
	const greeting = "Hello from the discovered model."
	chat := &Emulator{model: "second", key: "rotated-discovery-key", steps: []Step{Fixed(nil, TextReply(greeting))}}
	var calls, redirected atomic.Int32
	redirect := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		redirected.Add(1)
		http.Error(w, "must not follow", 500)
	}))
	defer redirect.Close()
	type modelReply struct {
		body, auth string
		status     int
		stall      bool
		start      chan<- struct{}
		resume     <-chan struct{}
		closed     chan<- struct{}
	}
	reply := atomic.Pointer[modelReply]{}
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == "POST" && r.URL.RequestURI() == "/v1/chat/completions" {
			chat.serve(w, r)
			return
		}
		calls.Add(1)
		current := reply.Load()
		if current == nil || r.Method != "GET" || r.URL.RequestURI() != "/v1/models" ||
			r.Header.Get("Authorization") != current.auth || r.Header.Get("X-Discovery-Tag") != "registry" {
			t.Error("unexpected model list request or credentials")
			http.Error(w, "unexpected request", 500)
			return
		}
		if current.status == http.StatusTemporaryRedirect {
			http.Redirect(w, r, redirect.URL, current.status)
			return
		}
		if current.start != nil {
			close(current.start)
			if current.closed != nil {
				defer close(current.closed)
			}
			select {
			case <-current.resume:
			case <-r.Context().Done():
				return
			}
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(current.status)
		if current.stall {
			w.(http.Flusher).Flush()
			<-r.Context().Done()
			return
		}
		_, _ = io.WriteString(w, current.body)
	}))
	defer provider.Close()
	rustServe.env = []string{"POLYMUX_FIXTURE_DISCOVERY_BASE=" + provider.URL + "/v1"}

	type observed struct {
		reply, list providerReadReply
		disk        []byte
	}
	var want []observed
	for _, bin := range []serveBinary{goServe, rustServe} {
		t.Run(bin.runtime, func(t *testing.T) {
			home := t.TempDir()
			data := filepath.Join(home, "data")
			file := filepath.Join(data, "settings.json")
			app, peer := providerReaders(t, data)
			process := startServe(t, bin, home, data)
			owner := serveOwner(t, data)
			create := fmt.Sprintf(`{"id":%q,"type":"custom","name":"Discovery probe","baseURL":%q,"enabled":true,"headers":{"X-Discovery-Tag":"registry"}}`, id, provider.URL+"/v1/")
			serveRequest(t, client, "POST", process.url+"/providers", owner, create, 200).Body.Close()
			read := func() providerReadReply {
				return probeProviderRead(t, client, process.url, providerReadProbe{method: "GET", path: "/providers", token: owner, status: 200})
			}
			probe := func(path, token, header string, status int) providerReadReply {
				return postProvider(t, client, process.url, providerReadProbe{method: "POST", path: path, token: token, header: header, status: status}, "")
			}
			if bin.runtime == "Octet" {
				before := calls.Load()
				probe(route, app, "", 403)
				if calls.Load() != before {
					t.Fatal("a non-owner request reached the provider")
				}
			}
			for _, denied := range []struct {
				path, token, header string
				status              int
			}{
				{route, "", "", 401},
				{route, peer, "", 403},
				{route, owner, "Origin", 403},
				{"/providers/missing/test", owner, "", 404},
				{route + "?connection=missing", owner, "", 404},
			} {
				before := calls.Load()
				probe(denied.path, denied.token, denied.header, denied.status)
				if calls.Load() != before {
					t.Fatal("a refused request reached the provider")
				}
			}
			for i, step := range []struct {
				name, body string
				status     int
				want       int
			}{
				{"unkeyed discovery", `{"data":[{"id":"plain","context_length":8192}]}`, 200, 200},
				{"malformed model", `{"data":[{"id":"good"},{"context_length":1}]}`, 200, 502},
				{"malformed response", `{"data":[`, 200, 502},
				{"redirect", "", 307, 502},
				{"oversized response", `{"data":[{"id":"` + strings.Repeat("m", 1<<20) + `"}]}`, 200, 502},
				{"stalled body", "", 200, 502},
				{"keyed discovery", `{"data":[{"id":"second","tags":["text"],"context_length":32768},{"id":"tagless"}]}`, 200, 200},
			} {
				t.Run(step.name, func(t *testing.T) {
					auth := ""
					if step.name == "keyed discovery" {
						serveRequest(t, client, "PUT", process.url+keyRoute, owner, `{"key":"`+credential+`"}`, 200).Body.Close()
						auth = "Bearer " + credential
					}
					reply.Store(&modelReply{body: step.body, auth: auth, status: step.status, stall: step.name == "stalled body"})
					prior := providerFile(t, file)
					before := calls.Load()
					got := observed{probe(route, owner, "", step.want), read(), providerFile(t, file)}
					if calls.Load() != before+1 || redirected.Load() != 0 {
						t.Fatal("discovery did not contact exactly the configured provider")
					}
					if strings.Contains(got.reply.body, credential) || strings.Contains(got.list.body, credential) ||
						bytes.Contains(got.disk, []byte(credential)) {
						t.Fatal("discovery exposed a provider credential")
					}
					if step.want != 200 && !bytes.Equal(prior, got.disk) {
						t.Fatal("failed discovery wrote settings")
					}
					if step.name == "keyed discovery" {
						var p contract.Provider
						if err := json.Unmarshal([]byte(got.reply.body), &p); err != nil || len(p.Models) != 2 ||
							p.Models[0].ID != "second" || p.Models[0].ContextWindow != 32768 || !p.Models[0].Enabled ||
							p.Models[1].ID != "tagless" {
							t.Fatalf("model list did not replace the previous models: %s (%v)", got.reply.body, err)
						}
					}
					if bin.runtime == "PiG" {
						want = append(want, got)
					} else if len(want) <= i || got.reply != want[i].reply || got.list != want[i].list || !bytes.Equal(got.disk, want[i].disk) {
						t.Fatal("Go and Rust discovery responses or saved settings differ")
					}
				})
			}
			saved := read()
			process.stop(t)
			process = startServe(t, bin, home, data)
			if got := read(); got != saved {
				t.Fatal("discovered models changed after restart")
			}
			if bin.runtime == "Octet" {
				type result struct {
					status int
					err    error
				}
				begin := func() <-chan result {
					t.Helper()
					req, err := http.NewRequestWithContext(t.Context(), "POST", process.url+route, nil)
					if err != nil {
						t.Fatal(err)
					}
					req.Header.Set("Authorization", "Bearer "+owner)
					done := make(chan result, 1)
					go func() {
						res, err := client.Do(req)
						if err != nil {
							done <- result{err: err}
							return
						}
						res.Body.Close()
						done <- result{status: res.StatusCode}
					}()
					return done
				}
				started, resume := make(chan struct{}), make(chan struct{})
				reply.Store(&modelReply{body: `{"data":[{"id":"raced"}]}`, auth: "Bearer " + credential, status: 200, start: started, resume: resume})
				done := begin()
				waitServeSignal(t, started, "discovery did not contact the fixture")
				prior := providerFile(t, file)
				serveRequest(t, client, "PUT", process.url+keyRoute, owner, `{"key":"rotated-discovery-key"}`, 200).Body.Close()
				close(resume)
				if got := <-done; got.err != nil || got.status != 409 || !bytes.Equal(prior, providerFile(t, file)) {
					t.Fatalf("discovery did not reject a rotated key snapshot: %+v", got)
				}
				reply.Store(&modelReply{body: `{"data":[{"id":"rotated-discovery-key"}]}`, auth: "Bearer rotated-discovery-key", status: 200})
				probe(route, owner, "", 502)
				if !bytes.Equal(prior, providerFile(t, file)) {
					t.Fatal("discovery persisted a model that echoed the credential")
				}
				stalled, closed := make(chan struct{}), make(chan struct{})
				reply.Store(&modelReply{auth: "Bearer rotated-discovery-key", status: 200, start: stalled, closed: closed})
				done = begin()
				waitServeSignal(t, stalled, "discovery did not reach the shutdown fixture")
				process.stop(t)
				waitServeSignal(t, closed, "discovery provider connection did not close at shutdown")
				if got := <-done; got.err == nil && got.status != 503 {
					t.Fatalf("shutdown did not abort discovery: %+v", got)
				}
				if !bytes.Equal(prior, providerFile(t, file)) {
					t.Fatal("shutdown published a pending discovery")
				}
				process = startServe(t, bin, home, data)
				unpinned := fmt.Sprintf(`{"id":"unpinned","type":"custom","name":"Unpinned","baseURL":%q}`, redirect.URL)
				serveRequest(t, client, "POST", process.url+"/providers", owner, unpinned, 200).Body.Close()
				probe("/providers/unpinned/test", owner, "", 400)
				if redirected.Load() != 0 {
					t.Fatal("discovery contacted the unpinned provider")
				}
				defaults := fmt.Sprintf(`{"defaultProvider":%q,"defaultModel":"second","defaultReasoning":"off"}`, id)
				serveRequest(t, client, "PATCH", process.url+"/settings", owner, defaults, 200).Body.Close()
				created := firstBotCreate(t.Context(), client, process.url, owner)
				var agent contract.Agent
				if err := json.Unmarshal(created.body, &agent); created.err != nil || created.status != 201 || err != nil || agent.ID == "" {
					t.Fatalf("create first bot with discovered model: status=%d (%v, %v)", created.status, created.err, err)
				}
				before := calls.Load()
				probe(route, owner, "", 503)
				if calls.Load() != before {
					t.Fatal("active runtime contacted the discovery endpoint")
				}
				turn := awaitServeTurn(t, firstBotDB(t, data), "created:"+agent.ID, "completed", "done")
				if err := chat.Done(); err != nil || turn.text != greeting {
					t.Fatalf("discovered model did not finish the greeting: %+v (%v)", turn, err)
				}
			}
			process.stop(t)
		})
	}
}
