//go:build unix

package evals

import (
	"fmt"
	"math/rand"
	"strings"
	"testing"
)

// TestRustServeMalformedArguments has the model call tools with arguments text that is not a JSON object, and
// compares what each server tells it and what each stores: Go answers `Invalid arguments for tool "X": <the
// error V8's JSON.parse throws>` with the text it received, repairs only the string escapes, and treats a
// trailing comma, a single quote or a code fence as malformed.
//
//	go test -count=1 -v -tags sqlite_fts5 -run '^TestRustServeMalformedArguments$' .
func TestRustServeMalformedArguments(t *testing.T) {
	fixed := []string{
		`{"query":"vault",}`, `{"query":"x","limit":1e999}`, `{"query":"\ud800"}`, `{"query":"a\ud83d"}`, `{"query":"\ude00z"}`, `{"query":"x","limit":-1e999}`, `{"query":😀}`, `{"query":"😀" 😀}`, `{'query':'vault'}`, "```json\n{\"query\":\"vault\"}\n```", `{"query":"vault"`, `{"query":`, `{"query"`, `{`, `}`, `[`, `[1]`, `[]`, `null`,
		`"text"`, `42`, `true`, `vault`, `undefined`, `NaN`, `{"query":"vault"} extra`, `{"query":"vault"}{"query":"again"}`, `{"query":vault}`,
		`{"query":"a",,"limit":1}`, `{,"query":"a"}`, `{"query":"a" "limit":1}`, `{"query" "a"}`, `{query:"a"}`, `{"query":01}`, `{"query":1.}`, `{"query":.5}`,
		`{"query":-}`, `{"query":1e}`, `{"query":+1}`, `{"query":0x1}`, `{"query":"a\x"}`, `{"query":"a\u12"}`, `{"query":"a\u12zz"}`,
		"{\"query\":\"line\nbreak\"}", "{\"query\":\"tab\there\"}", "{\"query\":\"ctl\x01\"}", "{\"query\":\"cr\rhere\"}", `{"query":"back\slash"}`, `{"query":"end\"}`,
		`{"query":"unterminated}`, `{"query":"日本語",}`, `{"query":"😀",}`, `{"query":"é"} 日`, `{"日本語":1,}`, "{\"query\":\"x\"}\u00a0{", "\ufeff{\"query\":\"x\"}",
		"{\"query\":\"x\"}\u2028{", `{"query":"x"}/*c*/`, `//c`, `{"query":"x"} // c`, `  `, "\n", `{"a":{"b":[1,2,}}`, `[{"a":1},]`,
		`{"query":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",`, `{"query":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}`,
		`aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa`, `{"query":"vault"}`, "{}", "",
	}
	rng := rand.New(rand.NewSource(13))
	pieces := []string{"{", "}", "[", "]", ",", ":", "\"", "'", "\\", "\\u12", "\\x", "\t", "\n", " ", "\x00", "\x1f", "é", "日", "😀", "tru", "nul", "-", "+", ".", "e", "0", "01", "1.", "NaN", "/*c*/", "]]", "}}", ",,", "::"}
	docs := []string{`{"query":"vault secret","limit":3}`, `{"query":"a","limit":1,"extra":[true,false,null,"x\u00e9\n"]}`, `{"query":{"k":[1,2,{"z":-1.5e+3}]}}`}
	var corrupted []string
	for len(corrupted) < 160 {
		doc := []rune(docs[rng.Intn(len(docs))])
		for range 1 + rng.Intn(3) {
			at := rng.Intn(len(doc) + 1)
			switch rng.Intn(4) {
			case 0:
				if at < len(doc) {
					doc = append(doc[:at], doc[at+1:]...)
				}
			case 1:
				doc = append(doc[:at], append([]rune(pieces[rng.Intn(len(pieces))]), doc[at:]...)...)
			case 2:
				doc = doc[:at]
			default:
				if at < len(doc) {
					doc[at] = []rune(pieces[rng.Intn(len(pieces))])[0]
				}
			}
		}
		if s := string(doc); strings.ToValidUTF8(s, "") == s {
			corrupted = append(corrupted, s)
		}
	}
	var scenarios []deferredScenario
	batch := func(label string, texts []string) {
		for start := 0; start < len(texts); start += 40 {
			end := min(start+40, len(texts))
			var calls []deferredCall
			for _, text := range texts[start:end] {
				calls = append(calls, malformed("tool_search", text))
			}
			scenarios = append(scenarios, deferredScenario{label: fmt.Sprintf("%s %d", label, start), chat: "direct", quiet: start > 0, calls: calls})
		}
	}
	batch("fixed", fixed)
	batch("corrupted", corrupted)
	scenarios = append(scenarios,
		deferredScenario{label: "other tools", chat: "direct", calls: []deferredCall{
			malformed("no_such_tool", `{`),
			malformed("no_such_tool", `{"a":1}`),
			malformed("send_to_user", `{"text":"hi",}`),
			malformed("send_to_user", `{'text':'hi'}`),
			malformed("bash", `{"command":"echo hi",}`),
			malformed("bash", `{"command":"echo hi"`),
			malformed("read", "{\"path\":\"a\nb\"}"),
			malformed("write", `{"path":"a","content":"b",}`),
			plain("tool_search", map[string]any{"query": "vault", "limit": 1}),
		}},
	)
	runDeferredScenarios(t, scenarios, deferredOptions{})
}
