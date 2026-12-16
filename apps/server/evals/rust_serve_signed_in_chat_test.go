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
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
	"github.com/CarlvinceTan/polymux/apps/server/internal/settings"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
	"github.com/MichaelKinsy/PiG/ai"
)

// TestRustServeSignedInChat runs a Rust turn for a bot pinned to a Kimi Code
// sign-in that expires inside PiG's five-minute margin. The turn must refresh
// the sign-in at the (loopback) Kimi Code host, send the refreshed token to the
// provider with PiG's Kimi request shape, and store the rotated credential.
// Kimi Code is the one provider whose OAuth host PiG lets a test move; the
// chat endpoint moves with POLYMUX_TEST_PROVIDER_URL, which a debug build of
// the Rust server accepts for a loopback HTTP address only. Go's request for
// the same sign-in is pinned by packages/runtime's recorded-request test.
const signedInID = "signed-in-probe"

func TestRustServeSignedInChat(t *testing.T) {
	rustBin, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER (a debug build) and POLYMUX_OCTET_HOST")
	}
	const (
		reply   = "Signed-in answer."
		refresh = "kimi-access-1"
	)
	emulator := &Emulator{model: "k3", key: refresh, steps: []Step{Fixed(nil, TextReply(reply))}}
	var mu sync.Mutex
	var refreshes []string
	var chat []http.Header
	fixture := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/api/oauth/token" {
			_ = r.ParseForm()
			mu.Lock()
			refreshes = append(refreshes, r.PostForm.Get("grant_type")+" "+r.PostForm.Get("refresh_token"))
			mu.Unlock()
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"access_token":"kimi-access-1","refresh_token":"kimi-refresh-1","expires_in":3600}`))
			return
		}
		mu.Lock()
		chat = append(chat, r.Header.Clone())
		mu.Unlock()
		// The stand-in has no /v1 prefix; the emulator serves the OpenAI one.
		r.URL.Path = "/v1" + r.URL.Path
		emulator.serve(w, r)
	}))
	t.Cleanup(fixture.Close)

	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedSignedInAgent(t, data)
	bin := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID},
		env:   []string{"KIMI_CODE_OAUTH_HOST=" + fixture.URL, "POLYMUX_TEST_PROVIDER_URL=" + fixture.URL}}
	process := startServe(t, bin, home, data)
	defer process.stop(t)
	db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=500")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	client := &http.Client{Timeout: 10 * time.Second}
	defer client.CloseIdleConnections()
	body, _ := json.Marshal(contract.SendRequest{ID: "signed-in-1", Text: "Hello there."})
	serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", serveOwner(t, data), string(body), 202).Body.Close()
	defer func() {
		if t.Failed() {
			mu.Lock()
			t.Logf("refreshes %v, provider requests %d, emulator failures %v", refreshes, len(chat), emulator.Failures())
			mu.Unlock()
			logs, _ := filepath.Glob(filepath.Join(home, "logs", "*"))
			for _, name := range logs {
				text, _ := os.ReadFile(name)
				t.Logf("%s:\n%s", name, text)
			}
		}
	}()
	got := awaitServeTurn(t, db, "signed-in-1", "completed", "done")
	if got.text != reply {
		t.Fatalf("reply = %+v, want %q", got, reply)
	}
	mu.Lock()
	defer mu.Unlock()
	if len(refreshes) != 1 || refreshes[0] != "refresh_token kimi-refresh-0" {
		t.Fatalf("refresh requests = %v, want one refresh of the stored sign-in", refreshes)
	}
	if len(chat) != 1 {
		t.Fatalf("%d provider requests, want 1", len(chat))
	}
	if got := chat[0].Get("Authorization"); got != "Bearer "+refresh {
		t.Fatalf("Authorization = %q, want the refreshed token", got)
	}
	if ua := chat[0].Get("User-Agent"); !strings.HasPrefix(ua, "pig/0.7.0+1.5.0 (") {
		t.Fatalf("User-Agent = %q, want PiG's", ua)
	}
	if err := emulator.Done(); err != nil {
		t.Fatal(err)
	}
	stored := storedCredential(t, filepath.Join(data, "provider-keys"), signedInID)
	if !strings.Contains(stored, "kimi-refresh-1") || !strings.Contains(stored, "kimi-access-1") {
		t.Fatalf("stored credential %s was not rotated", stored)
	}
}

// TestRustServeSignedInLongTurn runs a Rust turn that calls a tool and then
// answers, for a Kimi Code sign-in that stays inside PiG's five-minute margin.
// PiG resolves the sign-in at every stream call, so the second provider request
// must carry a token refreshed after the first: two refreshes, two tokens.
func TestRustServeSignedInLongTurn(t *testing.T) {
	rustBin, worker := os.Getenv("POLYMUX_RUST_SERVER"), os.Getenv("POLYMUX_OCTET_HOST")
	if rustBin == "" || worker == "" {
		t.Skip("set POLYMUX_RUST_SERVER (a debug build) and POLYMUX_OCTET_HOST")
	}
	emulator := &Emulator{model: "k3", steps: []Step{
		Fixed(nil, ToolReply("call_1", "read", map[string]any{"path": "no-such-file.txt"})),
		Fixed(nil, TextReply("Long turn answer.")),
	}}
	var mu sync.Mutex
	var refreshes []string
	var bearers []string
	fixture := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/api/oauth/token" {
			_ = r.ParseForm()
			mu.Lock()
			refreshes = append(refreshes, r.PostForm.Get("refresh_token"))
			n := len(refreshes)
			mu.Unlock()
			w.Header().Set("Content-Type", "application/json")
			// Two minutes left: inside the margin again at the next request.
			_, _ = fmt.Fprintf(w, `{"access_token":"kimi-access-%d","refresh_token":"kimi-refresh-%d","expires_in":120}`, n, n)
			return
		}
		mu.Lock()
		bearers = append(bearers, r.Header.Get("Authorization"))
		mu.Unlock()
		r.URL.Path = "/v1" + r.URL.Path
		emulator.key = strings.TrimPrefix(r.Header.Get("Authorization"), "Bearer ")
		emulator.serve(w, r)
	}))
	t.Cleanup(fixture.Close)

	home := absoluteOctetPath(t, t.TempDir())
	data := filepath.Join(home, "data")
	seedSignedInAgent(t, data)
	setAgentTools(t, data, []string{"read"})
	bin := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "Octet",
		flags: []string{"--octet-worker", absoluteOctetPath(t, worker), "--octet-agent", agentID},
		env:   []string{"KIMI_CODE_OAUTH_HOST=" + fixture.URL, "POLYMUX_TEST_PROVIDER_URL=" + fixture.URL}}
	process := startServe(t, bin, home, data)
	defer process.stop(t)
	db, err := sql.Open("sqlite3", filepath.Join(data, "polymux.db")+"?mode=ro&_busy_timeout=500")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	client := &http.Client{Timeout: 10 * time.Second}
	defer client.CloseIdleConnections()
	body, _ := json.Marshal(contract.SendRequest{ID: "long-1", Text: "Look something up."})
	serveRequest(t, client, "POST", process.url+"/threads/"+agentID+"/messages", serveOwner(t, data), string(body), 202).Body.Close()
	defer func() {
		if t.Failed() {
			mu.Lock()
			t.Logf("refreshes %v, bearers %v, emulator failures %v", refreshes, bearers, emulator.Failures())
			mu.Unlock()
			logs, _ := filepath.Glob(filepath.Join(home, "logs", "*"))
			for _, name := range logs {
				text, _ := os.ReadFile(name)
				t.Logf("%s:\n%s", name, text)
			}
		}
	}()
	awaitServeTurn(t, db, "long-1", "completed", "done")
	if err := emulator.Done(); err != nil {
		t.Fatal(err)
	}
	mu.Lock()
	defer mu.Unlock()
	if len(refreshes) != 2 || refreshes[0] != "kimi-refresh-0" || refreshes[1] != "kimi-refresh-1" {
		t.Fatalf("refresh requests = %v, want one per provider request, each of the latest sign-in", refreshes)
	}
	if len(bearers) != 2 || bearers[0] != "Bearer kimi-access-1" || bearers[1] != "Bearer kimi-access-2" {
		t.Fatalf("bearers = %v, want a freshly refreshed token on each request", bearers)
	}
}

// setAgentTools gives the seeded agent the named tools.
func setAgentTools(t *testing.T, data string, tools []string) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	agent := contract.Agent{
		ID: agentID, Name: "Signed-in probe", Model: "k3", Provider: signedInID, Reasoning: "off",
		Fallback: &contract.AgentFallback{Mode: "off"},
	}
	body, err := json.Marshal(agentruntime.Definition{Agent: agent, Tools: tools})
	if err != nil {
		t.Fatal(err)
	}
	if err := db.SaveDefinition(t.Context(), agent, body); err != nil {
		t.Fatal(err)
	}
}

func seedSignedInAgent(t *testing.T, data string) {
	t.Helper()
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	agent := contract.Agent{
		ID: agentID, Name: "Signed-in probe", Model: "k3", Provider: signedInID, Reasoning: "off",
		Fallback: &contract.AgentFallback{Mode: "off"},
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
		ID: signedInID, Name: "Kimi Code", Type: "kimi-coding", Enabled: true,
		Connections: []contract.ProviderConnection{{ID: signedInID, Enabled: true}},
		Models:      []providers.Model{{ID: "k3", Tags: []string{"text"}, Enabled: true, ContextWindow: 32768}},
	}}); err != nil {
		t.Fatal(err)
	}
	providerID, defaultModel := signedInID, "k3"
	if _, err := prefs.Update(contract.SettingsPatch{DefaultProvider: &providerID, DefaultModel: &defaultModel}); err != nil {
		t.Fatal(err)
	}
	// Signed in a minute from expiry: PiG refreshes anything within five minutes.
	if _, err := reg.Credentials().Modify(t.Context(), providers.Prefix+signedInID, func(*ai.Credential) (*ai.Credential, error) {
		return &ai.Credential{Type: ai.CredentialOAuth, Access: "kimi-access-0", Refresh: "kimi-refresh-0", Expires: time.Now().Add(time.Minute).UnixMilli()}, nil
	}); err != nil {
		t.Fatal(err)
	}
}
