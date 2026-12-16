//go:build unix

package evals

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
)

func TestRustServeSettings(t *testing.T) {
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER to locally built binaries")
	}
	legacy := serveBinary{
		file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
	}
	bootstrap := serveBinary{
		file: absoluteOctetPath(t, rustBin), runtime: "bootstrap", flags: []string{"--bootstrap-only"},
	}
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()

	t.Run("fresh defaults", func(t *testing.T) {
		var want settingsReply
		for _, bin := range []serveBinary{legacy, bootstrap} {
			home := t.TempDir()
			data := filepath.Join(home, "data")
			process := startServe(t, bin, home, data)
			owner := serveOwner(t, data)
			got := readSettings(t, client, process.url, settingsProbe{
				method: http.MethodGet, token: owner, status: http.StatusOK,
			})
			process.stop(t)
			info, err := os.Stat(filepath.Join(data, "settings.json"))
			if err != nil || info.Mode().Perm() != 0600 {
				t.Fatalf("%s did not create private settings: %v (%v)", bin.runtime, info, err)
			}
			if bin.runtime == legacy.runtime {
				want = got
			} else if got != want {
				t.Fatalf("fresh settings differ: Rust %+v, Go %+v", got, want)
			}
		}
	})

	t.Run("persisted settings", func(t *testing.T) {
		home := t.TempDir()
		data := filepath.Join(home, "data")
		if err := os.MkdirAll(filepath.Join(data, "devices"), 0700); err != nil {
			t.Fatal(err)
		}
		auth := makeAuthSeed(t)
		if err := os.WriteFile(filepath.Join(data, "devices", "pairing.db"), auth.db, 0600); err != nil {
			t.Fatal(err)
		}
		// The live model preferences predate fallback and update settings. The
		// persisted speechKeys list must be replaced by actual key availability.
		keyID := device.NewToken()
		file := filepath.Join(data, "settings.json")
		saved := fmt.Sprintf(`{
			"providers":[{"id":"voice","type":"openai","enabled":true,"connections":[
				{"id":"disabled-key","enabled":false},{"id":%q,"enabled":true}
			]}],
			"settings":{"revision":12,"appearance":"dark","liveProvider":"openai",
				"liveModel":"gpt-realtime","liveVoice":"marin","voiceLanguage":"fr",
				"voicePrompt":"Café <amis> & co","speechKeys":["gemini"],"switcherBadges":false}
		}`, keyID)
		if err := os.WriteFile(file, []byte(saved), 0644); err != nil {
			t.Fatal(err)
		}
		keys := []string{}
		if runtime.GOOS != "darwin" {
			// Exercise a stored key on the file backend without touching any login Keychain.
			chain := providers.NewKeychain(filepath.Join(data, "provider-keys"))
			if err := chain.Set(keyID, "disposable-voice-key"); err != nil {
				t.Fatal(err)
			}
			keys = append(keys, "openai")
		}
		goServer := startServe(t, legacy, home, data)
		owner := serveOwner(t, data)
		tests := []settingsProbe{
			{name: "owner", method: http.MethodGet, token: owner, status: 200},
			{name: "paired app with origin", method: http.MethodGet, token: auth.valid, status: 200, origin: true},
			{name: "head", method: http.MethodHead, token: auth.valid, status: 200},
			{name: "escaped path", method: http.MethodGet, path: "/sett%69ngs?unused=1", token: owner, status: 200},
			{name: "peer", method: http.MethodGet, token: auth.peer, status: 403},
			{name: "revoked app", method: http.MethodGet, token: auth.revoked, status: 401},
			{name: "unknown token", method: http.MethodGet, token: auth.unknown, status: 401},
			{name: "unauthenticated head", method: http.MethodHead, status: 401},
		}
		want := make([]settingsReply, len(tests))
		for i, probe := range tests {
			want[i] = readSettings(t, client, goServer.url, probe)
		}
		goServer.stop(t)
		if err := os.Chmod(file, 0644); err != nil {
			t.Fatal(err)
		}
		var v contract.Settings
		if err := json.Unmarshal([]byte(want[0].body), &v); err != nil {
			t.Fatal(err)
		}
		if v.Revision != 12 || v.VoicePrompt != "Café <amis> & co" || v.SwitcherBadges == nil ||
			*v.SwitcherBadges || v.LiveFallback.Mode != "auto" || v.UpdateMode != "automatic" ||
			!reflect.DeepEqual(v.SpeechKeys, keys) {
			t.Fatalf("unexpected persisted preferences: %+v", v)
		}
		binaries := []serveBinary{bootstrap}
		if worker := os.Getenv("POLYMUX_OCTET_HOST"); worker != "" {
			seedServeAgent(t, data)
			binaries = append(binaries, serveBinary{
				file: bootstrap.file, runtime: "Octet",
				flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID},
				env:   []string{"POLYMUX_MODEL_URL=http://127.0.0.1:1/v1", "POLYMUX_MODEL_KEY=" + evalKey},
			})
		}
		for _, bin := range binaries {
			t.Run(bin.runtime, func(t *testing.T) {
				rust := startServe(t, bin, home, data)
				for i, probe := range tests {
					t.Run(probe.name, func(t *testing.T) {
						if got := readSettings(t, client, rust.url, probe); got != want[i] {
							t.Fatalf("Rust %+v, Go %+v", got, want[i])
						}
					})
				}
				rust.stop(t)
			})
		}
		if raw, err := os.ReadFile(file); err != nil || !bytes.Equal(raw, []byte(saved)) {
			t.Fatalf("reading settings changed the persisted document: %v", err)
		}
		info, err := os.Stat(file)
		if err != nil || info.Mode().Perm() != 0600 {
			t.Fatalf("expected private settings after Rust startup: %v (%v)", info, err)
		}
	})

	t.Run("invalid settings block startup", func(t *testing.T) {
		for _, bin := range []serveBinary{legacy, bootstrap} {
			t.Run(bin.runtime, func(t *testing.T) {
				home := t.TempDir()
				if err := os.WriteFile(filepath.Join(home, "settings.json"), []byte(`{"settings":{}}`), 0600); err != nil {
					t.Fatal(err)
				}
				ctx, cancel := context.WithTimeout(t.Context(), 8*time.Second)
				defer cancel()
				out, err := bin.command(ctx, home, home).CombinedOutput()
				if err == nil || ctx.Err() != nil || !strings.Contains(string(out), "invalid settings") {
					t.Fatalf("expected startup to reject invalid settings: %v\n%s", err, out)
				}
			})
		}
	})
}

type settingsProbe struct {
	name, method, path, token string
	status                    int
	origin                    bool
}

type settingsReply struct {
	body, content, cache, options string
	length                        int64
}

func readSettings(t *testing.T, client *http.Client, base string, probe settingsProbe) settingsReply {
	t.Helper()
	if probe.path == "" {
		probe.path = "/settings"
	}
	req, err := http.NewRequestWithContext(t.Context(), probe.method, base+probe.path, nil)
	if err != nil {
		t.Fatal(err)
	}
	if probe.token != "" {
		req.Header.Set("Authorization", "Bearer "+probe.token)
	}
	if probe.origin {
		req.Header.Set("Origin", "https://settings.invalid")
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
	if resp.StatusCode != probe.status {
		t.Fatalf("%s: HTTP %d, want %d: %s", probe.name, resp.StatusCode, probe.status, body)
	}
	if probe.method == http.MethodHead && len(body) != 0 {
		t.Fatal("HEAD returned a body")
	}
	if resp.StatusCode == http.StatusOK && resp.Header.Get("Cache-Control") != "no-store" {
		t.Fatal("successful settings read omitted Cache-Control: no-store")
	}
	return settingsReply{
		body: string(body), content: resp.Header.Get("Content-Type"), cache: resp.Header.Get("Cache-Control"),
		options: resp.Header.Get("X-Content-Type-Options"), length: resp.ContentLength,
	}
}
