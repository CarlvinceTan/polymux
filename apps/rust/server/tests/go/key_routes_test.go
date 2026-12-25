package runtime

// Records the routes of PiG's built-in providers that take only an API key, as oauth_requests_test.go does for the
// signed-in ones, so the Rust server can chat through them (apps/rust/server/tests/key-*.json).
// Set POLYMUX_OAUTH_GOLDEN=1 to rewrite those files.

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/MichaelKinsy/PiG/ai"
)

// keyAPIs are the wire APIs the Rust worker speaks for a stored key.
var keyAPIs = []ai.API{ai.APIOpenAICompletions, ai.APIOpenAIResponses, ai.APIAnthropicMessages}

// keyKinds are PiG's chat providers with no sign-in of their own, sorted.
func keyKinds() []string {
	var out []string
	for _, p := range ai.BuiltinProviders() {
		if p.Auth.OAuth == nil && p.Auth.APIKey != nil && len(keyRoutes(p.ID)) > 0 {
			out = append(out, p.ID)
		}
	}
	slices.Sort(out)
	return out
}

// keyRoutes are a provider's models on a wire the worker speaks at a fixed endpoint.
func keyRoutes(kind string) []*ai.Model {
	provider := builtinProvider(kind)
	if provider == nil {
		return nil
	}
	all, _ := provider.GetModels()
	var out []*ai.Model
	for _, m := range all {
		base := m.ProviderMeta.BaseURL
		if slices.Contains(keyAPIs, m.ProviderMeta.API) && strings.HasPrefix(base, "https://") && !strings.ContainsAny(base, "{}<>") {
			out = append(out, m)
		}
	}
	return out
}

func recordKeyRequests(t *testing.T) []oauthRequest {
	var out []oauthRequest
	for _, kind := range keyKinds() {
		builtin := *builtinProvider(kind)
		seen := map[string]bool{}
		for _, candidate := range keyRoutes(kind) {
			var thinkingFormat, effort any
			if compat := candidate.ProviderMeta.Compat; compat != nil {
				thinkingFormat, effort = compat.ThinkingFormat, compat.SupportsReasoningEffort
			}
			route, _ := json.Marshal([]any{candidate.ProviderMeta.API, candidate.ProviderMeta.BaseURL, candidate.ProviderMeta.Headers, thinkingFormat, effort, candidate.Capabilities.SupportsImages})
			if seen[string(route)] {
				continue
			}
			seen[string(route)] = true
			credential := ai.Credential{Type: ai.CredentialAPIKey, Key: "key-" + kind}
			for _, turn := range oauthScenarios {
				level := ai.ThinkingLevel("")
				if turn == "thinking" {
					level = ai.ClampThinkingLevel(candidate, ai.ThinkingMedium).ReasoningOption()
					if level == "" {
						continue
					}
				}
				if turn == "image" && !candidate.Capabilities.SupportsImages {
					continue
				}
				out = append(out, recordKeyRequest(t, kind, builtin, candidate, "key", credential, turn, level))
			}
		}
	}
	return out
}

func keyModels() map[string]map[string][]any {
	out := map[string]map[string][]any{}
	for _, kind := range keyKinds() {
		models := map[string][]any{}
		for _, m := range keyRoutes(kind) {
			models[m.ID] = modelRow(m)
		}
		out[kind] = models
	}
	return out
}

// modelRow is the wire API, the base URL, the model's own headers (or null) and what it can do.
func modelRow(m *ai.Model) []any {
	var headers any
	if len(m.ProviderMeta.Headers) > 0 {
		headers = m.ProviderMeta.Headers
	}
	levels := []string{}
	for _, level := range ai.GetSupportedThinkingLevels(m) {
		levels = append(levels, string(level))
	}
	facts := map[string]any{"window": m.Capabilities.ContextWindow, "max": m.Capabilities.MaxOutputTokens, "image": m.Capabilities.SupportsImages, "reasoning": m.ProviderMeta.Reasoning, "levels": levels}
	if m.ProviderMeta.Compat != nil {
		facts["compat"] = m.ProviderMeta.Compat
	}
	if len(m.ThinkingLevelMap) > 0 {
		facts["map"] = m.ThinkingLevelMap
	}
	return []any{string(m.ProviderMeta.API), m.ProviderMeta.BaseURL, headers, facts}
}

func TestRecordKeyRoutes(t *testing.T) {
	dir := filepath.Join("..", "..", "apps", "rust", "server", "tests")
	for name, value := range map[string]any{"key-requests.json": recordKeyRequests(t), "key-models.json": keyModels()} {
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

func recordKeyRequest(t *testing.T, kind string, builtin ai.ModelsProvider, candidate *ai.Model, cred string, credential ai.Credential, turn string, level ai.ThinkingLevel) oauthRequest {
	api := candidate.ProviderMeta.API
	credentials := &testCredentials{Secrets: modelSecrets{}}
	if _, err := credentials.Modify(t.Context(), SettingsProvider("work"), func(*ai.Credential) (*ai.Credential, error) { return &credential, nil }); err != nil {
		t.Fatal(err)
	}
	registry := newBuiltinRegistry(ProviderSpec{ID: "work", Builtin: &builtin, Credentials: credentials, Models: []string{candidate.ID}})
	models := registry.runtime()
	defer models.Close()
	var got *http.Request
	var body []byte
	fetch := &http.Client{Transport: modelTransport(func(r *http.Request) (*http.Response, error) {
		got = r.Clone(t.Context())
		body, _ = io.ReadAll(r.Body)
		return &http.Response{StatusCode: 401, Header: http.Header{"Content-Type": {"application/json"}}, Body: io.NopCloser(strings.NewReader(`{"error":{"message":"fixture rejection"}}`))}, nil
	})}
	model := models.GetModel(SettingsProvider("work"), candidate.ID)
	request := ai.Context{SystemPrompt: "sys", Messages: oauthMessages(turn, string(api), candidate.ID, level), Tools: oauthTools(turn)}
	if turn == "system" {
		request.SystemPrompt = "You are Polymux.\n\nAnswer in one line; use \"quotes\" & <tags> freely."
	}
	system, tools := request.SystemPrompt, request.Tools
	// The durable harness hands every provider its instructions as a section of a leading system message, and its tools
	// as that message's additions, so the context estimate counts them.
	instructions := "<instructions>\n" + request.SystemPrompt + "\n</instructions>"
	// The durable conversation's id rides in the system message, where the context estimate counts it.
	conversation := "\npolymux-conversation-id:1"
	request.Messages = append([]ai.Message{ai.SystemMessage{Content: ai.SystemText(""), Sections: ai.OrderedSections{{Name: "instructions", Value: &instructions}, {Name: "conversation", Value: &conversation}}, ToolsAdded: request.Tools}}, request.Messages...)
	request.SystemPrompt, request.Tools = "", nil
	// The fallback layer gives every request the model's own output cap, held to the room the window leaves.
	options := ai.StreamOptions{Fetch: fetch, SessionID: "session-1", Thinking: level}
	if window := candidate.Capabilities.ContextWindow; window > 0 {
		tokens := ai.EstimateContextTokens(ai.NormalizeContext(request)).Tokens
		options.MaxTokens = candidate.Capabilities.MaxOutputTokens
		if options.MaxTokens <= 0 {
			options.MaxTokens = 4096
		}
		if remaining := window - tokens - 1024; options.MaxTokens > remaining {
			options.MaxTokens = remaining
		}
	}
	stream := models.StreamSimple(t.Context(), model, request, options)
	for range stream.Events(t.Context()) {
	}
	row := oauthRequest{Provider: kind, Model: candidate.ID, API: string(api), Cred: cred, Turn: turn, MaxTokens: options.MaxTokens, Thinking: string(level), System: system}
	row.Clock = oauthClock
	row.History, row.Prompt = oauthHistory(turn, candidate.ID)
	for _, tool := range tools {
		row.Tools = append(row.Tools, map[string]any{"name": tool.Name, "description": tool.Description, "parameters": tool.Parameters})
	}
	if got == nil {
		row.Refused = stream.Result().ErrorMessage
		return row
	}
	headers := map[string]string{}
	for name, values := range got.Header {
		headers[strings.ToLower(name)] = strings.Join(values, ",")
	}
	// The user agent names the machine; the version stays.
	if ua := headers["user-agent"]; strings.HasPrefix(ua, "pig/") {
		headers["user-agent"] = ua[:strings.Index(ua, " (")] + " (os)"
	}
	// The Rust server counts the conversation id in the estimate but does not send it, so the recorded body leaves it out.
	body = bytes.ReplaceAll(body, []byte(`\n\n\npolymux-conversation-id:1`), nil)
	row.Method, row.URL, row.Headers, row.Body = got.Method, got.URL.String(), headers, oauthWire(got.Header, body)
	return row
}

