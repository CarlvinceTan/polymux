package runtime

// Records the routes of PiG's built-in providers that take only an API key, as oauth_requests_test.go does for the
// signed-in ones, so the Rust server can chat through them (apps/rust/server/tests/key-*.json).
// Set POLYMUX_OAUTH_GOLDEN=1 to rewrite those files.

import (
	"encoding/json"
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
				out = append(out, recordOAuthRequest(t, kind, builtin, candidate, "key", credential, turn, level))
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
