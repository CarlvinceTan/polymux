//go:build unix

package evals

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
)

// loadEndpoint is one loopback provider that keeps the streams it accepts open until the test lets them end, refuses
// one request as busy, and counts what reaches it.
type loadEndpoint struct {
	mu sync.Mutex
	// holding is whether a request is held; busyAt is the arrival, counted from one, that is refused as busy.
	holding  bool
	busyAt   int
	arrivals int
	total    int
	live     int
	peak     int
	held     []chan struct{}
}

func (e *loadEndpoint) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	_, _ = io.Copy(io.Discard, r.Body)
	e.mu.Lock()
	e.total++
	var release chan struct{}
	if e.holding {
		e.arrivals++
		if e.arrivals == e.busyAt {
			e.mu.Unlock()
			w.Header().Set("Content-Type", "application/json")
			w.Header().Set("Retry-After", "2")
			w.WriteHeader(http.StatusServiceUnavailable)
			_, _ = io.WriteString(w, "{\"error\":{\"message\":\"Service is too busy\"}}")
			return
		}
		release = make(chan struct{})
		e.held = append(e.held, release)
	}
	e.live++
	e.peak = max(e.peak, e.live)
	e.mu.Unlock()
	defer func() {
		e.mu.Lock()
		e.live--
		e.mu.Unlock()
	}()
	w.Header().Set("Content-Type", "text/event-stream")
	chunk := func(delta map[string]any, finish any, usage any) {
		line, _ := json.Marshal(map[string]any{"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "chosen",
			"choices": []map[string]any{{"index": 0, "delta": delta, "finish_reason": finish}}, "usage": usage})
		_, _ = fmt.Fprintf(w, "data: %s\n\n", line)
		if f, ok := w.(http.Flusher); ok {
			f.Flush()
		}
	}
	chunk(map[string]any{"role": "assistant", "content": "Working"}, nil, nil)
	if release != nil {
		select {
		case <-release:
		case <-r.Context().Done():
			return
		}
	}
	chunk(map[string]any{"content": " done"}, "stop", map[string]any{"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18})
	_, _ = io.WriteString(w, "data: [DONE]\n\n")
}

// finishOne lets the oldest held stream end; it reports whether there was one.
func (e *loadEndpoint) finishOne() bool {
	e.mu.Lock()
	defer e.mu.Unlock()
	if len(e.held) == 0 {
		return false
	}
	close(e.held[0])
	e.held = e.held[1:]
	return true
}

func (e *loadEndpoint) snapshot() (arrivals, total, peak int) {
	e.mu.Lock()
	defer e.mu.Unlock()
	return e.arrivals, e.total, e.peak
}

// TestRustServeProviderLoad runs twelve bots at once against one provider that answers one request busy while five
// others are in flight, and compares how many requests reach the provider after each stream ends. Go keeps no limit
// until a provider says it is busy, then holds the calls to one provider's host to half of what was in flight, queues
// the rest, and lifts the limit one success at a time, so the admission profile is exact: with the limit at three and
// five streams open nothing new is sent, each stream that ends raises the limit by one, and the waiting requests are
// let in as the room allows. The Rust host owns the same limit for the worker's calls.
func TestRustServeProviderLoad(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	const bots = 12
	var profiles [2][]string
	for index, bin := range []struct{ name, file string }{{"PiG", goBin}, {"Octet", rustBin}} {
		endpoint := &loadEndpoint{}
		server := httptest.NewUnstartedServer(endpoint)
		server.Config.SetKeepAlivesEnabled(false)
		server.Start()
		t.Cleanup(server.Close)
		serve := serveBinary{file: absoluteOctetPath(t, bin.file), runtime: bin.name}
		if bin.name == "PiG" {
			serve.flags = []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		} else {
			serve.flags = []string{"--octet-worker", absoluteOctetPath(t, worker), "--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}
		}
		t.Run(bin.name, func(t *testing.T) {
			label := map[string]string{"PiG": "pl-pig---", "Octet": "pl-octet--"}[bin.name]
			dir := filepath.Join(os.TempDir(), label+strconv.FormatInt(time.Now().UnixNano(), 10))
			if err := os.MkdirAll(dir, 0o700); err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = os.RemoveAll(dir) })
			home := absoluteOctetPath(t, dir)
			data := filepath.Join(home, "data")
			seedLoadProvider(t, data, server.URL)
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
			var ids []string
			for i := 0; i < bots; i++ {
				var bot struct{ ID string }
				page := serveRequest(t, client, "POST", process.url+"/agents", owner, fmt.Sprintf("{\"name\":\"Loader %c\",\"role\":\"Keeper\"}", 'a'+i), http.StatusCreated)
				if err := json.NewDecoder(page.Body).Decode(&bot); err != nil || bot.ID == "" {
					t.Fatalf("create bot %d: %v", i, err)
				}
				page.Body.Close()
				if out := awaitGatewayRun(t, db, "created:"+bot.ID); out.run != "completed" {
					t.Fatalf("bot %d intro: %+v", i, out)
				}
				ids = append(ids, bot.ID)
			}
			send := func(i int) {
				body, _ := json.Marshal(contract.SendRequest{ID: fmt.Sprintf("load-%02d", i), Text: "Work on it."})
				serveRequest(t, client, "POST", process.url+"/threads/"+ids[i]+"/messages", owner, string(body), http.StatusAccepted).Body.Close()
			}
			endpoint.mu.Lock()
			endpoint.holding, endpoint.busyAt, endpoint.arrivals, endpoint.total = true, 6, 0, 0
			endpoint.mu.Unlock()
			var profile []string
			// Six bots start together: the sixth request is answered busy while the other five are in flight.
			for i := 0; i < 6; i++ {
				send(i)
			}
			for end := time.Now().Add(30 * time.Second); ; time.Sleep(50 * time.Millisecond) {
				if arrivals, _, _ := endpoint.snapshot(); arrivals >= 6 {
					break
				}
				if time.Now().After(end) {
					t.Fatal("the first six requests never arrived")
				}
			}
			time.Sleep(800 * time.Millisecond)
			// Six more start against a limit of three with five open: they wait with the refused one, which is told to
			// come back in two seconds.
			for i := 6; i < bots; i++ {
				send(i)
			}
			time.Sleep(4 * time.Second)
			arrivals, _, _ := endpoint.snapshot()
			profile = append(profile, fmt.Sprintf("while limited: %d arrived", arrivals))
			// Each stream that ends lets the limit grow by one, and the queue in as far as it allows.
			finished := func() int {
				n := 0
				for i := range ids {
					var status string
					if err := db.QueryRow("SELECT r.status FROM jobs j JOIN runs r ON r.job_id=j.id WHERE j.id=?", fmt.Sprintf("load-%02d", i)).Scan(&status); err == nil && status == "completed" {
						n++
					}
				}
				return n
			}
			for step := 1; step <= 40 && finished() < bots; step++ {
				ended := endpoint.finishOne()
				time.Sleep(700 * time.Millisecond)
				arrivals, _, _ := endpoint.snapshot()
				profile = append(profile, fmt.Sprintf("step %d ended=%t: %d arrived", step, ended, arrivals))
			}
			if n := finished(); n != bots {
				t.Fatalf("only %d of %d bots finished", n, bots)
			}
			_, total, peak := endpoint.snapshot()
			profile = append(profile, fmt.Sprintf("requests=%d", total))
			t.Logf("%s peak=%d\n%v", bin.name, peak, profile)
			profiles[index] = profile
		})
	}
	if len(profiles[0]) == 0 || len(profiles[1]) == 0 {
		t.FailNow()
	}
	if profiles[0][0] != "while limited: 6 arrived" {
		t.Fatalf("Go let requests past the limit: %q", profiles[0][0])
	}
	if fmt.Sprint(profiles[0]) != fmt.Sprint(profiles[1]) {
		t.Errorf("admission profiles differ:\nPiG   %v\nOctet %v", profiles[0], profiles[1])
	}
}

func seedLoadProvider(t *testing.T, data, url string) {
	t.Helper()
	prefs, err := settings.Open(filepath.Join(data, "settings.json"))
	if err != nil {
		t.Fatal(err)
	}
	reg := providers.Registry{Settings: prefs, Secrets: providers.NewKeychain(filepath.Join(data, "provider-keys"))}
	if err := reg.Save([]providers.Provider{{ID: "own", Name: "Own", Type: "custom", Enabled: true, BaseURL: url + "/v1",
		Connections: []contract.ProviderConnection{{ID: "own", Enabled: true}},
		Models:      []providers.Model{{ID: "chosen", Tags: []string{"text"}, Enabled: true}}}}); err != nil {
		t.Fatal(err)
	}
	if err := reg.SetKey("own", "disposable-key-own-1234"); err != nil {
		t.Fatal(err)
	}
	providerID, model := "own", "chosen"
	if _, err := prefs.Update(contract.SettingsPatch{DefaultProvider: &providerID, DefaultModel: &model}); err != nil {
		t.Fatal(err)
	}
}
