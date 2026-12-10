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
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
)

// TestRustServeConfigChangeBodies reconfigures bots between turns and compares every provider request body, whole,
// between the two servers. PiG's history keeps each configuration change as a system message (the new instructions, the
// tools declared again or removed) and sends all of them on every later request, so the body grows with each change;
// the Rust server's request must carry the same messages in the same places.
func TestRustServeConfigChangeBodies(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_GATEWAY_SERVER"), os.Getenv("POLYMUX_RUST_DEBUG_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_GATEWAY_SERVER (built with -tags polymux_test_gateway), POLYMUX_RUST_DEBUG_SERVER and POLYMUX_OCTET_HOST")
	}
	keepInstructions = true
	t.Cleanup(func() { keepInstructions = false })
	var bodies [2][]string
	// A bot's id is random, and the peer roster in a request names it.
	var ids [2]*regexp.Regexp
	for index, bin := range []struct{ name, file string }{{"PiG", goBin}, {"Octet", rustBin}} {
		gateway := &gatewayEmulator{}
		server := httptest.NewUnstartedServer(gateway)
		server.Config.SetKeepAlivesEnabled(false)
		server.Start()
		t.Cleanup(server.Close)
		serve := serveBinary{file: absoluteOctetPath(t, bin.file), runtime: bin.name, env: []string{"POLYMUX_TEST_PROVIDER_URL=" + server.URL, offlineRegistry}}
		if bin.name == "PiG" {
			serve.flags = []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		} else {
			serve.flags = []string{"--octet-worker", absoluteOctetPath(t, worker), "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		}
		t.Run(bin.name, func(t *testing.T) {
			label := map[string]string{"PiG": "cfg-pig--", "Octet": "cfg-octet"}[bin.name]
			dir := filepath.Join(os.TempDir(), label+strconv.FormatInt(time.Now().UnixNano(), 10))
			if err := os.MkdirAll(dir, 0o700); err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() {
				if os.Getenv("POLYMUX_EVAL_KEEP") == "" {
					_ = os.RemoveAll(dir)
				} else {
					t.Logf("kept %s", dir)
				}
			})
			home := absoluteOctetPath(t, dir)
			data := filepath.Join(home, "data")
			seedTwoModelProvider(t, data)
			process := startServe(t, serve, home, data)
			defer process.stop(t)
			client := &http.Client{Timeout: 20 * time.Second}
			defer client.CloseIdleConnections()
			owner := serveOwner(t, data)
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=500")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			record := func(label string) {
				for n, request := range gateway.take() {
					bodies[index] = append(bodies[index], fmt.Sprintf("%s request %d\n%s", label, n, describeGatewayRequest(request)))
				}
			}
			var created []string
			defer func() { ids[index] = regexp.MustCompile(strings.Join(created, "|")) }()
			for b, plan := range [][]func(turn func(string, ...gatewayStep), patch func(string, string)){
				{ // tools added, then the same set again, then fewer, then more, then a different order
					func(turn func(string, ...gatewayStep), patch func(string, string)) {
						patch("configuration", `{"tools":["read","bash","find"]}`)
						turn("after a tool change", gatewayText("Sure."))
					},
					func(turn func(string, ...gatewayStep), patch func(string, string)) {
						turn("no change", gatewayText("Sure."))
					},
					func(turn func(string, ...gatewayStep), patch func(string, string)) {
						patch("configuration", `{"tools":["read"]}`)
						turn("fewer tools", gatewayText("Sure."))
					},
					func(turn func(string, ...gatewayStep), patch func(string, string)) {
						patch("configuration", `{"tools":["read","write","edit","bash"]}`)
						turn("more tools", gatewayText("Sure."))
					},
					func(turn func(string, ...gatewayStep), patch func(string, string)) {
						patch("configuration", `{"tools":["bash","read","write","edit"]}`)
						turn("reordered tools", gatewayText("Sure."))
					},
				},
				{ // a model change, then a tool step across a change, then a role change
					func(turn func(string, ...gatewayStep), patch func(string, string)) {
						patch("", `{"provider":"radius-alt","model":"balanced"}`)
						turn("model change", gatewayText("Sure."))
					},
					func(turn func(string, ...gatewayStep), patch func(string, string)) {
						patch("configuration", `{"tools":["read","bash"]}`)
						turn("tool step across a change", gatewayTool("call_1", "read", map[string]any{"path": "no-such-file.txt"}), gatewayText("Done."))
					},
					func(turn func(string, ...gatewayStep), patch func(string, string)) {
						patch("", `{"role":"Archivist","prompt":"Keep the archive."}`)
						turn("instructions change", gatewayText("Sure."))
					},
					func(turn func(string, ...gatewayStep), patch func(string, string)) {
						patch("configuration", `{"tools":["read"]}`)
						patch("", `{"provider":"radius-probe","model":"balanced"}`)
						turn("model and tools change", gatewayText("Sure."))
					},
				},
			} {
				name := fmt.Sprintf("bot-%c", 'a'+b)
				gateway.script(gatewayText("Hello."))
				var bot struct{ ID string }
				page := serveRequest(t, client, "POST", process.url+"/agents", owner, fmt.Sprintf(`{"name":%q,"role":"Keeper"}`, name), http.StatusCreated)
				if err := json.NewDecoder(page.Body).Decode(&bot); err != nil || bot.ID == "" {
					t.Fatalf("create %s: %v", name, err)
				}
				page.Body.Close()
				created = append(created, bot.ID)
				if out := awaitGatewayRun(t, db, "created:"+bot.ID); out.run != "completed" {
					t.Fatalf("%s intro: %+v", name, out)
				}
				record(name + " intro")
				count := 0
				turn := func(label string, steps ...gatewayStep) {
					t.Helper()
					count++
					id := fmt.Sprintf("%s-%d", name, count)
					gateway.script(steps...)
					body, _ := json.Marshal(contract.SendRequest{ID: id, Text: "Turn " + id})
					serveRequest(t, client, "POST", process.url+"/threads/"+bot.ID+"/messages", owner, string(body), http.StatusAccepted).Body.Close()
					if out := awaitGatewayRun(t, db, id); out.run != "completed" {
						t.Fatalf("%s: %+v", id, out)
					}
					record(name + " " + label)
				}
				patch := func(route, body string) {
					url, method := process.url+"/agents/"+bot.ID, "PATCH"
					if route != "" {
						url += "/" + route
					}
					serveRequest(t, client, method, url, owner, body, 200).Body.Close()
				}
				turn("first turn after the intro", gatewayText("Hi."))
				for _, step := range plan {
					step(turn, patch)
				}
			}
		})
	}
	if len(bodies[0]) == 0 || len(bodies[0]) != len(bodies[1]) {
		t.Fatalf("PiG made %d requests, Octet %d", len(bodies[0]), len(bodies[1]))
	}
	for i := range bodies[0] {
		var a, b any
		_ = json.Unmarshal([]byte(ids[0].ReplaceAllString(bodies[0][i][strings.Index(bodies[0][i], "\n")+1:], "<bot>")), &a)
		_ = json.Unmarshal([]byte(ids[1].ReplaceAllString(bodies[1][i][strings.Index(bodies[1][i], "\n")+1:], "<bot>")), &b)
		a, b = withoutRoster(a), withoutRoster(b)
		var diff []string
		jsonDiff("request", a, b, &diff)
		if len(diff) > 0 {
			t.Errorf("%s: PiG and Octet disagree:\n  %s", strings.SplitN(bodies[0][i], "\n", 2)[0], strings.Join(diff, "\n  "))
		}
	}
}

// withoutRoster blanks the peer roster a request carries, which lists the bots by their random ids in a random order.
func withoutRoster(value any) any {
	switch v := value.(type) {
	case string:
		if strings.HasPrefix(v, "Available peers (") {
			return "<roster>"
		}
	case map[string]any:
		for key, item := range v {
			v[key] = withoutRoster(item)
		}
	case []any:
		for i, item := range v {
			v[i] = withoutRoster(item)
		}
	}
	return value
}

// seedTwoModelProvider registers two Radius test providers with the one model Radius offers and makes the first the default, so
// a bot can be moved to another provider and model.
func seedTwoModelProvider(t *testing.T, data string) {
	t.Helper()
	prefs, err := settings.Open(filepath.Join(data, "settings.json"))
	if err != nil {
		t.Fatal(err)
	}
	reg := providers.Registry{Settings: prefs, Secrets: providers.NewKeychain(filepath.Join(data, "provider-keys"))}
	var list []providers.Provider
	for _, id := range []string{"radius-probe", "radius-alt"} {
		list = append(list, providers.Provider{
			ID: id, Name: id, Type: "radius", Enabled: true,
			Connections: []contract.ProviderConnection{{ID: id, Enabled: true}},
			Models:      []providers.Model{{ID: "balanced", Tags: []string{"text"}, Enabled: true, ContextWindow: 200000}},
		})
	}
	if err := reg.Save(list); err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"radius-probe", "radius-alt"} {
		if err := reg.SetKey(id, "radius-disposable-key-1234"); err != nil {
			t.Fatal(err)
		}
	}
	providerID, defaultModel := "radius-probe", "balanced"
	if _, err := prefs.Update(contract.SettingsPatch{DefaultProvider: &providerID, DefaultModel: &defaultModel}); err != nil {
		t.Fatal(err)
	}
}
