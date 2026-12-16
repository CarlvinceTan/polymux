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
	"github.com/klauspost/compress/zstd"
)

type oauthRequest struct {
	Provider string `json:"provider"`
	Model    string `json:"model"`
	API      string `json:"api"`
	// Cred is the stored credential's kind: oauth or key.
	Cred string `json:"cred"`
	Turn string `json:"turn"`
	// MaxTokens and Thinking are what the fallback layer hands PiG for the turn.
	MaxTokens int               `json:"maxTokens,omitempty"`
	Thinking  string            `json:"thinking,omitempty"`
	Method    string            `json:"method,omitempty"`
	URL       string            `json:"url,omitempty"`
	Headers   map[string]string `json:"headers,omitempty"`
	Body      map[string]any    `json:"body,omitempty"`
	// The conversation the request carries, as the Rust server imports a PiG transcript: the settled history, then the
	// prompt that starts the turn.
	System  string           `json:"system,omitempty"`
	History []map[string]any `json:"history,omitempty"`
	Clock   string           `json:"clock"`
	Prompt  string           `json:"prompt"`
	Tools   []map[string]any `json:"tools,omitempty"`
	// Refused is PiG's error when it sent no request at all.
	Refused string `json:"refused,omitempty"`
}

func cmpOr(value, fallback string) string {
	if value == "" {
		return fallback
	}
	return value
}

// oauthPNG is a one-pixel PNG: the smallest image a request can carry.
const oauthPNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="

// oauthScenarios are the conversations recorded for every route: a first prompt, a settled tool round trip
// followed by a prompt, tool definitions, a historical image, a system prompt of its own and a reasoning level.
var oauthScenarios = []string{"first", "tool", "tools", "image", "system", "thinking"}

// oauthClock opens every user message, as Polymux's own turns do.
const oauthClock = "Current UTC time: 2026-01-01T00:00:00Z (Thursday)"

func oauthMessages(scenario, api string, id string, level ai.ThinkingLevel) []ai.Message {
	user := func(text string) ai.Message {
		return ai.UserMessage{Content: ai.UserContentBlocks{ai.TextContent{Text: oauthClock}, ai.TextContent{Text: text}}}
	}
	// PiG's own provider id is what a streamed assistant message carries (the model runtime swaps it in), and the agent loop
	// stamps the thinking level it asked for.
	provider := SettingsProvider("work")
	var stamped ai.ModelThinkingLevel
	if api == string(ai.APIPiMessages) {
		provider, stamped = "radius", ai.ModelThinkingLevel(cmpOr(string(level), "off"))
	}
	reply := func(text string) ai.Message {
		return &ai.AssistantMessage{Content: []ai.AssistantContentBlock{ai.TextContent{Text: text}}, API: ai.API(api), Provider: provider, Model: id, StopReason: ai.StopReasonStop, ThinkingLevel: stamped}
	}
	switch scenario {
	case "image":
		return []ai.Message{ai.UserMessage{Content: ai.UserContentBlocks{ai.TextContent{Text: oauthClock}, ai.TextContent{Text: "what is this?"}, ai.ImageContent{Data: oauthPNG, MimeType: "image/png"}}}, reply("A pixel."), user("again")}
	case "tool":
		return []ai.Message{user("hi"),
			&ai.AssistantMessage{Content: []ai.AssistantContentBlock{ai.ToolCall{ID: "call_1", Name: "lookup", Arguments: map[string]any{"q": "x"}}}, API: ai.API(api), Provider: provider, Model: id, StopReason: ai.StopReasonToolUse, ThinkingLevel: stamped},
			ai.ToolResultMessage{ToolCallID: "call_1", ToolName: "lookup", Content: []ai.ToolResultMessageContent{ai.TextContent{Text: "done"}}},
			reply("It is done."), user("next"),
		}
	}
	return []ai.Message{user("hi")}
}

// oauthHistory is oauthMessages without its last prompt, in the import format of the Rust server.
func oauthHistory(scenario, id string) ([]map[string]any, string) {
	switch scenario {
	case "image":
		return []map[string]any{{"User": []any{oauthClock, "what is this?", map[string]any{"png": oauthPNG}}}, {"Assistant": map[string]any{"model": id, "parts": []any{"A pixel."}}}}, "again"
	case "tool":
		return []map[string]any{{"User": []any{oauthClock, "hi"}},
			{"Calls": map[string]any{"model": id, "calls": []any{map[string]any{"id": "call_1", "name": "lookup", "arguments": `{"q":"x"}`}}}},
			{"Results": []any{map[string]any{"id": "call_1", "name": "lookup", "text": "done"}}},
			{"Assistant": map[string]any{"model": id, "parts": []any{"It is done."}}}}, "next"
	}
	return nil, "hi"
}

func oauthTools(scenario string) []ai.ToolSchema {
	if scenario == "tool" || scenario == "tools" {
		return []ai.ToolSchema{{Name: "lookup", Description: "Look a thing up.", Parameters: map[string]any{"type": "object", "properties": map[string]any{"q": map[string]any{"type": "string", "description": "What to find."}}, "required": []any{"q"}}}}
	}
	return nil
}

// oauthWire is the request as the wire carries it: Codex bodies are zstd frames.
func oauthWire(headers http.Header, body []byte) map[string]any {
	if strings.EqualFold(headers.Get("Content-Encoding"), "zstd") {
		decoder, err := zstd.NewReader(nil)
		if err != nil {
			return nil
		}
		defer decoder.Close()
		if body, err = decoder.DecodeAll(body, nil); err != nil {
			return nil
		}
	}
	var decoded map[string]any
	_ = json.Unmarshal(body, &decoded)
	return decoded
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
		{"radius", cred("radius-oauth-token")},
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
			// The compat record decides how a level is written, so models that differ in it are routes of their own.
			var thinkingFormat, effort any
			if compat := candidate.ProviderMeta.Compat; compat != nil {
				thinkingFormat, effort = compat.ThinkingFormat, compat.SupportsReasoningEffort
			}
			route, _ := json.Marshal([]any{api, candidate.ProviderMeta.BaseURL, candidate.ProviderMeta.Headers, thinkingFormat, effort, candidate.Capabilities.SupportsImages})
			if seen[string(route)] {
				continue
			}
			seen[string(route)] = true
			// A stored sign-in and a stored API key are different credentials on the same provider.
			for _, cred := range []string{"oauth", "key"} {
				credential := tc.credential
				if cred == "key" {
					credential = ai.Credential{Type: ai.CredentialAPIKey, Key: "key-" + tc.kind}
				}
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
					out = append(out, recordOAuthRequest(t, tc.kind, builtin, candidate, cred, credential, turn, level))
				}
			}
		}
	}
	return out
}

func recordOAuthRequest(t *testing.T, kind string, builtin ai.ModelsProvider, candidate *ai.Model, cred string, credential ai.Credential, turn string, level ai.ThinkingLevel) oauthRequest {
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
	if api == ai.APIPiMessages {
		// The durable harness hands the model its instructions as the "instructions" section of a leading system message and
		// its tools as that message's additions, so the gateway reads them from there.
		instructions := "<instructions>\n" + request.SystemPrompt + "\n</instructions>"
		request.Messages = append([]ai.Message{ai.SystemMessage{Content: ai.SystemText(""), Sections: ai.OrderedSections{{Name: "instructions", Value: &instructions}}, ToolsAdded: request.Tools}}, request.Messages...)
		request.SystemPrompt, request.Tools = "", nil
	} else {
		// The harness hands every provider its instructions wrapped, as a section of the system message.
		request.SystemPrompt = "<instructions>\n" + request.SystemPrompt + "\n</instructions>"
	}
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
	row.Method, row.URL, row.Headers, row.Body = got.Method, got.URL.String(), headers, oauthWire(got.Header, body)
	return row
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
			// The model's own words for its levels (null: none), which a request writes in place of the level.
			if len(m.ThinkingLevelMap) > 0 {
				facts["map"] = m.ThinkingLevelMap
			}
			// A row is the wire API, the base URL, the model's own headers (or null) and what it can do.
			models[m.ID] = []any{string(m.ProviderMeta.API), m.ProviderMeta.BaseURL, headers, facts}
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
