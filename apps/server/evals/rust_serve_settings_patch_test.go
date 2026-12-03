//go:build unix

package evals

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
)

func TestRustServeSettingsPatch(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER and POLYMUX_OCTET_HOST")
	}
	legacy := serveBinary{
		file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"},
	}
	octet := serveBinary{
		file: absoluteOctetPath(t, rustBin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID},
		env:   []string{"POLYMUX_MODEL_URL=http://127.0.0.1:1/v1", "POLYMUX_MODEL_KEY=" + evalKey},
	}
	bootstrap := serveBinary{file: octet.file, runtime: "bootstrap", flags: []string{"--bootstrap-only"}}
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	auth := makeAuthSeed(t)

	profile := func(t *testing.T) (home, data, file string) {
		t.Helper()
		home = t.TempDir()
		data = filepath.Join(home, "data")
		file = filepath.Join(data, "settings.json")
		if err := os.MkdirAll(filepath.Join(data, "devices"), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(data, "devices", "pairing.db"), auth.db, 0600); err != nil {
			t.Fatal(err)
		}
		// Use a current provider record so the Go registry has no legacy
		// connection migration to perform during startup.
		const saved = `{"capabilities":{"text":{"choice":{"provider":"local","model":"openai\/enabled","model":"enabled"},"fallback":true}},
			"providers":[{"id":"local","type":"openai-compatible","name":"Fixture","enabled":true,
				"connections":[{"id":"local","enabled":true}],
				"models":[{"id":"enabled","enabled":true,"tags":["text"]},{"id":"image","enabled":true,"tags":["image-gen"]}]}],
			"settings":{"revision":12,"appearance":"dark","liveProvider":"gemini","liveModel":"gemini-3.8-live",
				"liveVoice":"Aoede","voicePrompt":"Fixture prompt","speechKeys":["openai"]}}`
		if err := os.WriteFile(file, []byte(saved), 0600); err != nil {
			t.Fatal(err)
		}
		seedServeAgent(t, data)
		return home, data, file
	}

	type probe struct {
		name, body, header, token string
		status                    int
		code                      string
	}
	tests := []probe{
		{name: "owner patch", body: `{"appearance":"light","switcherBadges":false,"voicePrompt":"Café <amis> & co"}`, status: 200},
		{name: "paired app overrides", body: `{"liveProvider":"openai","voiceLanguage":" fr ","updateMode":"manual","updateChannel":"stable"}`, header: "If-Match", token: auth.valid, status: 200},
		{name: "native restriction origin", body: `{"appearance":"system"}`, header: "Origin", status: 403, code: "native_only"},
		{name: "native restriction fetch site", body: `{"appearance":"system"}`, header: "Sec-Fetch-Site", status: 403, code: "native_only"},
		{name: "missing authorization", token: "-", status: 401},
		{name: "unknown token", token: auth.unknown, status: 401},
		{name: "revoked app", token: auth.revoked, status: 401},
		{name: "peer", token: auth.peer, status: 403},
		{name: "no optimistic revision field", body: `{"revision":12}`, status: 400, code: "invalid_request"},
		{name: "invalid appearance", body: `{"appearance":"sepia"}`, status: 400, code: "invalid_settings"},
		{name: "invalid provider voice", body: `{"liveVoice":"Aoede"}`, status: 400, code: "invalid_settings"},
		{name: "provider model lacks text", body: `{"defaultProvider":"local","defaultModel":"image"}`, status: 400, code: "invalid_settings"},
		{name: "empty request", status: 400, code: "invalid_request"},
		{name: "wrong type before duplicate", body: `{"appearance":true,"appearance":"dark"}`, status: 400, code: "invalid_request"},
		{name: "array instead of object", body: `[]`, status: 400, code: "invalid_request"},
		{name: "unknown nested", body: `{"imageOrder":{"mode":"auto","models":[{"provider":"local","model":"image","other":true}]}}`, status: 400, code: "invalid_request"},
		{name: "trailing object", body: `{} {}`, status: 400, code: "invalid_request"},
		{name: "trailing after null", body: `nullx`, status: 400, code: "invalid_request"},
		{name: "oversized object", body: `{"voicePrompt":"` + strings.Repeat("x", 1<<20) + `"}`, status: 400, code: "invalid_request"},
		{name: "oversized whitespace after object", body: `{}` + strings.Repeat(" ", 1<<20), status: 400, code: "invalid_request"},
		{name: "enabled default", body: `{"defaultProvider":" local ","defaultModel":" enabled ","defaultReasoning":"high"}`, status: 200},
		{name: "nested merge", body: `{"IMAGEORDER":{"MODE":"custom"},"imageOrder":{"mode":null,"MODELS":[{"Provider":"local","MODEL":"image","model":null}]},"liveFallback":{"mode":"auto"}}`, status: 200},
		{name: "repeated models merge", body: `{"imageOrder":{"mode":"custom","models":[{"provider":"local","model":"image"}],"models":[{"model":"image2"}]}}`, status: 200},
		{name: "null patch fields", body: `{"imageOrder":null,"liveFallback":null,"switcherBadges":null}`, status: 200},
		{name: "case folding and repeated fields", body: `{"Appearance":"dark","APPEARANCE":null,"appearance":"system","\u017fwitcherBadges":true}`, status: 200},
		{name: "malformed unicode replaces invalid bytes", body: `{"voicePrompt":"` + "\xe2\x82" + ` \uD800 \uDC00 \uD83D\uDE03 \\uD800"}`, status: 200},
		{name: "null patch", body: `null`, status: 200},
		{name: "empty object still increments", body: `{}`, status: 200},
	}

	type result struct {
		reply settingsReply
		file  []byte
	}
	want := make([]result, len(tests))
	var final result
	for _, bin := range []serveBinary{legacy, octet} {
		t.Run(bin.runtime, func(t *testing.T) {
			home, data, file := profile(t)
			process := startServe(t, bin, home, data)
			owner := serveOwner(t, data)
			read := func() settingsReply {
				t.Helper()
				return readSettings(t, client, process.url, settingsProbe{method: "GET", token: owner, status: 200})
			}
			current := read() // Warm the settings cache before the first write.
			revision := int64(12)
			for i, p := range tests {
				t.Run(p.name, func(t *testing.T) {
					before := settingsFile(t, file)
					token := p.token
					if token == "" {
						token = owner
					} else if token == "-" {
						token = ""
					}
					got, _ := patchSettings(t, client, process.url, token, p.body, p.header, p.status, p.code)
					saved := settingsFile(t, file)
					if p.status == 200 {
						revision++
						var v contract.Settings
						if err := json.Unmarshal([]byte(got.body), &v); err != nil || v.Revision != revision || got.cache != "no-store" {
							t.Fatalf("accepted patch: revision=%d, want %d, cache=%q (%v)", v.Revision, revision, got.cache, err)
						}
						current = got
					} else if !bytes.Equal(saved, before) {
						t.Fatal("rejected patch changed persisted bytes")
					}
					if next := read(); next != current {
						t.Fatalf("GET after PATCH: %+v, want %+v", next, current)
					}
					if bin.runtime == legacy.runtime {
						want[i] = result{got, saved}
					} else if got != want[i].reply || !bytes.Equal(saved, want[i].file) {
						t.Fatalf("HTTP or persisted bytes differ:\nRust %+v\nGo   %+v\nRust disk %s\nGo disk %s", got, want[i].reply, saved, want[i].file)
					}
				})
			}
			t.Run("failed save", func(t *testing.T) {
				backup := file + ".held"
				if err := os.Rename(file, backup); err != nil {
					t.Fatal(err)
				}
				if err := os.Mkdir(file, 0700); err != nil {
					t.Fatal(err)
				}
				got, _ := patchSettings(t, client, process.url, owner, `{"appearance":"dark"}`, "", 500, "server")
				if got.cache != "no-store" || read() != current {
					t.Fatal("save error published a new revision")
				}
				if err := os.Remove(file); err != nil {
					t.Fatal(err)
				}
				if err := os.Rename(backup, file); err != nil {
					t.Fatal(err)
				}
			})
			t.Run("concurrent patches", func(t *testing.T) {
				t.Run("appearance", func(t *testing.T) {
					t.Parallel()
					patchSettings(t, client, process.url, owner, `{"appearance":"dark"}`, "If-Match", 200, "")
				})
				t.Run("voice language", func(t *testing.T) {
					t.Parallel()
					patchSettings(t, client, process.url, owner, `{"voiceLanguage":"en"}`, "If-Match", 200, "")
				})
			})
			current = read()
			var merged contract.Settings
			if err := json.Unmarshal([]byte(current.body), &merged); err != nil || merged.Revision != revision+2 ||
				merged.Appearance != "dark" || merged.VoiceLanguage != "en" {
				t.Fatalf("concurrent patches lost a write: %+v (%v)", merged, err)
			}
			saved := settingsFile(t, file)
			if bin.runtime == legacy.runtime {
				final = result{current, saved}
			} else if current != final.reply || !bytes.Equal(saved, final.file) {
				t.Fatal("Go and Rust disagree after concurrent patches")
			}
			process.stop(t)
			// Each implementation must read the other one's persisted updates.
			other := map[string]serveBinary{legacy.runtime: octet, octet.runtime: legacy}[bin.runtime]
			process = startServe(t, other, home, data)
			if got := read(); got != current {
				t.Fatalf("%s restart changed settings: %+v, want %+v", other.runtime, got, current)
			}
			process.stop(t)
		})
	}

	t.Run("admission", func(t *testing.T) {
		for _, bin := range []serveBinary{legacy, octet, bootstrap} {
			t.Run(bin.runtime, func(t *testing.T) {
				home, data, file := profile(t)
				process := startServe(t, bin, home, data)
				owner := serveOwner(t, data)
				before := settingsFile(t, file)
				if bin.runtime == bootstrap.runtime {
					patchSettings(t, client, process.url, owner, `{}`, "", 503, "bootstrap_only")
				} else {
					control := func(action string) {
						resp := serveRequest(t, client, "POST", process.url+"/maintenance", owner, `{"id":"disposable-settings-seal","action":"`+action+`"}`, 200)
						resp.Body.Close()
					}
					control("begin")
					patchSettings(t, client, process.url, owner, `{"appearance":"light"}`, "", 200, "")
					before = settingsFile(t, file)
					control("seal")
					_, retry := patchSettings(t, client, process.url, owner, `{}`, "", 503, "updating")
					if retry != "2" {
						t.Fatalf("sealed PATCH Retry-After = %q, want 2", retry)
					}
					patchSettings(t, client, process.url, "", `{}`, "", 401, "")
				}
				if got := settingsFile(t, file); !bytes.Equal(got, before) {
					t.Fatal("write outside admission changed persisted bytes")
				}
				process.stop(t)
			})
		}
	})

	t.Run("pairing transport", func(t *testing.T) {
		for _, bin := range []serveBinary{legacy, octet} {
			t.Run(bin.runtime, func(t *testing.T) {
				home, data, file := profile(t)
				process := startServe(t, bin, home, data)
				owner := serveOwner(t, data)
				const body = `{"transport":"iroh","appearance":"system"}`
				if bin.runtime == legacy.runtime {
					got, _ := patchSettings(t, client, process.url, owner, body, "", 200, "")
					var v contract.Settings
					if err := json.Unmarshal([]byte(got.body), &v); err != nil || v.Transport != "iroh" {
						t.Fatalf("Go did not accept pairing transport: %+v (%v)", v, err)
					}
				} else {
					before := settingsFile(t, file)
					patchSettings(t, client, process.url, owner, body, "", 422, "unsupported_settings")
					if got := settingsFile(t, file); !bytes.Equal(got, before) {
						t.Fatal("unsupported transport update changed persisted bytes")
					}
					got, _ := patchSettings(t, client, process.url, owner, `{"appearance":"light"}`, "", 200, "")
					var v contract.Settings
					if err := json.Unmarshal([]byte(got.body), &v); err != nil || v.Appearance != "light" || v.Transport == "iroh" {
						t.Fatalf("independent edit did not save after transport refusal: %+v (%v)", v, err)
					}
				}
				process.stop(t)
			})
		}
	})
}

func settingsFile(t *testing.T, file string) []byte {
	t.Helper()
	p, err := os.ReadFile(file)
	if err != nil {
		t.Fatal(err)
	}
	info, err := os.Stat(file)
	if err != nil || info.Mode().Perm() != 0600 {
		t.Fatalf("settings file was not private: %v (%v)", info, err)
	}
	return p
}

func patchSettings(t *testing.T, client *http.Client, base, token, body, header string, status int, code string) (settingsReply, string) {
	t.Helper()
	req, err := http.NewRequestWithContext(t.Context(), "PATCH", base+"/sett%69ngs?unused=1", strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	if header != "" {
		req.Header.Set(header, "stale")
	}
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	raw, err := io.ReadAll(resp.Body)
	if err != nil || resp.StatusCode != status {
		t.Fatalf("PATCH status=%d, want %d, body=%s (%v)", resp.StatusCode, status, raw, err)
	}
	if code != "" {
		var problem contract.Error
		if err := json.Unmarshal(raw, &problem); err != nil || problem.Code != code {
			t.Fatalf("PATCH error=%s, want code %q (%v)", raw, code, err)
		}
	}
	return settingsReply{
		body: string(raw), content: resp.Header.Get("Content-Type"), cache: resp.Header.Get("Cache-Control"),
		options: resp.Header.Get("X-Content-Type-Options"), length: resp.ContentLength,
	}, resp.Header.Get("Retry-After")
}
