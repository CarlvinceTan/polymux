//go:build linux

package evals

import (
	"bufio"
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
)

// Add this file, rust_serve_provider_reads_test.go and rust_serve_provider_save_test.go
// to the Linux command in TestRustServeFirstBot, and include TestRustServeProviderKey.
func TestRustServeProviderKey(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	pig := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	rust := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-first-bot"}}
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()

	const (
		id      = "key-fixture"
		path    = "/provi%64ers/" + id + "/connect%69ons/" + id + "/k%65y?unused=1"
		initial = "seed-disposable-key-1234"
		rotated = "next-disposable-key-5678"
		greet   = "Hello from the rotated provider."
	)
	emulator := &Emulator{model: evalModel, key: rotated, steps: []Step{
		Fixed(func(req *ChatRequest) error {
			if !strings.Contains(requestText(req), "You were just created.") {
				return fmt.Errorf("model call did not contain the creation prompt")
			}
			return nil
		}, TextReply(greet)),
	}}
	var calls atomic.Int32
	provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		emulator.serve(w, r)
	}))
	t.Cleanup(provider.Close)
	writes := []struct {
		name, path, body, token, header string
		status                          int
		key, hint                       string
	}{
		{name: "missing bearer", path: path, body: `{"key":"unused"}`, status: 401},
		{name: "peer forbidden", path: path, body: `{"key":"unused"}`, token: "peer", status: 403},
		{name: "native origin", path: path, body: `{"key":"unused"}`, token: "app", header: "Origin", status: 403},
		{name: "native fetch site", path: path, body: `{"key":"unused"}`, token: "owner", header: "Sec-Fetch-Site", status: 403},
		{name: "unknown provider before body", path: "/providers/missing/connections/" + id + "/key", body: `{`, token: "owner", status: 404},
		{name: "invalid body before unknown connection", path: "/providers/" + id + "/connections/missing/key", body: `{"key":7}`, token: "owner", status: 400},
		{name: "unknown connection before empty key", path: "/providers/" + id + "/connections/missing/key", body: `{}`, token: "owner", status: 404},
		{name: "unknown field", path: path, body: `{"key":"unused","validator":"unused"}`, token: "owner", status: 400},
		{name: "trailing JSON", path: path, body: `{"key":"unused"}{}`, token: "owner", status: 400},
		{name: "blank key", path: path, body: `{"key":"\u0085 \t"}`, token: "owner", status: 400},
		{name: "null key", path: path, body: `null`, token: "owner", status: 400},
		{name: "trim as paired app", path: path, body: `{"KEY":"\t ` + initial + `\u00a0","key":null}`, token: "app", status: 200, key: initial, hint: "seed••••1234"},
		{name: "short key masks all bytes", path: path, body: `{"key":"tiny"}`, token: "owner", status: 200, key: "tiny", hint: "••••••••"},
		{name: "rotate as owner", path: path, body: `{"key":"\n ` + rotated + `\t"}`, token: "owner", status: 200, key: rotated, hint: "next••••5678"},
		{name: "invalid rotation preserves key", path: path, body: `{"key":false,"KEY":"unused"}`, token: "owner", status: 400},
	}
	type observed struct{ reply, list providerReadReply }
	want := make([]observed, len(writes))
	for _, bin := range []serveBinary{pig, rust} {
		t.Run(bin.runtime, func(t *testing.T) {
			home := t.TempDir()
			data := filepath.Join(home, "data")
			configured := data
			if bin.runtime == "Octet" {
				nested := filepath.Join(home, "profile", "nested")
				if err := os.MkdirAll(nested, 0700); err != nil {
					t.Fatal(err)
				}
				link := filepath.Join(home, "profile-link")
				if err := os.Symlink(nested, link); err != nil {
					t.Fatal(err)
				}
				data = filepath.Join(home, "profile", "data")
				configured = link + "/../data"
			}
			app, peer := providerReaders(t, data)
			process := startServe(t, bin, home, configured)
			owner := serveOwner(t, data)
			tokens := map[string]string{"app": app, "peer": peer, "owner": owner}
			create := fmt.Sprintf(`{"id":%q,"type":"custom","name":"Key fixture","baseURL":%q,
				"enabled":true,"models":[{"id":%q,"enabled":true,"tags":["text"]}]}`, id, provider.URL+"/v1/", evalModel)
			serveRequest(t, client, "POST", process.url+"/providers", owner, create, 200).Body.Close()
			file := filepath.Join(data, "settings.json")
			before := providerFile(t, file)
			keys := providers.NewKeychain(filepath.Join(data, "provider-keys"))
			read := func() providerReadReply {
				t.Helper()
				return probeProviderRead(t, client, process.url, providerReadProbe{method: "GET", path: "/providers", token: owner, status: 200})
			}
			old := read()
			last := ""
			for i, step := range writes {
				t.Run(step.name, func(t *testing.T) {
					reply := putProviderKey(t, client, process.url, step.path, tokens[step.token], step.header, step.body, step.status)
					got := observed{reply, read()}
					for _, raw := range []string{initial, rotated, "tiny"} {
						if strings.Contains(got.reply.body, raw) || strings.Contains(got.list.body, raw) {
							t.Fatal("key leaked in response")
						}
					}
					if !bytes.Equal(before, providerFile(t, file)) {
						t.Fatal("PUT rewrote settings")
					}
					if step.status == 200 {
						last = step.key
						var saved contract.Provider
						if err := json.Unmarshal([]byte(reply.body), &saved); err != nil ||
							saved.ID != id || len(saved.Connections) != 1 || saved.Connections[0].Status != "api_key" ||
							saved.Connections[0].KeyHint != step.hint {
							t.Fatalf("PUT did not return the masked provider: %s (%v)", reply.body, err)
						}
					} else if got.list != old {
						t.Fatal("refusal changed the live provider projection")
					}
					stored, err := keys.Get(id)
					if last == "" && err == nil || last != "" && (err != nil || stored != last) {
						t.Fatal("scoped credential did not match the last successful PUT")
					}
					old = got.list
					if bin.runtime == "PiG" {
						want[i] = got
					} else if got != want[i] {
						t.Fatalf("Go and Rust differ:\nGo   %+v\nRust %+v", want[i], got)
					}
				})
			}
			if t.Failed() {
				return
			}
			if calls.Load() != 0 {
				t.Fatal("a key write contacted the provider")
			}
			entries, err := os.ReadDir(keys.Dir)
			if err != nil || len(entries) != 1 {
				t.Fatalf("expected exactly one file in scoped credential store: %v", err)
			}
			info, err := entries[0].Info()
			if err != nil || !info.Mode().IsRegular() || info.Mode().Perm() != 0600 {
				t.Fatalf("scoped key file is not owner-only: %v (%v)", info, err)
			}
			process.stop(t)
			process = startServe(t, bin, home, configured)
			if got := read(); got != old {
				t.Fatalf("restarted provider projection = %+v, want %+v", got, old)
			}
			if bin.runtime == "Octet" {
				for _, invalid := range []string{"internal whitespace", strings.Repeat("x", 1501)} {
					got := putProviderKey(t, client, process.url, path, owner, "", fmt.Sprintf(`{"key":%q}`, invalid), 400)
					if !strings.Contains(got.body, `"invalid_key"`) || strings.Contains(got.body, invalid) {
						t.Fatalf("unsupported key response = %s", got.body)
					}
				}
				shutdownKeyWrite(t, client, process, path, owner)
				bootstrap := startServe(t, serveBinary{file: rust.file, runtime: "bootstrap", flags: []string{"--bootstrap-only"}}, home, data)
				checkKeyRefusal(t, client, bootstrap, path, owner, 503, "bootstrap_only")
				bootstrap.stop(t)
				process = startServe(t, bin, home, configured)

				const maintenance = "disposable-provider-key"
				for _, action := range []string{"begin", "seal"} {
					body := fmt.Sprintf(`{"id":%q,"action":%q}`, maintenance, action)
					serveRequest(t, client, "POST", process.url+"/maintenance", owner, body, 200).Body.Close()
				}
				checkKeyRefusal(t, client, process, path, owner, 503, "updating")
				body := fmt.Sprintf(`{"id":%q,"action":"cancel"}`, maintenance)
				serveRequest(t, client, "POST", process.url+"/maintenance", owner, body, 200).Body.Close()

				var agents []contract.Agent
				firstBotRead(t, client, process.url+"/agents", owner, &agents)
				if len(agents) != 0 {
					t.Fatal("expected a fresh profile before creating the first bot")
				}
				defaults := fmt.Sprintf(`{"defaultProvider":%q,"defaultModel":%q,"defaultReasoning":"off"}`, id, evalModel)
				serveRequest(t, client, "PATCH", process.url+"/settings", owner, defaults, 200).Body.Close()
				created := firstBotCreate(t.Context(), client, process.url, owner)
				var bot contract.Agent
				if err := json.Unmarshal(created.body, &bot); created.err != nil || created.status != 201 || err != nil || bot.ID == "" {
					t.Fatalf("create first bot: HTTP %d %s (%v, %v)", created.status, created.body, created.err, err)
				}
				checkKeyRefusal(t, client, process, path, owner, 503, "provider_runtime_active")
				turn := awaitServeTurn(t, firstBotDB(t, data), "created:"+bot.ID, "completed", "done")
				if err := emulator.Done(); err != nil || calls.Load() != 1 || turn.text != greet {
					t.Fatalf("first provider call did not authenticate with the rotated key and complete the greeting: %v", err)
				}
				t.Log("Rust's first model request authenticated with the rotated key and completed its greeting after restart")
				if got, err := keys.Get(id); err != nil || got != rotated || read() != old {
					t.Fatal("a refused write changed the rotated credential")
				}
			}
			process.stop(t)
		})
	}

	t.Run("Rust refuses ambiguous, unsupported and linked entries", func(t *testing.T) {
		target := fmt.Sprintf(`{"id":%q,"type":"custom","connections":[{"id":%q,"enabled":true}]}`, id, id)
		tests := []struct {
			name, list, code string
			status           int
		}{
			{"duplicate provider", target + "," + target, "connection_conflict", 409},
			{"duplicate connection", strings.Replace(target, `}]`, `},{"id":"`+id+`"}]`, 1), "connection_conflict", 409},
			{"shared disabled connection", target + `,{"id":"other","connections":[{"id":"` + id + `"}]}`, "connection_conflict", 409},
			// Each entry lists its connections: a provider without any is migrated at startup, as in Go.
			{"shared manifest account", target + `,{"id":"` + id + `#auth","connections":[{"id":"` + id + `#auth"}]}`, "connection_conflict", 409},
			{"multiple connections", strings.Replace(target, `}]`, `},{"id":"second"}]`, 1), "unsupported_connection", 422},
			{"linked key file", target, "key_store", 500},
		}
		for _, test := range tests {
			t.Run(test.name, func(t *testing.T) {
				home := t.TempDir()
				data := filepath.Join(home, "data")
				keyDir := filepath.Join(data, "provider-keys")
				if err := os.MkdirAll(keyDir, 0700); err != nil {
					t.Fatal(err)
				}
				disk := []byte(`{"settings":{"revision":1,"appearance":"system","liveProvider":"gemini",
					"liveModel":"gemini-3.8-live","liveVoice":"Aoede","voicePrompt":"Disposable prompt."},
					"providers":[` + test.list + `]}`)
				file := filepath.Join(data, "settings.json")
				if err := os.WriteFile(file, disk, 0600); err != nil {
					t.Fatal(err)
				}
				outside := filepath.Join(home, "unrelated")
				if test.name == "linked key file" {
					if err := os.WriteFile(outside, []byte("unchanged"), 0600); err != nil {
						t.Fatal(err)
					}
					name := sha256.Sum256([]byte(providers.Service + "/" + id))
					if err := os.Link(outside, filepath.Join(keyDir, fmt.Sprintf("%x", name))); err != nil {
						t.Fatal(err)
					}
				}
				process := startServe(t, rust, home, data)
				checkKeyRefusal(t, client, process, path, serveOwner(t, data), test.status, test.code)
				if test.name == "linked key file" && string(providerFile(t, outside)) != "unchanged" {
					t.Fatal("a refused write modified a linked file")
				}
				if !bytes.Equal(disk, providerFile(t, file)) {
					t.Fatal("a refused write modified the settings file")
				}
				process.stop(t)
			})
		}
	})
}

func shutdownKeyWrite(t *testing.T, client *http.Client, process serveProcess, path, owner string) {
	t.Helper()
	addr := strings.TrimPrefix(process.url, "http://")
	deadline := time.Now().Add(3 * time.Second)
	dial := func() net.Conn {
		conn, err := net.DialTimeout("tcp", addr, time.Second)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { conn.Close() })
		if err := conn.SetDeadline(deadline); err != nil {
			t.Fatal(err)
		}
		return conn
	}
	conn, idle := dial(), dial()
	if _, err := fmt.Fprintf(idle, "GET /health HTTP/1.1\r\nHost: %s\r\nAuthorization: Bearer %s\r\n\r\n", addr, owner); err != nil {
		t.Fatal(err)
	}
	idleReader := bufio.NewReader(idle)
	health, err := http.ReadResponse(idleReader, nil)
	if err != nil {
		t.Fatal(err)
	}
	_, err = io.Copy(io.Discard, health.Body)
	health.Body.Close()
	if err != nil || health.StatusCode != 200 {
		t.Fatalf("idle connection health: HTTP %d (%v)", health.StatusCode, err)
	}
	const body = `{"key":"shutdown-disposable-key"}`
	if _, err := fmt.Fprintf(conn, "PUT %s HTTP/1.1\r\nHost: %s\r\nAuthorization: Bearer %s\r\nContent-Length: %d\r\n\r\n{",
		path, addr, owner, len(body)); err != nil {
		t.Fatal(err)
	}
	for time.Now().Before(deadline) {
		var status struct{ Active int }
		firstBotRead(t, client, process.url+"/maintenance", owner, &status)
		if status.Active == 1 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if time.Now().After(deadline) {
		t.Fatal("incomplete PUT did not acquire a maintenance permit")
	}
	if err := process.pid.Signal(syscall.SIGTERM); err != nil {
		t.Fatal(err)
	}
	// Graceful shutdown closes idle connections while waiting on in-flight requests.
	if _, err := idleReader.ReadByte(); err != io.EOF {
		t.Fatalf("idle connection did not close after SIGTERM: %v", err)
	}
	if _, err := io.WriteString(conn, body[1:]); err != nil {
		t.Fatal(err)
	}
	reply, err := http.ReadResponse(bufio.NewReader(conn), nil)
	if err != nil {
		t.Fatal(err)
	}
	data, err := io.ReadAll(reply.Body)
	reply.Body.Close()
	if err != nil || reply.StatusCode != 503 || !strings.Contains(string(data), `"closing"`) {
		t.Fatalf("in-flight key write after SIGTERM: HTTP %d %s (%v)", reply.StatusCode, data, err)
	}
	select {
	case err := <-process.done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(6 * time.Second):
		t.Fatal("server did not exit after refusing key write")
	}
}

func checkKeyRefusal(t *testing.T, client *http.Client, process serveProcess, path, owner string, status int, code string) {
	t.Helper()
	got := putProviderKey(t, client, process.url, path, owner, "", `{"key":"refused-disposable-key"}`, status)
	if !strings.Contains(got.body, `"`+code+`"`) || strings.Contains(got.body, "refused-disposable-key") {
		t.Fatalf("refusal did not return %s without the submitted key: %s", code, got.body)
	}
}

func putProviderKey(t *testing.T, client *http.Client, base, path, token, header, body string, status int) providerReadReply {
	t.Helper()
	req, err := http.NewRequestWithContext(t.Context(), http.MethodPut, base+path, strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	if header != "" {
		req.Header.Set(header, "https://provider-key.invalid")
	}
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	raw, err := io.ReadAll(resp.Body)
	if err != nil || resp.StatusCode != status {
		t.Fatalf("PUT %s: HTTP %d, want %d: %s (%v)", path, resp.StatusCode, status, raw, err)
	}
	return providerReadReply{body: string(raw), content: resp.Header.Get("Content-Type"),
		cache: resp.Header.Get("Cache-Control"), nosniff: resp.Header.Get("X-Content-Type-Options"),
		length: resp.Header.Get("Content-Length"), transfer: strings.Join(resp.TransferEncoding, ",")}
}
