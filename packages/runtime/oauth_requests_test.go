package runtime

// Records the request PiG sends for a signed-in provider so the Rust server's
// per-provider request shaping can replay it (apps/rust/server/tests/oauth-requests.json).
// Set POLYMUX_OAUTH_GOLDEN=1 to rewrite that file.

import (
	"encoding/base64"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/MichaelKinsy/PiG/ai"
)

type oauthRequest struct {
	Provider string            `json:"provider"`
	Model    string            `json:"model"`
	API      string            `json:"api"`
	Turn     string            `json:"turn"`
	Method   string            `json:"method"`
	URL      string            `json:"url"`
	Headers  map[string]string `json:"headers"`
	Body     map[string]any    `json:"body"`
}

func oauthJWT(claims string) string {
	return "h." + base64.RawURLEncoding.EncodeToString([]byte(claims)) + ".s"
}

// oauthCases are the credentials the recorded sign-ins hold. The access token is the same string on both sides.
func oauthCases() []struct {
	kind       string
	credential ai.Credential
} {
	future := time.Now().Add(240 * time.Hour).UnixMilli()
	cred := func(access string) ai.Credential {
		return ai.Credential{Type: ai.CredentialOAuth, Access: access, Refresh: "refresh-token", Expires: future}
	}
	codexToken := oauthJWT(`{"https://api.openai.com/auth":{"chatgpt_account_id":"acct-123"}}`)
	chatgpt := cred("chatgpt-direct-token")
	chatgpt.AccountID = "acct-123"
	codex := cred(codexToken)
	codex.AccountID = "acct-123"
	copilot := cred("tid=1;exp=9999999999;proxy-ep=proxy.individual.githubcopilot.com;sku=x")
	return []struct {
		kind       string
		credential ai.Credential
	}{
		{"anthropic", cred("sk-ant-oat01-recorded")},
		{"openai-codex", codex},
		{"openai", chatgpt},
		{"github-copilot", copilot},
		{"xai", cred("xai-oauth-token")},
		{"meta", cred("meta-oauth-token")},
		{"kimi-coding", cred("kimi-oauth-token")},
		{"openrouter", cred("openrouter-oauth-token")},
	}
}

func recordOAuthRequests(t *testing.T) []oauthRequest {
	var out []oauthRequest
	for _, tc := range oauthCases() {
		builtin := *builtinProvider(tc.kind)
		all, err := builtin.GetModels()
		if err != nil || len(all) == 0 {
			t.Fatalf("%s: no models", tc.kind)
		}
		// One model per distinct route: wire API, base URL and model headers.
		seen := map[string]bool{}
		for _, candidate := range all {
			api := candidate.ProviderMeta.API
			route, _ := json.Marshal([]any{api, candidate.ProviderMeta.BaseURL, candidate.ProviderMeta.Headers})
			if seen[string(route)] {
				continue
			}
			seen[string(route)] = true
			for _, turn := range []string{"first", "tool"} {
				credentials := &testCredentials{Secrets: modelSecrets{}}
				cr := tc.credential
				if _, err := credentials.Modify(t.Context(), SettingsProvider("work"), func(*ai.Credential) (*ai.Credential, error) { return &cr, nil }); err != nil {
					t.Fatal(err)
				}
				registry := newBuiltinRegistry(ProviderSpec{ID: "work", Builtin: &builtin, Credentials: credentials, Models: []string{candidate.ID}})
				models := registry.runtime()
				var got *http.Request
				var body []byte
				fetch := &http.Client{Transport: modelTransport(func(r *http.Request) (*http.Response, error) {
					got = r.Clone(t.Context())
					body, _ = io.ReadAll(r.Body)
					return &http.Response{StatusCode: 401, Header: http.Header{"Content-Type": {"application/json"}}, Body: io.NopCloser(strings.NewReader(`{"error":{"message":"fixture rejection"}}`))}, nil
				})}
				model := models.GetModel(SettingsProvider("work"), candidate.ID)
				messages := []ai.Message{ai.UserMessage{Content: ai.UserText("hi")}}
				if turn == "tool" {
					messages = append(messages,
						&ai.AssistantMessage{Content: []ai.AssistantContentBlock{ai.ToolCall{ID: "call_1", Name: "lookup", Arguments: map[string]any{"q": "x"}}}, API: candidate.ProviderMeta.API, Provider: SettingsProvider("work"), Model: candidate.ID, StopReason: ai.StopReasonToolUse},
						ai.ToolResultMessage{ToolCallID: "call_1", ToolName: "lookup", Content: []ai.ToolResultMessageContent{ai.TextContent{Text: "done"}}},
					)
				}
				stream := models.StreamSimple(t.Context(), model, ai.Context{SystemPrompt: "sys", Messages: messages}, ai.StreamOptions{Fetch: fetch, SessionID: "session-1"})
				for range stream.Events(t.Context()) {
				}
				models.Close()
				if got == nil {
					t.Fatalf("%s/%s: no request: %+v", tc.kind, candidate.ID, stream.Result())
				}
				headers := map[string]string{}
				for name, values := range got.Header {
					headers[strings.ToLower(name)] = strings.Join(values, ",")
				}
				// The user agent names the machine; the version stays.
				if ua := headers["user-agent"]; strings.HasPrefix(ua, "pig/") {
					headers["user-agent"] = ua[:strings.Index(ua, " (")] + " (os)"
				}
				var decoded map[string]any
				_ = json.Unmarshal(body, &decoded)
				out = append(out, oauthRequest{Provider: tc.kind, Model: candidate.ID, API: string(api), Turn: turn, Method: got.Method, URL: got.URL.String(), Headers: headers, Body: decoded})
			}
		}
	}
	return out
}

// oauthModels lists, for every signed-in provider, the wire API and endpoint each model uses.
func oauthModels(t *testing.T) map[string]map[string][]any {
	out := map[string]map[string][]any{}
	for _, tc := range oauthCases() {
		all, err := builtinProvider(tc.kind).GetModels()
		if err != nil {
			t.Fatal(err)
		}
		models := map[string][]any{}
		for _, m := range all {
			row := []any{string(m.ProviderMeta.API), m.ProviderMeta.BaseURL}
			if len(m.ProviderMeta.Headers) > 0 {
				row = append(row, m.ProviderMeta.Headers)
			}
			models[m.ID] = row
		}
		out[tc.kind] = models
	}
	return out
}

func TestRecordOAuthRequests(t *testing.T) {
	dir := filepath.Join("..", "..", "apps", "rust", "server", "tests")
	for name, value := range map[string]any{"oauth-requests.json": recordOAuthRequests(t), "oauth-models.json": oauthModels(t)} {
		raw, err := json.MarshalIndent(value, "", " ")
		if err != nil {
			t.Fatal(err)
		}
		raw = append(raw, '\n')
		if os.Getenv("POLYMUX_OAUTH_GOLDEN") != "" {
			if err := os.WriteFile(filepath.Join(dir, name), raw, 0o644); err != nil {
				t.Fatal(err)
			}
			continue
		}
		want, err := os.ReadFile(filepath.Join(dir, name))
		if err != nil {
			t.Fatal(err)
		}
		if string(want) != string(raw) {
			t.Fatalf("%s is stale; run with POLYMUX_OAUTH_GOLDEN=1", name)
		}
	}
}
