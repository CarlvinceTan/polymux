//go:build linux

package evals

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

const (
	registryID    = "registry-test"
	registryKey   = "disposable-registry-test-key"
	registryFirst = "Registry first question."
	registryReply = "Registry first answer."
	registryNext  = "Registry next question after restart."
	registryDone  = "Registry post-restart answer."
	sessionHeader = "X-Registry-Conversation"
)

// Run on Linux with the three binary variables set. From this directory, select
// the serve harness files explicitly because other Unix evals use Darwin-only helpers:
//
//	go test -tags sqlite_fts5 $(go list -f '{{join .GoFiles " "}}') scenarios_test.go rust_serve_test.go rust_serve_turn_test.go rust_serve_registry_test.go -run '^TestRustServeRegistryModel$' -v
func TestRustServeRegistryModel(t *testing.T) {
	goBin, rustBin, worker := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if goBin == "" || rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_GO_SERVER, POLYMUX_RUST_SERVER, and POLYMUX_OCTET_HOST")
	}
	rust := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet", flags: []string{
		"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID,
	}}
	pig := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG", flags: []string{
		"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0",
	}}
	type observation struct {
		header, session string
	}
	type turnContext struct {
		role, text string
	}
	var reference [][]turnContext
	for _, bin := range []serveBinary{pig, rust} {
		if !t.Run(bin.runtime, func(t *testing.T) {
			emulator := &Emulator{model: evalModel, key: registryKey, steps: []Step{
				Fixed(nil, TextReply(registryReply)), Fixed(nil, TextReply(registryDone)),
			}}
			observed := make(chan observation, 2)
			provider := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				select {
				case observed <- observation{r.Header.Get("X-Registry-Tag"), r.Header.Get(sessionHeader)}:
				default:
				}
				emulator.serve(w, r)
			}))
			t.Cleanup(provider.Close)
			home := t.TempDir()
			data := filepath.Join(home, "data")
			seedRegistryAgent(t, data, provider.URL+"/v1/", "off", "custom")
			db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=500")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			client := &http.Client{Timeout: 10 * time.Second}
			defer client.CloseIdleConnections()
			var contexts [][]turnContext
			var savedSession string
			for i, turn := range []struct{ id, question, reply string }{
				{"registry-first", registryFirst, registryReply},
				{"registry-next", registryNext, registryDone},
			} {
				process := startServe(t, bin, home, data)
				body, _ := json.Marshal(contract.SendRequest{ID: turn.id, Text: turn.question})
				serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages",
					serveOwner(t, data), string(body), 202).Body.Close()
				got := awaitServeTurn(t, db, turn.id, "completed", "done")
				if got.reply != "done" || got.text != turn.reply {
					t.Fatalf("durable reply = %+v, want %q", got, turn.reply)
				}
				reqs := emulator.Requests()
				if len(reqs) != i+1 || len(observed) != 1 {
					t.Fatalf("unexpected provider calls: %d, headers captured: %d", len(reqs), len(observed))
				}
				var path string
				if err := db.QueryRowContext(t.Context(), "SELECT path FROM sessions WHERE agent_id=?", agentID).Scan(&path); err != nil {
					t.Fatal(err)
				}
				id, durable := strings.CutPrefix(path, "durable:")
				if durable {
					id = registryPigSession(t, data, id)
				} else {
					file, octet := strings.CutPrefix(path, "octet:")
					if !octet {
						t.Fatalf("unexpected session path %q", path)
					}
					id = strings.TrimSuffix(filepath.Base(file), ".jsonl")
				}
				actual := <-observed
				wantHeader := fmt.Sprintf("polymux-%x", sha256.Sum256([]byte(id)))
				if actual.header != "from-go-registry" || actual.session != wantHeader {
					t.Fatalf("registry headers = %+v; want tag from-go-registry and hash of the conversation ID", actual)
				}
				if i == 0 {
					savedSession = path
				} else if path != savedSession {
					t.Fatal("restart used a different conversation")
				}
				var messages []turnContext
				last := reqs[i]
				for _, msg := range last.Messages {
					text := contentText(msg.Content)
					// Go wraps human input in its product prompt. Compare the
					// actual conversation turns in the order the endpoint saw them.
					for _, marker := range []string{registryFirst, registryReply, registryNext} {
						if strings.Contains(text, marker) {
							messages = append(messages, turnContext{msg.Role, marker})
						}
					}
				}
				contexts = append(contexts, messages)
				process.stop(t)
			}
			if err := emulator.Done(); err != nil {
				t.Fatal(err)
			}
			want := [][]turnContext{
				{{"user", registryFirst}},
				{{"user", registryFirst}, {"assistant", registryReply}, {"user", registryNext}},
			}
			if !reflect.DeepEqual(contexts, want) {
				t.Fatalf("provider conversation context = %+v, want %+v", contexts, want)
			}
			if bin.runtime == "PiG" {
				reference = contexts
			} else if !reflect.DeepEqual(contexts, reference) {
				t.Fatalf("provider context differed from Go: %+v versus %+v", contexts, reference)
			}
			t.Log("both turns used the pinned model, scoped Bearer key and registry header; restart reused its session header and previous exchange")
		}) {
			return
		}
	}
	t.Run("unsupported registry input", func(t *testing.T) {
		for _, test := range []struct {
			name, fallback, kind, want string
			alter                      func(t *testing.T, data string)
		}{
			{name: "auto fallback", fallback: "auto", kind: "custom", want: "reasoning and fallback off"},
			{name: "builtin auth", fallback: "off", kind: "deepseek", want: "custom OpenAI-compatible provider"},
			{name: "structured credential with a raw key present", fallback: "off", kind: "custom", want: "does not support structured provider credentials", alter: func(t *testing.T, data string) {
				keys := providers.NewKeychain(filepath.Join(data, "provider-keys"))
				if err := keys.Set(registryID+"#auth", "0123456789abcdef:1"); err != nil {
					t.Fatal(err)
				}
			}},
			{name: "missing scoped key", fallback: "off", kind: "custom", want: "requires a scoped provider API key", alter: func(t *testing.T, data string) {
				keys := providers.NewKeychain(filepath.Join(data, "provider-keys"))
				if err := keys.Delete(registryID); err != nil {
					t.Fatal(err)
				}
			}},
		} {
			t.Run(test.name, func(t *testing.T) {
				home := t.TempDir()
				data := filepath.Join(home, "data")
				seedRegistryAgent(t, data, "http://127.0.0.1:1/v1", test.fallback, test.kind)
				if test.alter != nil {
					test.alter(t, data)
				}
				ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
				defer cancel()
				out, err := rust.command(ctx, home, data).CombinedOutput()
				if err == nil || !strings.Contains(string(out), test.want) || strings.Contains(string(out), registryKey) {
					t.Fatalf("startup should refuse %q without logging secrets: %v\n%s", test.want, err, out)
				}
			})
		}
	})
}

func registryPigSession(t *testing.T, data, conversation string) string {
	t.Helper()
	db, err := sql.Open("sqlite3", filepath.Join(data, "durable.db")+"?mode=ro&_busy_timeout=500")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	var id string
	if err := db.QueryRowContext(t.Context(), `
		SELECT json_extract(r.content, '$.sessionId')
		FROM documents d JOIN document_revisions r ON d.id=r.document_id
		WHERE d.kind=json_quote('pi.provider') AND d.scope_kind='conversation' AND d.owner_id=? AND r.kind='base'
		ORDER BY r.seq DESC LIMIT 1`, conversation).Scan(&id); err != nil {
		t.Fatal(err)
	}
	return id
}

// The Unix serve harness uses this helper, which normally comes from a Darwin-only eval.
func absoluteOctetPath(t *testing.T, file string) string {
	t.Helper()
	abs, err := filepath.Abs(file)
	if err != nil {
		t.Fatal(err)
	}
	real, err := filepath.EvalSymlinks(abs)
	if err != nil {
		t.Fatal(err)
	}
	return real
}

func seedRegistryAgent(t *testing.T, data, url, fallback, kind string) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	agent := contract.Agent{
		ID: agentID, Name: "Registry probe", Model: evalModel, Provider: registryID, Reasoning: "off",
		Fallback: &contract.AgentFallback{Mode: fallback},
	}
	body, err := json.Marshal(agentruntime.Definition{Agent: agent, Tools: []string{}})
	if err != nil {
		t.Fatal(err)
	}
	if err := db.SaveDefinition(t.Context(), agent, body); err != nil {
		t.Fatal(err)
	}
	prefs, err := settings.Open(filepath.Join(data, "settings.json"))
	if err != nil {
		t.Fatal(err)
	}
	reg := providers.Registry{Settings: prefs, Secrets: providers.NewKeychain(filepath.Join(data, "provider-keys"))}
	if err := reg.Save([]providers.Provider{{
		ID: registryID, Name: "Registry probe", Type: kind, Enabled: true, BaseURL: url,
		Headers: map[string]string{"X-Registry-Tag": "from-go-registry"}, SessionHeader: sessionHeader,
		Connections: []contract.ProviderConnection{{ID: registryID, Enabled: true}},
		Models: []providers.Model{
			{ID: evalModel, Tags: []string{"text"}, Enabled: true, ContextWindow: 32768},
			{ID: "different-default-model", Tags: []string{"text"}, Enabled: true},
		},
	}}); err != nil {
		t.Fatal(err)
	}
	providerID, defaultModel := registryID, "different-default-model"
	if _, err := prefs.Update(contract.SettingsPatch{DefaultProvider: &providerID, DefaultModel: &defaultModel}); err != nil {
		t.Fatal(err)
	}
	if err := reg.SetKey(registryID, registryKey); err != nil {
		t.Fatal(err)
	}
}
