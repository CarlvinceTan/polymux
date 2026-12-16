package evals

import (
	"encoding/binary"
	"encoding/json"
	"math/rand"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/MichaelKinsy/PiG/coding/extension/builtin/toolsearch"
)

type toolSearchCase struct {
	Query string   `json:"query"`
	Limit int      `json:"limit"`
	Names []string `json:"names"`
}

type toolSearchTokens struct {
	Text   string   `json:"text"`
	Tokens []string `json:"tokens"`
}

type toolSearchGolden struct {
	Documents []toolsearch.Document `json:"documents"`
	Cases     []toolSearchCase      `json:"cases"`
	Tokens    []toolSearchTokens    `json:"tokens"`
}

// tokenTexts are the texts whose tokens Rust must reproduce: scripts written without spaces (ICU splits them with its
// dictionaries), scripts it keeps whole, and a mix of both with identifiers.
var tokenTexts = []string{
	"你好世界", "我爱北京天安门", "东京大学计算机科学", "機械学習と自然言語処理", "中华人民共和国成立于一九四九年",
	"日本語のテキスト処理", "ひらがなとカタカナ", "コンピューターサイエンス", "ラーメンを食べる", "東京特許許可局",
	"한국어 텍스트 처리", "안녕하세요세계", "대한민국의 수도는 서울입니다",
	"สวัสดีครับ", "ภาษาไทยการประมวลผล", "ผมรักประเทศไทย", "กรุงเทพมหานครอมรรัตนโกสินทร์",
	"ສະບາຍດີ", "ພາສາລາວ", "ຂ້ອຍຮັກປະເທດລາວ",
	"សួស្តីពិភពលោក", "ភាសាខ្មែរ", "ខ្ញុំស្រលាញ់ប្រទេសកម្ពុជា",
	"မင်္ဂလာပါ", "မြန်မာဘာသာစကား", "ကျွန်တော်မြန်မာနိုင်ငံကိုချစ်တယ်",
	"vault 保管庫 fill", "Straße 東京 café", "camelCase日本語Test", "Tokyo東京2024", "ＦＵＬＬ　ＷＩＤＴＨ ｶﾀｶﾅ",
	"organize 聊天 list", "résumé naïve déjà vu", "Привет мир", "αβγ δεζ", "שלום עולם", "مرحبا بالعالم",
	"नमस्ते दुनिया", "tool_search 工具搜索", "1234 五六七八 abc", "über_tool",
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
		{Name: "cjk_tool", Text: "東京大学の計算機科学 and 中华人民共和国 with ひらがなとカタカナ"},
		{Name: "thai_tool", Text: "ภาษาไทยการประมวลผล สวัสดีครับ"},
		{Name: "sea_tool", Text: "ພາສາລາວ ភាសាខ្មែរ မြန်မာဘာသာစကား"},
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
		{Query: "東京", Limit: 8},
		{Query: "计算机", Limit: 8},
		{Query: "中华人民", Limit: 8},
		{Query: "カタカナ", Limit: 8},
		{Query: "ประมวลผล", Limit: 8},
		{Query: "สวัสดี", Limit: 8},
		{Query: "ພາສາ", Limit: 8},
		{Query: "ភាសា", Limit: 8},
		{Query: "မြန်မာ", Limit: 8},
	}
	texts := tokenTexts
	update := os.Getenv("POLYMUX_UPDATE_GOLDEN") != ""
	if update {
		texts = append(append([]string{}, tokenTexts...), sampleDictionaryTexts(t)...)
	} else if data, err := os.ReadFile(path); err == nil {
		var stored toolSearchGolden
		if json.Unmarshal(data, &stored) == nil {
			texts = nil
			for _, entry := range stored.Tokens {
				texts = append(texts, entry.Text)
			}
		}
	}
	var tokens []toolSearchTokens
	for _, text := range texts {
		tokens = append(tokens, toolSearchTokens{Text: text, Tokens: toolsearch.Tokenize(text)})
	}
	ranker := toolsearch.NewBm25Ranker()
	for i := range cases {
		cases[i].Names = []string{}
		for _, match := range ranker.Rank(cases[i].Query, documents, cases[i].Limit) {
			cases[i].Names = append(cases[i].Names, match.Name)
		}
	}
	want := toolSearchGolden{Documents: documents, Cases: cases, Tokens: tokens}
	if update {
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

// sampleDictionaryTexts builds a few hundred runs of ICU's own dictionary words, joined at random, for each script the
// segmenter has a dictionary for: the texts where the dictionary engines decide the breaks.
func sampleDictionaryTexts(t *testing.T) []string {
	t.Helper()
	out, err := exec.Command("go", "list", "-m", "-f", "{{.Dir}}", "github.com/MichaelKinsy/PiG").Output()
	if err != nil {
		t.Fatal(err)
	}
	dir := filepath.Join(strings.TrimSpace(string(out)), "internal", "wordsegmenter")
	rng := rand.New(rand.NewSource(17))
	var texts []string
	for _, name := range []string{"cjk", "thai", "lao", "khmer", "burmese"} {
		data, err := os.ReadFile(filepath.Join(dir, name+"_dictionary.bin"))
		if err != nil {
			t.Fatal(err)
		}
		count := int(binary.LittleEndian.Uint32(data))
		start := 4 + (count+1)*4
		if name == "cjk" {
			start += count
		}
		offset := func(i int) int { return int(binary.LittleEndian.Uint32(data[4+i*4:])) }
		words := make([]string, count)
		for i := range words {
			word := data[start+offset(i) : start+offset(i+1)]
			if name == "cjk" {
				words[i] = string(word)
				continue
			}
			base := map[string]rune{"thai": 0xe00, "lao": 0xe80, "khmer": 0x1780, "burmese": 0x1000}[name]
			var runes []rune
			for _, b := range word {
				switch b {
				case 0xfe:
					runes = append(runes, 0x200c)
				case 0xff:
					runes = append(runes, 0x200d)
				default:
					runes = append(runes, base+rune(b))
				}
			}
			words[i] = string(runes)
		}
		for n := 0; n < 90; n++ {
			var text strings.Builder
			for k := 1 + rng.Intn(5); k > 0; k-- {
				text.WriteString(words[rng.Intn(len(words))])
			}
			texts = append(texts, text.String())
		}
	}
	return texts
}
