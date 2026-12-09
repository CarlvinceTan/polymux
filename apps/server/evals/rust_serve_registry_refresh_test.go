//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

// TestRustServeRegistryRefresh refreshes the ACP registry in the middle of a conversation. The delegate tool's text
// lists the coding agents installed on the machine, so a registry that starts to name one the machine has changes the
// tool's declaration: PiG's durable store plans that as a configuration change (the tool removed and declared again) and
// sends it, with every earlier change, on every later request. A local registry holds its answer until the test lets it
// go, so the refresh lands between two turns on both servers, and the request bodies are compared whole.
func TestRustServeRegistryRefresh(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_GATEWAY_SERVER"), os.Getenv("POLYMUX_RUST_DEBUG_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_GATEWAY_SERVER (built with -tags polymux_test_gateway), POLYMUX_RUST_DEBUG_SERVER and POLYMUX_OCTET_HOST")
	}
	// The agent the registry will list, found by its command on the servers' PATH.
	tools := t.TempDir()
	if err := os.WriteFile(filepath.Join(tools, "fakecoder"), []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	const registry = `{"agents":[{"id":"fakecoder-acp","name":"Fake Coder","version":"1.0.0","description":"A coding agent that exists for a test.","distribution":{"npx":{"package":"fakecoder-acp@1.0.0"}}}]}`
	keepInstructions = true
	t.Cleanup(func() { keepInstructions = false })
	var bodies [2][]string
	var ids [2]*regexp.Regexp
	for index, bin := range []struct{ name, file string }{{"PiG", goBin}, {"Octet", rustBin}} {
		gateway := &gatewayEmulator{}
		server := httptest.NewUnstartedServer(gateway)
		server.Config.SetKeepAlivesEnabled(false)
		server.Start()
		t.Cleanup(server.Close)
		var asked sync.WaitGroup
		release := make(chan struct{})
		asked.Add(1)
		var once sync.Once
		registryServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			once.Do(asked.Done)
			select {
			case <-release:
			case <-r.Context().Done():
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(registry))
		}))
		t.Cleanup(registryServer.Close)
		serve := serveBinary{file: absoluteOctetPath(t, bin.file), runtime: bin.name, env: []string{"POLYMUX_TEST_PROVIDER_URL=" + server.URL,
			"POLYMUX_TEST_REGISTRY_URL=" + registryServer.URL, "PATH=" + tools + ":" + os.Getenv("PATH")}}
		if bin.name == "PiG" {
			serve.flags = []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		} else {
			serve.flags = []string{"--octet-worker", absoluteOctetPath(t, worker), "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		}
		t.Run(bin.name, func(t *testing.T) {
			label := map[string]string{"PiG": "reg-pig--", "Octet": "reg-octet"}[bin.name]
			dir := filepath.Join(os.TempDir(), label+strconv.FormatInt(time.Now().UnixNano(), 10))
			if err := os.MkdirAll(dir, 0o700); err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = os.RemoveAll(dir) })
			home := absoluteOctetPath(t, dir)
			data := filepath.Join(home, "data")
			seedGatewayProvider(t, data, 200000)
			process := startServe(t, serve, home, data)
			defer func() { process.stop(t) }()
			client := &http.Client{Timeout: 20 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			open := func() *sql.DB {
				db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=500")
				if err != nil {
					t.Fatal(err)
				}
				return db
			}
			db := open()
			defer func() { db.Close() }()
			record := func(label string) {
				for n, request := range gateway.take() {
					bodies[index] = append(bodies[index], fmt.Sprintf("%s request %d\n%s", label, n, describeGatewayRequest(request)))
				}
			}
			type bot struct{ ID, name string }
			var created []string
			defer func() { ids[index] = regexp.MustCompile(strings.Join(created, "|")) }()
			create := func(name string) bot {
				gateway.script(gatewayText("Hello."))
				var made bot
				page := serveRequest(t, client, "POST", process.url+"/agents", owner, fmt.Sprintf(`{"name":%q,"role":"Keeper"}`, name), http.StatusCreated)
				if err := json.NewDecoder(page.Body).Decode(&made); err != nil || made.ID == "" {
					t.Fatalf("create %s: %v", name, err)
				}
				page.Body.Close()
				made.name = name
				created = append(created, made.ID)
				if out := awaitGatewayRun(t, db, "created:"+made.ID); out.run != "completed" {
					t.Fatalf("%s intro: %+v", name, out)
				}
				record(name + " intro")
				return made
			}
			count := 0
			turn := func(b bot, label string, steps ...gatewayStep) {
				t.Helper()
				count++
				id := fmt.Sprintf("%s-%d", b.name, count)
				gateway.script(steps...)
				body, _ := json.Marshal(contract.SendRequest{ID: id, Text: "Turn " + id})
				serveRequest(t, client, "POST", process.url+"/threads/"+b.ID+"/messages", owner, string(body), http.StatusAccepted).Body.Close()
				if out := awaitGatewayRun(t, db, id); out.run != "completed" {
					t.Fatalf("%s: %+v", id, out)
				}
				record(b.name + " " + label)
			}
			one, two := create("first"), create("second")
			// The registry is read for the first time here and answers only when the test lets it.
			turn(one, "before the refresh", gatewayText("Hi."))
			asked.Wait()
			turn(two, "before the refresh", gatewayText("Hi."))
			close(release)
			for end := time.Now().Add(20 * time.Second); ; time.Sleep(50 * time.Millisecond) {
				if _, err := os.Stat(filepath.Join(data, "external-agents", "registry.json")); err == nil {
					break
				}
				if time.Now().After(end) {
					t.Fatal("the registry was never saved")
				}
			}
			// Go's open sessions keep the tools they were opened with, so the refresh changes nothing yet.
			turn(one, "after the refresh, session still open", gatewayText("Sure."))
			// A new revision of the bot opens a new session, which declares the delegate tool as it reads now.
			serveRequest(t, client, "PATCH", process.url+"/agents/"+two.ID, owner, `{"role":"Archivist"}`, 200).Body.Close()
			turn(two, "after a revision", gatewayText("Sure."))
			turn(two, "a turn later", gatewayTool("call_1", "read", map[string]any{"path": "no-such-file.txt"}), gatewayText("Done."))
			// So does a restart.
			process.stop(t)
			db.Close()
			process = startServe(t, serve, home, data)
			owner = serveOwner(t, data)
			db = open()
			turn(one, "after a restart", gatewayText("Sure."))
			turn(one, "a turn after the restart", gatewayText("Sure."))
		})
	}
	if len(bodies[0]) == 0 || len(bodies[0]) != len(bodies[1]) {
		t.Fatalf("PiG made %d requests, Octet %d", len(bodies[0]), len(bodies[1]))
	}
	changed := false
	for i := range bodies[0] {
		t.Logf("%s: PiG lists the agent %v, Octet %v", strings.SplitN(bodies[0][i], "\n", 2)[0], strings.Contains(bodies[0][i], "fakecoder-acp (Fake Coder)"), strings.Contains(bodies[1][i], "fakecoder-acp (Fake Coder)"))
		var a, b any
		_ = json.Unmarshal([]byte(ids[0].ReplaceAllString(bodies[0][i][strings.Index(bodies[0][i], "\n")+1:], "<bot>")), &a)
		_ = json.Unmarshal([]byte(ids[1].ReplaceAllString(bodies[1][i][strings.Index(bodies[1][i], "\n")+1:], "<bot>")), &b)
		a, b = withoutRoster(a), withoutRoster(b)
		var diff []string
		jsonDiff("request", a, b, &diff)
		if len(diff) > 0 {
			t.Errorf("%s: PiG and Octet disagree:\n  %s", strings.SplitN(bodies[0][i], "\n", 2)[0], strings.Join(diff, "\n  "))
		}
		changed = changed || strings.Contains(bodies[0][i], "Installed on this server: fakecoder-acp (Fake Coder).")
	}
	// The refresh must have reached the model, or the run proved nothing.
	if !changed {
		t.Fatal("no request listed the registry's agent in the delegate tool")
	}
}
