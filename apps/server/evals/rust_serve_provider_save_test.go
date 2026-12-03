//go:build unix

package evals

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
)

// On Linux, select the serve harness files as in TestRustServeRegistryModel
// and add rust_serve_provider_reads_test.go and this file.
func TestRustServeProviderSave(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	goServe := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	rustServe := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-first-bot"}}
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()

	// Use unique account names: the Go oracle may look for legacy, unscoped
	// Keychain entries on macOS. Only seed credentials on the file backend.
	id := device.NewToken()
	voiceID := "voice-" + id
	valid := func(name string) string {
		return fmt.Sprintf(`{"ID":%q,"type":"custom","name":"Café <&>","baseURL":"http://127.0.0.1:1/v1/",
			"enabled":true,"order":42,"headers":{"X-Team":"A&B"},"sessionHeader":"X-Session",
			"models":[{"ID":"text-model","tags":["text"],"enabled":true,"contextWindow":4096},null],
			"models":[{"reasoning":["off","high"]},{}],
			"connections":[{"id":"untrusted","name":"Submitted","status":"oauth","keyHint":"never-return-input"}]}`, name)
	}
	writes := []struct {
		name, body, token, header string
		status                    int
	}{
		{"requires bearer", valid(id), "none", "", 401},
		{"unknown bearer", valid(id), "unknown", "", 401},
		{"peer forbidden", valid(id), "peer", "", 403},
		{"native origin", valid(id), "app", "Origin", 403},
		{"native fetch site", valid(id), "owner", "Sec-Fetch-Site", 403},
		{"array", `[]`, "", "", 400},
		{"invalid JSON", `{`, "", "", 400},
		{"unknown field", `{"key":"never-return-input"}`, "", "", 400},
		{"unknown model field", `{"models":[{"extra":true}]}`, "", "", 400},
		{"unknown connection field", `{"connections":[{"key":"never-return-input"}]}`, "", "", 400},
		{"repeated wrong type", `{"ID":true,"id":"valid"}`, "", "", 400},
		{"oversized", `{"name":"` + strings.Repeat("a", 1<<20) + `"}`, "", "", 400},
		{"oversized suffix", valid(id) + strings.Repeat(" ", 1<<20), "", "", 400},
		{"trailing object", valid(id) + `{}`, "", "", 400},
		{"null", `null`, "", "", 400},
		{"bad ID", strings.Replace(valid(id), id, "wrong~id", 1), "", "", 400},
		{"bad URL", strings.Replace(valid(id), "http://127.0.0.1:1/v1/", "http:///missing-host", 1), "", "", 400},
		{"bad escape", strings.Replace(valid(id), "/v1/", "/%zz/", 1), "", "", 400},
		{"URL credentials", strings.Replace(valid(id), "127.0.0.1", "user:never-return-input@127.0.0.1", 1), "", "", 400},
		{"credential header", strings.Replace(valid(id), `"X-Team":"A&B"`, `"x-GoOg-Api-KEY":"never-return-input"`, 1), "", "", 400},
		{"create as paired app", valid(id), "app", "", 200},
		{"duplicate is not an edit", valid(id), "owner", "", 409},
		{"create as owner", valid("second-" + id), "owner", "", 200},
	}
	type observed struct {
		reply providerReadReply
		list  providerReadReply
		disk  []byte
	}
	want := make([]observed, len(writes))
	for _, bin := range []serveBinary{goServe, rustServe} {
		t.Run(bin.runtime, func(t *testing.T) {
			home := t.TempDir()
			data := filepath.Join(home, "data")
			file := filepath.Join(data, "settings.json")
			app, peer := providerReaders(t, data)
			seed := fmt.Sprintf(`{"settings":{"revision":12,"appearance":"dark","liveProvider":"gemini",
				"liveModel":"gemini-3.8-live","liveVoice":"Aoede","voicePrompt":"Disposable voice prompt."},"providers":[
				{"id":%q,"type":"openai","name":"Existing voice provider","enabled":true,"order":7,
				"connections":[{"id":%q,"enabled":true}]}]}`, voiceID, voiceID)
			if err := os.WriteFile(file, []byte(seed), 0600); err != nil {
				t.Fatal(err)
			}
			keyDir := filepath.Join(data, "provider-keys")
			const rawKey = "abcd-never-return-input-wxyz"
			if runtime.GOOS != "darwin" {
				if err := providers.NewKeychain(keyDir).Set(id, rawKey); err != nil {
					t.Fatal(err)
				}
			}
			process := startServe(t, bin, home, data)
			owner := serveOwner(t, data)
			tokens := map[string]string{"": owner, "owner": owner, "app": app, "peer": peer, "unknown": device.NewToken()}
			read := func(path string) providerReadReply {
				t.Helper()
				return probeProviderRead(t, client, process.url, providerReadProbe{method: "GET", path: path, token: owner, status: 200})
			}
			voice := func() []string {
				t.Helper()
				var snapshot contract.Settings
				if err := json.Unmarshal([]byte(read("/settings").body), &snapshot); err != nil || snapshot.Revision != 12 {
					t.Fatalf("settings revision = %d, want 12 (%v)", snapshot.Revision, err)
				}
				return snapshot.SpeechKeys
			}
			if got := voice(); len(got) != 0 {
				t.Fatalf("unconfigured voice keys = %v", got)
			}
			// Change a scoped key while the settings cache is warm.
			// A successful provider save has to recheck keys without a revision bump.
			if runtime.GOOS != "darwin" {
				if err := providers.NewKeychain(keyDir).Set(voiceID, rawKey); err != nil {
					t.Fatal(err)
				}
				if got := voice(); len(got) != 0 {
					t.Fatalf("voice keys were not cached before provider creation: %v", got)
				}
			}
			list := read("/providers")
			for i, w := range writes {
				t.Run(w.name, func(t *testing.T) {
					before := providerFile(t, file)
					probe := providerReadProbe{w.name, "POST", "/provi%64ers?unused=1", tokens[w.token], w.header, w.status}
					reply := postProvider(t, client, process.url, probe, w.body)
					got := observed{reply, read("/providers"), providerFile(t, file)}
					if strings.Contains(reply.body, "never-return-input") || strings.Contains(got.list.body, "never-return-input") ||
						bytes.Contains(got.disk, []byte("never-return-input")) {
						t.Fatal("provider save leaked submitted or stored credential material")
					}
					if w.status == 200 {
						var p contract.Provider
						if err := json.Unmarshal([]byte(reply.body), &p); err != nil || p.Order != 42 ||
							len(p.Connections) != 1 || p.Connections[0].ID != p.ID || !p.Connections[0].Enabled ||
							p.Connections[0].Name != "" || p.Connections[0].Status == "oauth" {
							t.Fatalf("POST projection = %s (%v)", reply.body, err)
						}
						if p.ID == id && runtime.GOOS != "darwin" && p.Connections[0].KeyHint != "abcd••••wxyz" {
							t.Fatalf("expected only the masked scoped key: %s", reply.body)
						}
						if keys := voice(); runtime.GOOS != "darwin" && (len(keys) != 1 || keys[0] != "openai") {
							t.Fatalf("provider write did not invalidate settings cache: %v", keys)
						}
					} else if got.list != list || !bytes.Equal(before, got.disk) {
						t.Fatal("refused POST changed the live list or persisted settings")
					}
					list = got.list
					if bin.runtime == "PiG" {
						want[i] = got
					} else if got.reply != want[i].reply || got.list != want[i].list ||
						w.status == 200 && !bytes.Equal(got.disk, want[i].disk) {
						t.Fatalf("Go and Rust differ:\nGo   %+v %s\nRust %+v %s", want[i].reply, want[i].disk, got.reply, got.disk)
					}
				})
			}
			process.stop(t)
			process = startServe(t, bin, home, data)
			if got := read("/providers"); got != list {
				t.Fatalf("restarted provider projection = %+v, want %+v", got, list)
			}
			if bin.runtime == "Octet" && runtime.GOOS != "darwin" {
				t.Run("active first-bot runtime refuses provider changes", func(t *testing.T) {
					defaults := fmt.Sprintf(`{"defaultProvider":%q,"defaultModel":"text-model","defaultReasoning":"off"}`, id)
					serveRequest(t, client, "PATCH", process.url+"/settings", owner, defaults, 200).Body.Close()
					serveRequest(t, client, "POST", process.url+"/agents", owner, `{"name":"Provider scope fixture"}`, 201).Body.Close()
					probe := providerReadProbe{path: "/providers", token: owner, status: 503}
					before := providerFile(t, file)
					got := postProvider(t, client, process.url, probe, valid("late-"+id))
					if !strings.Contains(got.body, `"provider_runtime_active"`) ||
						read("/providers") != list || !bytes.Equal(before, providerFile(t, file)) {
						t.Fatalf("POST after activation = %s; expected refusal and unchanged registry", got.body)
					}
				})
			}
			process.stop(t)
		})
	}

	t.Run("sealed and bootstrap admission", func(t *testing.T) {
		home := t.TempDir()
		data := filepath.Join(home, "data")
		rust := startServe(t, rustServe, home, data)
		owner := serveOwner(t, data)
		const maintenance = "disposable-provider-save"
		for _, action := range []string{"begin", "seal"} {
			body := fmt.Sprintf(`{"id":%q,"action":%q}`, maintenance, action)
			serveRequest(t, client, "POST", rust.url+"/maintenance", owner, body, 200).Body.Close()
		}
		probe := providerReadProbe{method: "POST", path: "/providers", token: owner, status: 503}
		if result := postProvider(t, client, rust.url, probe, valid(id)); !strings.Contains(result.body, `"updating"`) {
			t.Fatalf("sealed POST response = %s", result.body)
		}
		body := fmt.Sprintf(`{"id":%q,"action":"cancel"}`, maintenance)
		serveRequest(t, client, "POST", rust.url+"/maintenance", owner, body, 200).Body.Close()
		rust.stop(t)

		bootstrap := serveBinary{file: rustServe.file, runtime: "bootstrap", flags: []string{"--bootstrap-only"}}
		rust = startServe(t, bootstrap, home, data)
		if result := postProvider(t, client, rust.url, probe, valid(id)); !strings.Contains(result.body, `"bootstrap_only"`) {
			t.Fatalf("bootstrap POST response = %s", result.body)
		}
		if got := probeProviderRead(t, client, rust.url, providerReadProbe{method: "GET", path: "/providers", token: owner, status: 200}); got.body != "[]\n" {
			t.Fatalf("refused POST changed provider list: %s", got.body)
		}
		rust.stop(t)
	})
}

func postProvider(t *testing.T, client *http.Client, base string, probe providerReadProbe, body string) providerReadReply {
	t.Helper()
	req, err := http.NewRequestWithContext(t.Context(), "POST", base+probe.path, strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	if probe.token != "" {
		req.Header.Set("Authorization", "Bearer "+probe.token)
	}
	if probe.header != "" {
		req.Header.Set(probe.header, "https://provider-save.invalid")
	}
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	raw, err := io.ReadAll(resp.Body)
	if err != nil || resp.StatusCode != probe.status {
		t.Fatalf("POST HTTP %d, want %d: %s (%v)", resp.StatusCode, probe.status, raw, err)
	}
	return providerReadReply{body: string(raw), content: resp.Header.Get("Content-Type"),
		cache: resp.Header.Get("Cache-Control"), nosniff: resp.Header.Get("X-Content-Type-Options"),
		length: resp.Header.Get("Content-Length"), transfer: strings.Join(resp.TransferEncoding, ",")}
}

func providerFile(t *testing.T, file string) []byte {
	t.Helper()
	raw, err := os.ReadFile(file)
	if err != nil {
		t.Fatal(err)
	}
	return raw
}
