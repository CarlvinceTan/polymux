//go:build unix

package evals

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// Run with POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER. Both servers start on the
// same legacy settings and bots; the settings file and the bots they leave
// behind must agree. No credential is read, so no Keychain item is touched.
func TestRustServeProviderMigration(t *testing.T) {
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER to locally built binaries")
	}
	goServe := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	rustServe := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "bootstrap",
		flags: []string{"--bootstrap-only"}}

	run := func(t *testing.T, bin serveBinary) (map[string]any, map[string]string) {
		home := t.TempDir()
		data := filepath.Join(home, "data")
		seedProviderMigration(t, data)
		server := startServe(t, bin, home, data)
		server.stop(t)
		raw, err := os.ReadFile(filepath.Join(data, "settings.json"))
		if err != nil {
			t.Fatal(err)
		}
		var settings map[string]any
		if err := json.Unmarshal(raw, &settings); err != nil {
			t.Fatal(err)
		}
		db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
		if err != nil {
			t.Fatal(err)
		}
		defer db.Close()
		rows, err := db.DB.QueryContext(t.Context(), "SELECT id, data FROM agents ORDER BY id")
		if err != nil {
			t.Fatal(err)
		}
		defer rows.Close()
		agents := map[string]string{}
		for rows.Next() {
			var id, doc string
			if err := rows.Scan(&id, &doc); err != nil {
				t.Fatal(err)
			}
			agents[id] = doc
		}
		return settings, agents
	}
	wantSettings, wantAgents := run(t, goServe)
	gotSettings, gotAgents := run(t, rustServe)
	if !reflect.DeepEqual(gotSettings, wantSettings) {
		g, _ := json.MarshalIndent(gotSettings, "", " ")
		w, _ := json.MarshalIndent(wantSettings, "", " ")
		t.Fatalf("Rust settings:\n%s\nGo settings:\n%s", g, w)
	}
	if !reflect.DeepEqual(gotAgents, wantAgents) {
		t.Fatalf("Rust bots = %v; Go bots = %v", gotAgents, wantAgents)
	}
	if len(wantAgents) != 2 {
		t.Fatalf("expected both seeded bots, got %v", wantAgents)
	}
	// The scenario must actually merge: the second OpenAI record is gone and the
	// bot that named it follows.
	for id, doc := range wantAgents {
		if id == "moved" && !jsonHas(doc, "provider", "one") {
			t.Fatalf("Go left the merged bot on its old provider: %s", doc)
		}
	}
}

func jsonHas(doc, key, want string) bool {
	var v map[string]any
	return json.Unmarshal([]byte(doc), &v) == nil && v[key] == want
}

func seedProviderMigration(t *testing.T, data string) {
	t.Helper()
	if err := os.MkdirAll(data, 0700); err != nil {
		t.Fatal(err)
	}
	const document = `{
		"settings":{"revision":3,"appearance":"dark","liveProvider":"gemini","liveModel":"gemini-3.8-live",
			"liveVoice":"Aoede","voicePrompt":"Disposable voice prompt.","defaultProvider":"two","defaultModel":"gpt-4o",
			"imageOrder":{"mode":"custom","models":[{"provider":"two","model":"img"}]}},
		"providers":[
			{"id":"one","name":"Work","type":"openai","order":0,"enabled":true,
				"baseURL":"https://api.openai.com/v1","models":[{"id":"gpt-4o","enabled":true}]},
			{"id":"two","name":"Home","type":"openai","order":1,"enabled":true,
				"baseURL":"https://api.openai.com/v1","models":[{"id":"gpt-4o","enabled":true},{"id":"extra","enabled":true}]},
			{"id":"local","name":"Local","type":"ollama","order":2,"enabled":true,
				"baseURL":"http://127.0.0.1:11434","models":[{"id":"c","enabled":true}]}
		]
	}`
	if err := os.WriteFile(filepath.Join(data, "settings.json"), []byte(document), 0600); err != nil {
		t.Fatal(err)
	}
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	err = db.Register(t.Context(), []contract.Agent{
		{ID: "moved", Name: "Moved <&>", Model: "gpt-4o", Provider: "two", Fallback: &contract.AgentFallback{
			Mode: "custom", Models: []contract.FallbackModel{{Provider: "two", Model: "extra", Reasoning: "off"}, {Provider: "local", Model: "c", Reasoning: "off"}}}},
		{ID: "stays", Name: "Stays", Model: "c", Provider: "local"},
	})
	_ = db.Close()
	if err != nil {
		t.Fatal(err)
	}
}
