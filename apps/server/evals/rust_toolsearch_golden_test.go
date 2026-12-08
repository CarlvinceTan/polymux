package evals

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"testing"

	"github.com/MichaelKinsy/PiG/coding/extension/builtin/toolsearch"
)

type toolSearchCase struct {
	Query string   `json:"query"`
	Limit int      `json:"limit"`
	Names []string `json:"names"`
}

type toolSearchGolden struct {
	Documents []toolsearch.Document `json:"documents"`
	Cases     []toolSearchCase      `json:"cases"`
}

// TestToolSearchGolden pins the BM25 ranking Rust's tool_search must reproduce:
// apps/rust/server/src/octet/tool_search_golden.json holds Go's ranking of a fixed
// document set, and Rust's unit test reads the same file. Run with
// POLYMUX_UPDATE_GOLDEN=1 to rewrite it.
func TestToolSearchGolden(t *testing.T) {
	path := filepath.Join("..", "..", "rust", "server", "src", "octet", "tool_search_golden.json")
	documents := []toolsearch.Document{
		{Name: "vault_list", Text: "List vault IDs, labels and revisions; never values. id label origins"},
		{Name: "vault_fill", Text: "Fill visible fields in a configured Chromium browser without returning credential values. bindings field selector target"},
		{Name: "vault_passkey", Text: "Use an imported software passkey in Chromium without receiving key material. operation target id"},
		{Name: "forget_secret", Text: "Delete a saved named API credential or SSH key for this bot. name"},
		{Name: "organize_chats", Text: "Organize the user's chat list: sections, pins and placement. list_sections first to get stable IDs. kind section_id"},
		{Name: "manage_projects", Text: "List projects, create one, join, or leave. A project's memory is shared by the bots that joined it. slug action"},
		{Name: "recoveryCodes", Text: "Spend one of the recoveryCodes, then HTTPServer boxes and searches and categories"},
		{Name: "über_tool", Text: "Straße und Café: déjà vu with naïve résumé text"},
		{Name: "mcp__app__thread_read", Text: "Read a thread from the app. thread_id limit"},
		{Name: "empty_tool", Text: ""},
	}
	cases := []toolSearchCase{
		{Query: "vault", Limit: 8},
		{Query: "vault", Limit: 2},
		{Query: "the vault of fill", Limit: 8},
		{Query: "VAULT_FILL", Limit: 8},
		{Query: "vault fill", Limit: 8},
		{Query: "passkey sign in chromium", Limit: 8},
		{Query: "forgetting credentials", Limit: 8},
		{Query: "organize chat list into sections", Limit: 3},
		{Query: "recoveryCodes", Limit: 8},
		{Query: "recovery codes http server", Limit: 8},
		{Query: "box search category", Limit: 8},
		{Query: "strasse", Limit: 8},
		{Query: "straße café", Limit: 8},
		{Query: "thread_read", Limit: 8},
		{Query: "app thread read", Limit: 8},
		{Query: "list_sections", Limit: 8},
		{Query: "zzzz", Limit: 8},
		{Query: "a an the of", Limit: 8},
		{Query: "id", Limit: 8},
	}
	ranker := toolsearch.NewBm25Ranker()
	for i := range cases {
		cases[i].Names = []string{}
		for _, match := range ranker.Rank(cases[i].Query, documents, cases[i].Limit) {
			cases[i].Names = append(cases[i].Names, match.Name)
		}
	}
	want := toolSearchGolden{Documents: documents, Cases: cases}
	if os.Getenv("POLYMUX_UPDATE_GOLDEN") != "" {
		data, err := json.MarshalIndent(want, "", "  ")
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, append(data, '\n'), 0o644); err != nil {
			t.Fatal(err)
		}
		return
	}
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var have toolSearchGolden
	if err := json.Unmarshal(data, &have); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(have, want) {
		t.Fatalf("golden is stale; rerun with POLYMUX_UPDATE_GOLDEN=1")
	}
}
