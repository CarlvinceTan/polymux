//go:build unix

package evals

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
)

// Run with POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER. Both servers start on the
// same legacy settings and bots; the settings file and the bots they leave
// behind must agree. Neither server stores a credential. On macOS Go's startup
// still looks up each connection's key, which asks the Keychain for items scoped
// to this temp directory (and a legacy item named by the bare, synthetic ID); it
// writes none.
func TestRustServeProviderMigration(t *testing.T) {
	goBin, rustBin := os.Getenv("POLYMUX_GO_SERVER"), os.Getenv("POLYMUX_RUST_SERVER")
	if goBin == "" || rustBin == "" {
		t.Skip("set POLYMUX_GO_SERVER and POLYMUX_RUST_SERVER to locally built binaries")
	}
	goServe := serveBinary{file: absoluteOctetPath(t, goBin), runtime: "PiG",
		flags: []string{"--device-listen", "127.0.0.1:0", "--public-listen", "127.0.0.1:0"}}
	rustServe := serveBinary{file: absoluteOctetPath(t, rustBin), runtime: "bootstrap",
		flags: []string{"--bootstrap-only"}}

	run := func(t *testing.T, bin serveBinary, defaultModel string) (map[string]any, map[string]string) {
		home := t.TempDir()
		data := filepath.Join(home, "data")
		seedProviderMigration(t, data, defaultModel)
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
	// The default model is either one both records list or one only the absorbed
	// record lists, which a settings update validated against the old provider
	// list refuses; the other repoints must then survive or fail the same way.
	for name, model := range map[string]string{"kept": "gpt-4o", "absorbed": "extra"} {
		t.Run(name, func(t *testing.T) {
			wantSettings, wantAgents := run(t, goServe, model)
			gotSettings, gotAgents := run(t, rustServe, model)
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
			if doc := wantAgents["moved"]; !jsonHas(doc, "provider", "mig-one") {
				t.Fatalf("Go left the merged bot on its old provider: %s", doc)
			}
			t.Logf("%s: default provider %v", name, wantSettings["settings"].(map[string]any)["defaultProvider"])
		})
	}
}

func jsonHas(doc, key, want string) bool {
	var v map[string]any
	return json.Unmarshal([]byte(doc), &v) == nil && v[key] == want
}

func seedProviderMigration(t *testing.T, data, defaultModel string) {
	t.Helper()
	if err := os.MkdirAll(data, 0700); err != nil {
		t.Fatal(err)
	}
	const document = `{
		"settings":{"revision":3,"appearance":"dark","liveProvider":"gemini","liveModel":"gemini-3.8-live",
			"liveVoice":"Aoede","voicePrompt":"Disposable voice prompt.","defaultProvider":"mig-two","defaultModel":"DEFAULT_MODEL",
			"imageOrder":{"mode":"custom","models":[{"provider":"mig-two","model":"img"}]}},
		"providers":[
			{"id":"mig-one","name":"Work","type":"openai","order":0,"enabled":true,
				"baseURL":"https://api.openai.com/v1","models":[{"id":"gpt-4o","enabled":true}]},
			{"id":"mig-two","name":"Home","type":"openai","order":1,"enabled":true,
				"baseURL":"https://api.openai.com/v1","models":[{"id":"gpt-4o","enabled":true},{"id":"extra","enabled":true}]},
			{"id":"mig-local","name":"Local","type":"ollama","order":2,"enabled":true,
				"baseURL":"http://127.0.0.1:11434","models":[{"id":"c","enabled":true}]}
		]
	}`
	if err := os.WriteFile(filepath.Join(data, "settings.json"), []byte(strings.ReplaceAll(document, "DEFAULT_MODEL", defaultModel)), 0600); err != nil {
		t.Fatal(err)
	}
	db, err := store.Open(t.Context(), filepath.Join(data, "polymux.db"))
	if err != nil {
		t.Fatal(err)
	}
	err = db.Register(t.Context(), []contract.Agent{
		{ID: "moved", Name: "Moved <&>", Model: "gpt-4o", Provider: "mig-two", Fallback: &contract.AgentFallback{
			Mode: "custom", Models: []contract.FallbackModel{{Provider: "mig-two", Model: "extra", Reasoning: "off"}, {Provider: "mig-local", Model: "c", Reasoning: "off"}}}},
		{ID: "stays", Name: "Stays", Model: "c", Provider: "mig-local"},
	})
	_ = db.Close()
	if err != nil {
		t.Fatal(err)
	}
}
