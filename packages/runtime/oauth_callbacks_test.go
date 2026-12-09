package runtime

// Records what PiG's loopback callback server answers a browser (statuses, headers and the exact page) so the Rust
// server's sign-in callbacks can replay it (apps/rust/server/tests/oauth-pages.json, oauth-callbacks.json).
// Set POLYMUX_OAUTH_GOLDEN=1 to rewrite those files.

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/MichaelKinsy/PiG/ai"
)

type oauthPage struct {
	Kind    string `json:"kind"`
	Message string `json:"message"`
	Details string `json:"details"`
	HTML    string `json:"html"`
}

type oauthCallbackRequest struct {
	Method string `json:"method"`
	Target string `json:"target"`
}

type oauthCallbackReply struct {
	Status       int    `json:"status"`
	ContentType  string `json:"contentType"`
	CacheControl string `json:"cacheControl"`
	Body         string `json:"body"`
}

type oauthCallbackCase struct {
	Name     string  `json:"name"`
	Provider string  `json:"provider"`
	State    *string `json:"state"`
	// Complete is what finishing a sign-in with a code does: "code" returns it, "exchange" fails on the code "bad".
	Complete string                 `json:"complete"`
	Requests []oauthCallbackRequest `json:"requests"`
	Replies  []oauthCallbackReply   `json:"replies"`
	// Outcome is how the wait ended: "code:<value>", "error:<text>" or "pending".
	Outcome string `json:"outcome"`
}

func oauthCallbackCases() []oauthCallbackCase {
	state := "S"
	get := func(target string) []oauthCallbackRequest { return []oauthCallbackRequest{{"GET", target}} }
	return []oauthCallbackCase{
		{Name: "success", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/callback?code=c&state=S")},
		{Name: "unknown path", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/nope?code=c&state=S")},
		{Name: "post", Provider: "Anthropic", State: &state, Complete: "code", Requests: []oauthCallbackRequest{{"POST", "/callback?code=c&state=S"}}},
		{Name: "state mismatch", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/callback?code=c&state=bad")},
		{Name: "state missing", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/callback?code=c")},
		{Name: "no state expected", Provider: "OpenRouter", Complete: "code", Requests: get("/callback?code=c")},
		{Name: "missing code", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/callback?state=S")},
		{Name: "empty code", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/callback?code=&state=S")},
		{Name: "provider error", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/callback?error=access_denied&state=S")},
		{Name: "provider error description", Provider: "OpenAI", State: &state, Complete: "code", Requests: get("/callback?error=access_denied&error_description=Not%20today%20%3Cb%3E&state=S")},
		{Name: "provider error empty description", Provider: "OpenAI", State: &state, Complete: "code", Requests: get("/callback?error=access_denied&error_description=&state=S")},
		{Name: "error before state", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/callback?error=access_denied&state=bad")},
		{Name: "encoded path", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/%63allback?code=c&state=S")},
		{Name: "dot segment", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/./callback?code=c&state=S")},
		{Name: "parent segment", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/x/../callback?code=c&state=S")},
		{Name: "encoded dot segment", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/%2e/callback?code=c&state=S")},
		{Name: "authority form", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("//callback?code=c&state=S")},
		{Name: "first code wins", Provider: "Anthropic", State: &state, Complete: "code", Requests: get("/callback?code=c&state=S&code=d")},
		{Name: "exchange fails", Provider: "OpenRouter", Complete: "exchange", Requests: get("/callback?code=bad")},
		{Name: "exchange succeeds", Provider: "OpenRouter", Complete: "exchange", Requests: get("/callback?code=good")},
		{Name: "replay after success", Provider: "Anthropic", State: &state, Complete: "code", Requests: []oauthCallbackRequest{{"GET", "/callback?code=c&state=S"}, {"GET", "/callback?code=c&state=S"}}},
		{Name: "retry after refusal", Provider: "Anthropic", State: &state, Complete: "code", Requests: []oauthCallbackRequest{{"GET", "/callback?code=c&state=bad"}, {"GET", "/callback?code=c&state=S"}}},
	}
}

func recordOAuthCallback(t *testing.T, c oauthCallbackCase) oauthCallbackCase {
	t.Helper()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	complete := func(_ context.Context, code string) (string, error) { return code, nil }
	if c.Complete == "exchange" {
		complete = func(_ context.Context, code string) (string, error) {
			if code == "bad" {
				return "", errors.New("exchange refused")
			}
			return "key-" + code, nil
		}
	}
	server, err := ai.StartOAuthCallbackServer(ctx, ai.OAuthCallbackServerOptions[string]{
		ProviderName: c.Provider, Host: "127.0.0.1", Port: 0, Path: "/callback", RedirectHost: "localhost",
		State: c.State, Complete: complete,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer server.Close()
	port := strings.TrimPrefix(server.RedirectURI, "http://localhost:")
	port = strings.TrimSuffix(port, "/callback")
	c.Replies = nil
	for _, request := range c.Requests {
		connection, err := net.Dial("tcp", net.JoinHostPort("127.0.0.1", port))
		if err != nil {
			t.Fatal(err)
		}
		_ = connection.SetDeadline(time.Now().Add(5 * time.Second))
		fmt.Fprintf(connection, "%s %s HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", request.Method, request.Target)
		response, err := http.ReadResponse(bufio.NewReader(connection), nil)
		if err != nil {
			t.Fatalf("%s: %v", c.Name, err)
		}
		body, _ := io.ReadAll(response.Body)
		_ = response.Body.Close()
		_ = connection.Close()
		c.Replies = append(c.Replies, oauthCallbackReply{
			Status: response.StatusCode, ContentType: response.Header.Get("Content-Type"),
			CacheControl: response.Header.Get("Cache-Control"), Body: string(body),
		})
	}
	finished := make(chan struct{})
	var value string
	var ok bool
	var waitErr error
	go func() { value, ok, waitErr = server.Wait(); close(finished) }()
	select {
	case <-finished:
		switch {
		case waitErr != nil:
			c.Outcome = "error:" + waitErr.Error()
		case ok:
			c.Outcome = "code:" + value
		default:
			c.Outcome = "cancelled"
		}
	case <-time.After(100 * time.Millisecond):
		c.Outcome = "pending"
	}
	return c
}

// chatgptCallbackCases are the requests a browser (or anything else on this machine) can make of PiG's Sign in with
// ChatGPT callback server. The state placeholder S stands for the state the login issued.
func chatgptCallbackCases() []oauthCallbackCase {
	get := func(target string) []oauthCallbackRequest { return []oauthCallbackRequest{{"GET", target}} }
	ok := "/auth/callback?code=c&state=S&client_id=cid"
	cases := []oauthCallbackCase{
		{Name: "chatgpt success", Requests: get(ok)},
		{Name: "chatgpt padded client", Requests: get("/auth/callback?code=c&state=S&client_id=%20%09cid%0A")},
		{Name: "chatgpt byte order mark client", Requests: get("/auth/callback?code=c&state=S&client_id=%EF%BB%BFcid")},
		{Name: "chatgpt blank client", Requests: get("/auth/callback?code=c&state=S&client_id=%20")},
		{Name: "chatgpt no client", Requests: get("/auth/callback?code=c&state=S")},
		{Name: "chatgpt missing code", Requests: get("/auth/callback?state=S&client_id=cid")},
		{Name: "chatgpt empty code", Requests: get("/auth/callback?code=&state=S&client_id=cid")},
		{Name: "chatgpt missing state", Requests: get("/auth/callback?code=c&client_id=cid")},
		{Name: "chatgpt state mismatch", Requests: get("/auth/callback?code=c&state=bad&client_id=cid")},
		{Name: "chatgpt provider error", Requests: get("/auth/callback?error=access_denied&state=S")},
		{Name: "chatgpt provider error markup", Requests: get("/auth/callback?error=%3Cb%3Ex%26%22&state=S")},
		{Name: "chatgpt error before state", Requests: get("/auth/callback?error=access_denied&state=bad")},
		{Name: "chatgpt unknown path", Requests: get("/nope?code=c&state=S&client_id=cid")},
		{Name: "chatgpt old callback path", Requests: get("/callback?code=c&state=S&client_id=cid")},
		{Name: "chatgpt post", Requests: []oauthCallbackRequest{{"POST", ok}}},
		{Name: "chatgpt head", Requests: []oauthCallbackRequest{{"HEAD", ok}}},
		{Name: "chatgpt encoded path", Requests: get("/%61uth/callback?code=c&state=S&client_id=cid")},
		{Name: "chatgpt dot segment", Requests: get("/./auth/callback?code=c&state=S&client_id=cid")},
		{Name: "chatgpt parent segment", Requests: get("/x/../auth/callback?code=c&state=S&client_id=cid")},
		{Name: "chatgpt encoded dot segment", Requests: get("/%2e/auth/callback?code=c&state=S&client_id=cid")},
		{Name: "chatgpt authority form", Requests: get("//auth/callback?code=c&state=S&client_id=cid")},
		{Name: "chatgpt absolute form", Requests: get("http://127.0.0.1:1455/auth/callback?code=c&state=S&client_id=cid")},
		{Name: "chatgpt first code wins", Requests: get("/auth/callback?code=c&code=d&state=S&client_id=cid")},
		{Name: "chatgpt retry after refusal", Requests: []oauthCallbackRequest{{"GET", "/auth/callback?code=c&state=bad&client_id=cid"}, {"GET", ok}}},
		{Name: "chatgpt retry after wrong path", Requests: []oauthCallbackRequest{{"GET", "/nope"}, {"GET", ok}}},
	}
	for i := range cases {
		cases[i].Provider = "ChatGPT"
		s := "S"
		cases[i].State = &s
	}
	return cases
}

// stubTransport answers the sign-in's token request and keeps its form, so a settled callback shows what it would exchange.
type stubTransport struct{ form chan string }

func (s stubTransport) RoundTrip(r *http.Request) (*http.Response, error) {
	raw, _ := io.ReadAll(r.Body)
	select {
	case s.form <- string(raw):
	default:
	}
	return &http.Response{StatusCode: 500, Header: http.Header{"Content-Type": {"application/json"}}, Body: io.NopCloser(strings.NewReader("{}")), Request: r}, nil
}

func recordChatGPTCallback(t *testing.T, c oauthCallbackCase) oauthCallbackCase {
	t.Helper()
	stub := stubTransport{form: make(chan string, 1)}
	previous := http.DefaultTransport
	http.DefaultTransport = stub
	defer func() { http.DefaultTransport = previous }()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	issued := make(chan string, 1)
	finished := make(chan error, 1)
	go func() {
		_, err := ai.LoginOpenAIChatGPT(ctx, ai.OAuthLoginCallbacks{GetDeviceID: func() string { return "11111111-2222-4333-8444-555555555555" }, OnAuth: func(info ai.OAuthAuthInfo) {
			if u, err := url.Parse(info.URL); err == nil {
				issued <- u.Query().Get("state")
			}
		}})
		finished <- err
	}()
	var state string
	select {
	case state = <-issued:
	case err := <-finished:
		t.Fatalf("%s: the login ended before it asked for a browser: %v", c.Name, err)
	case <-time.After(5 * time.Second):
		t.Fatalf("%s: the login never asked for a browser", c.Name)
	}
	c.Replies = nil
	for _, request := range c.Requests {
		connection, err := net.Dial("tcp", "127.0.0.1:1455")
		if err != nil {
			t.Fatal(err)
		}
		_ = connection.SetDeadline(time.Now().Add(5 * time.Second))
		fmt.Fprintf(connection, "%s %s HTTP/1.1\r\nHost: 127.0.0.1:1455\r\nConnection: close\r\n\r\n", request.Method, strings.ReplaceAll(request.Target, "state=S", "state="+state))
		response, err := http.ReadResponse(bufio.NewReader(connection), &http.Request{Method: request.Method})
		if err != nil {
			t.Fatalf("%s: %v", c.Name, err)
		}
		body, _ := io.ReadAll(response.Body)
		_ = response.Body.Close()
		_ = connection.Close()
		c.Replies = append(c.Replies, oauthCallbackReply{
			Status: response.StatusCode, ContentType: response.Header.Get("Content-Type"),
			CacheControl: response.Header.Get("Cache-Control"), Body: string(body),
		})
	}
	select {
	case err := <-finished:
		select {
		case form := <-stub.form:
			values, _ := url.ParseQuery(form)
			c.Outcome = "code:" + values.Get("code") + "|" + values.Get("client_id")
		default:
			c.Outcome = "error:" + err.Error()
		}
	case <-time.After(300 * time.Millisecond):
		c.Outcome = "pending"
		cancel()
		<-finished
	}
	return c
}

func TestRecordOAuthCallbacks(t *testing.T) {
	var pages []oauthPage
	for _, message := range []string{"Signed in to Anthropic. You may now close this page.", "ChatGPT authentication completed. You can close this window.", "<b>&\"'x</b> {title} {details}"} {
		pages = append(pages, oauthPage{Kind: "success", Message: message, HTML: ai.OAuthSuccessHTML(message)})
	}
	for _, pair := range [][2]string{
		{"Callback route not found.", ""}, {"State mismatch.", ""}, {"This sign-in has already been handled.", ""},
		{"Missing authorization code.", ""}, {"Anthropic authorization failed.", "access_denied"},
		{"OpenAI sign-in failed.", "exchange refused"}, {"ChatGPT was not connected.", "Error: access_denied"},
		{"OAuth state mismatch", ""}, {"<script>\"&'", "line one\nline <two> {message}"},
	} {
		pages = append(pages, oauthPage{Kind: "failure", Message: pair[0], Details: pair[1], HTML: ai.OAuthErrorHTML(pair[0], pair[1])})
	}
	var callbacks []oauthCallbackCase
	for _, c := range oauthCallbackCases() {
		callbacks = append(callbacks, recordOAuthCallback(t, c))
	}
	for _, c := range chatgptCallbackCases() {
		callbacks = append(callbacks, recordChatGPTCallback(t, c))
	}
	dir := filepath.Join("..", "..", "apps", "rust", "server", "tests")
	for name, value := range map[string]any{"oauth-pages.json": pages, "oauth-callbacks.json": callbacks} {
		raw, err := json.MarshalIndent(value, "", "  ")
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
