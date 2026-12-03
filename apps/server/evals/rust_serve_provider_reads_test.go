//go:build unix

package evals

import (
	"bytes"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
)

// Run with POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER. On Linux, use the
// file-selected serve harness command above TestRustServeRegistryModel and
// include rust_serve_provider_reads_test.go with -run '^TestRustServeProviderReads$'.
func TestRustServeProviderReads(t *testing.T) {
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER to locally built binaries")
	}
	goServe := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	rustServe := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "bootstrap",
		flags: []string{"--bootstrap-only"}}
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()

	for _, profile := range []string{"fresh", "stored"} {
		t.Run(profile, func(t *testing.T) {
			if profile == "stored" && runtime.GOOS == "darwin" {
				t.Skip("stored credential fixture requires the file backend; Go can migrate Keychain items on read")
			}
			home := t.TempDir()
			data := filepath.Join(home, "data")
			app, peer := providerReaders(t, data)
			file := filepath.Join(data, "settings.json")
			if profile == "stored" {
				seedProviderReads(t, data)
			}
			goServer := startServe(t, goServe, home, data)
			before, err := os.ReadFile(file)
			if err != nil {
				t.Fatal(err)
			}
			owner := serveOwner(t, data)
			probes := []providerReadProbe{
				{"list", "GET", "/providers", owner, "", 200},
				{"list head", "HEAD", "/providers", owner, "", 200},
				{"ordered options", "GET", "/providers/options", app, "", 200},
				{"options head", "HEAD", "/providers/options", owner, "", 200},
				{"escaped segments", "GET", "/provi%64ers/optio%6Es?ignored=1", owner, "", 200},
				{"escaped slash", "GET", "/providers%2Foptions", owner, "", 404},
				{"list native only", "GET", "/providers", owner, "Origin", 403},
				{"options native only", "HEAD", "/providers/options", owner, "Sec-Fetch-Site", 403},
				{"bearer required", "GET", "/providers/options", "", "Origin", 401},
				{"peer forbidden", "GET", "/providers", peer, "", 403},
				{"unknown app", "HEAD", "/providers", device.NewToken(), "", 401},
				{"settings revision", "GET", "/settings", owner, "", 200},
			}
			want := make([]providerReadReply, len(probes))
			for i, probe := range probes {
				want[i] = probeProviderRead(t, client, goServer.url, probe)
			}
			goServer.stop(t)
			rust := startServe(t, rustServe, home, data)
			for i, probe := range probes {
				t.Run(probe.name, func(t *testing.T) {
					got := probeProviderRead(t, client, rust.url, probe)
					// Near misses must stay outside the provider routes; each server
					// formats its generic 404 independently.
					if probe.status != 404 && got != want[i] {
						t.Fatalf("Rust response = %+v; Go response = %+v", got, want[i])
					}
				})
			}
			if profile == "stored" {
				body := probeProviderRead(t, client, rust.url, probes[0]).body
				for _, value := range []string{`"keyHint":"αβγδ••••wxyz"`, `"keyHint":"••••••••"`, `"status":"oauth"`} {
					if !strings.Contains(body, value) {
						t.Fatalf("missing projected credential: %s", value)
					}
				}
				for _, value := range []string{"never-expose", "stale-status", "stale-hint", "short-key", "expired-oauth-token"} {
					if strings.Contains(body, value) {
						t.Fatalf("provider list leaked %q", value)
					}
				}
			} else if want[0].body != "[]\n" {
				t.Fatalf("empty list = %q; expected []", want[0].body)
			}
			rust.stop(t)
			if after, err := os.ReadFile(file); err != nil || !bytes.Equal(before, after) {
				t.Fatalf("reading providers changed settings: %v", err)
			}
		})
	}
}

func providerReaders(t *testing.T, data string) (app, peer string) {
	t.Helper()
	ctx := t.Context()
	pairs, err := device.Open(ctx, data, "localhost")
	if err != nil {
		t.Fatal(err)
	}
	defer pairs.Close()
	app, err = pairs.IssueAppToken(ctx, "Provider reader")
	if err != nil {
		t.Fatal(err)
	}
	invite, err := pairs.IssueGrant(ctx, device.Grant{Name: "Provider peer", Role: device.RolePeer})
	if err != nil {
		t.Fatal(err)
	}
	peer = device.NewToken()
	if err := pairs.RedeemInvite(ctx, invite, peer); err != nil {
		t.Fatal(err)
	}
	return app, peer
}

type providerReadProbe struct {
	name, method, path, token, header string
	status                            int
}

type providerReadReply struct {
	body, content, cache, nosniff, length, transfer string
}

func probeProviderRead(t *testing.T, client *http.Client, base string, probe providerReadProbe) providerReadReply {
	t.Helper()
	req, err := http.NewRequestWithContext(t.Context(), probe.method, base+probe.path, nil)
	if err != nil {
		t.Fatal(err)
	}
	if probe.token != "" {
		req.Header.Set("Authorization", "Bearer "+probe.token)
	}
	if probe.header != "" {
		req.Header.Set(probe.header, "https://provider-read.invalid")
	}
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal(err)
	}
	if resp.StatusCode != probe.status || probe.method == "HEAD" && len(body) != 0 {
		t.Fatalf("%s: HTTP %d = %q; expected HTTP %d", probe.name, resp.StatusCode, body, probe.status)
	}
	return providerReadReply{body: string(body), content: resp.Header.Get("Content-Type"),
		cache: resp.Header.Get("Cache-Control"), nosniff: resp.Header.Get("X-Content-Type-Options"),
		length: resp.Header.Get("Content-Length"), transfer: strings.Join(resp.TransferEncoding, ",")}
}

func seedProviderReads(t *testing.T, data string) {
	t.Helper()
	chain := providers.NewKeychain(filepath.Join(data, "provider-keys"))
	for id, value := range map[string]string{
		"raw": "αβγδ-never-expose-wxyz", "short": "short-key",
		"login#auth": "1234567890abcdef:2", "login#auth.1234567890abcdef.0": `{"type":"oauth",`,
		"login#auth.1234567890abcdef.1": `"access":"expired-oauth-token","expires":-1}`,
		"incomplete#auth":               "1234567890abcdef:1", "incomplete": "never-expose-incomplete-fallback",
	} {
		if err := chain.Set(id, value); err != nil {
			t.Fatal(err)
		}
	}
	const document = `{
		"settings":{"revision":12,"appearance":"dark","liveProvider":"gemini","liveModel":"gemini-3.8-live",
			"liveVoice":"Aoede","voicePrompt":"Disposable voice prompt."},
		"providers":[
			{"id":"local","name":"Café <local>","type":"custom","order":4,"enabled":true,
				"baseURL":"http://127.0.0.1:1/v1","headers":{"X-Team":"A&B"},"sessionHeader":"X-Session",
				"key":"never-expose-unknown-field",
				"connections":[{"id":"raw","name":"First","enabled":false},{"id":"short","enabled":true},
					{"id":"incomplete","status":"stale-status","keyHint":"stale-hint"}],
				"models":[{"id":"local", "tags":[],"enabled":true,"contextWindow":4096},
					{"id":"custom-levels", "reasoning":["off","xhigh"]}]},
			{"id":"first","type":"openai","order":-1,"connections":[{"id":"login","enabled":true}],
				"models":[{"id":"gpt-5.2","reasoning":["stale-level"]},{"id":"unknown","reasoning":["high"]}]},
			{"id":"tie","type":"gemini","order":4,"connections":[{"id":"missing","status":"stale-status","keyHint":"stale-hint"}]}
		]
	}`
	if err := os.WriteFile(filepath.Join(data, "settings.json"), []byte(document), 0600); err != nil {
		t.Fatal(err)
	}
}
