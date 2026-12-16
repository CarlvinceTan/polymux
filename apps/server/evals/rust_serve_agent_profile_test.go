//go:build unix

package evals

import (
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/agentruntime"
	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/device"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

func TestRustServeAgentProfile(t *testing.T) {
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER to locally built binaries")
	}
	home := t.TempDir()
	data := filepath.Join(home, "data")
	custom := seedAgentProfiles(t, data)
	app, peer := providerReaders(t, data)
	client := &http.Client{Timeout: 8 * time.Second}
	defer client.CloseIdleConnections()
	goServer := startServe(t, serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}, home, data)
	owner := serveOwner(t, data)
	cases := []struct {
		name, method, path, token string
		status                    int
	}{
		{"default prompt", "GET", "/agents/blank", owner, 200},
		{"default head", "HEAD", "/agents/blank", owner, 200},
		{"custom app profile", "GET", "/ag%65nts/cu%73tom?ignored=1", app, 200},
		{"custom head", "HEAD", "/agents/custom", app, 200},
		{"whitespace kept", "GET", "/agents/whitespace", owner, 200},
		{"missing", "GET", "/agents/absent", owner, 404},
		{"missing head", "HEAD", "/agents/absent", owner, 404},
		{"escaped slash inside id", "GET", "/agents/custom%2Fchild", owner, 404},
		{"invalid utf8 id", "GET", "/agents/%FF", owner, 404},
		{"public record without definition", "GET", "/agents/registered", owner, 404},
		{"null SQL prompt", "GET", "/agents/no-prompt", owner, 500},
		{"bearer required", "GET", "/agents/custom", "", 401},
		{"unknown bearer", "HEAD", "/agents/custom", device.NewToken(), 401},
		{"peer forbidden", "GET", "/agents/custom", peer, 403},
	}
	type reply struct {
		body, content, nosniff, length, transfer string
	}
	read := func(t *testing.T, base string, index int) reply {
		t.Helper()
		c := cases[index]
		res := serveRequest(t, client, c.method, base+c.path, c.token, "", c.status)
		defer res.Body.Close()
		body, err := io.ReadAll(res.Body)
		if err != nil || c.method == "HEAD" && len(body) != 0 {
			t.Fatalf("%s: unexpected response body %q (%v)", c.name, body, err)
		}
		return reply{string(body), res.Header.Get("Content-Type"), res.Header.Get("X-Content-Type-Options"),
			res.Header.Get("Content-Length"), strings.Join(res.TransferEncoding, ",")}
	}
	want := make([]reply, len(cases))
	for i := range cases {
		want[i] = read(t, goServer.url, i)
	}
	for _, check := range []struct {
		index  int
		prompt string
	}{
		{0, agentruntime.DefaultPrompt},
		{2, custom},
		{4, " \t\n "},
	} {
		var got contract.AgentProfile
		if err := json.Unmarshal([]byte(want[check.index].body), &got); err != nil || got.Prompt != check.prompt {
			t.Fatalf("%s: oracle did not return the seeded prompt (%v)", cases[check.index].name, err)
		}
	}
	goServer.stop(t)
	rust := startServe(t, serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "bootstrap",
		flags: []string{"--bootstrap-only"}}, home, data)
	for i, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			if got := read(t, rust.url, i); got != want[i] {
				t.Fatalf("Rust response = %+v; Go response = %+v", got, want[i])
			}
		})
	}
	rust.stop(t)
}

func seedAgentProfiles(t *testing.T, data string) string {
	t.Helper()
	ctx := t.Context()
	db, err := store.Open(ctx, filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	const custom = "  Réponds <ici> & garde les espaces.\u2028\n"
	for id, prompt := range map[string]string{"blank": "", "custom": custom, "whitespace": " \t\n ", "no-prompt": ""} {
		agent := contract.Agent{ID: id, Name: "Profile " + id, Avatar: &contract.AvatarDesign{
			Shape: "cercle", Color: "encre", Expression: "neutre", FollowCursor: true,
			Animates: true, Blocks: []contract.AnimationBlock{
				{ID: "idle", State: "idle", Duration: 2},
				{ID: "wide", State: "wide", Duration: 2.4},
			},
		}}
		if id == "custom" {
			agent.Role, agent.Provider, agent.Model, agent.Reasoning, agent.CreatedBy = "Writer", "custom", "text", "low", "blank"
			agent.Fallback = &contract.AgentFallback{Mode: "custom", Models: []contract.FallbackModel{
				{Provider: "other", Model: "writer", Reasoning: "off"},
			}}
		}
		if id == "whitespace" {
			agent.Avatar.Blocks = nil
			agent.Fallback = &contract.AgentFallback{Mode: "off"}
		}
		definition := map[string]any{"agent": agent, "tools": []string{"read"}, "workspace": "/private/profile-fixture"}
		if id != "no-prompt" {
			definition["prompt"] = prompt
		}
		raw, err := json.Marshal(definition)
		if err != nil {
			t.Fatal(err)
		}
		if err := db.SaveDefinition(ctx, agent, raw); err != nil {
			t.Fatal(err)
		}
	}
	if err := db.Register(ctx, []contract.Agent{{ID: "registered", Name: "No saved definition"}}); err != nil {
		t.Fatal(err)
	}
	return custom
}
