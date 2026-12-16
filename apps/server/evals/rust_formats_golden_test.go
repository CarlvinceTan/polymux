//go:build unix

package evals

import (
	"bytes"
	"encoding/json"
	"math/rand/v2"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"testing"

	"github.com/MichaelKinsy/PiG/schema/formats"
)

// formatSeeds are strings each format is probed with before they are mutated.
var formatSeeds = map[string][]string{
	"date":                      {"2024-02-29", "2023-02-29", "0000-01-01", "2024-13-01", "2024-1-1", "２０２４-01-01"},
	"date-time":                 {"2024-02-29T12:00:00Z", "2024-02-29t12:00:00z", "2024-02-29T23:59:60Z", "2024-12-31T23:59:60-00:00", "2024-02-29T12:00:00", "2024-02-29 12:00:00Z", "2024-02-29T12:00:00.123+01:30"},
	"time":                      {"12:00:00Z", "23:59:60Z", "12:00:00+05:30", "12:00:00", "12:00:00.5z", "24:00:00Z", "12:60:00Z", "12:00:00+24:00"},
	"duration":                  {"P1Y2M3DT4H5M6S", "PT0S", "P1W", "P", "PT", "P1Y2W", "P1DT", "P1M2D", "pt1s", "P१Y"},
	"email":                     {"a@b.co", "a.b@c-d.example", "\"quoted\"@x.org", "a@[127.0.0.1]", "a@[IPv6:::1]", "a..b@c.d", ".a@b.c", "a@b..c", "a@-b.c", "user+tag@example.com", "ünï@example.com", "a@b.c "},
	"hostname":                  {"example.com", "a-b.c", "-a.com", "a-.com", "a..b", "a.b.", "xn--bcher-kva.example", "xn--a", "xn--", "xn---", "xn--9uc", "ab--c.com", "münchen.de", "a_b.com", "1.2.3.4", "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx.com", "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx.com"},
	"idn-email":                 {"ä@b.de", "a@münchen.de", "a@xn--mnchen-3ya.de", "\"q é\"@b.c", "a@b..c", "é@ｂ.c", "e\u0301@b.c", "a@b.c\n"},
	"idn-hostname":              {"münchen.de", "例え.jp", "xn--r8jz45g.jp", "ab.cd", "a b", "-ab.com", "ab-.com", "שלום.com", "مثال.com", "א1.com", "א١.com", "l·l.com", "a·l.com", "・.com", "・あ.com", "a\u200cb.com", "क्\u200cक.com", "ａｂｃ.com", "a。b", "a\u00adb.com", "ß.de", "ς.gr", "͵a.gr", "α͵β.gr", "א׳.com", "x׳.com", "\u0300a.com", "a\u0300.com"},
	"ipv4":                      {"1.2.3.4", "255.255.255.255", "256.1.1.1", "01.2.3.4", "1.2.3", "1.2.3.4.5", "１.2.3.4", "1.2.3.4\n"},
	"ipv6":                      {"::1", "::", "1::", "1:2:3:4:5:6:7:8", "1:2:3:4:5:6:7:8:9", "::ffff:1.2.3.4", "1::2::3", "fe80::1%eth0", "G::1", "1:2:3:4:5:6:1.2.3.4", "::1.2.3.4", "ABCD::EF01", "１::1", "0:0:0:0:0:0:0:0", "::0:0:0:0:0:0:0"},
	"iri":                       {"http://example.com", "http://ex ample.com", "https://münchen.de/path?q=é#frag", "urn:isbn:123", "a:b", "//host", "/path", "http://[v1.x]/", "http://[::1]", "http://[::1", "http://a%zz", "http://a\\b", "ftp://u:p@h:21/", "file:///etc", "http://ex.com:99999", "http://a.b/<", "javascript:alert(1)", "mailto:a@b.c", "http://1.2.3.4.5", "http://0x7f.1", "?q", "#f", ""},
	"iri-reference":             {"/path", "//host/p", "?q", "#f", "../a", "a b", "http://example.com", "httpx//example.com", "h//x", "1x//y", "a:b", "http://", "http://[::1", "\\x", "%zz", "é", "", "  ", "http://ex ample.com", "a/b:c", "/a%20b"},
	"json-pointer":              {"", "/", "/a/b", "/a~0/b~1", "/a~2", "a", "/a~", "~0", "//", "/ä"},
	"json-pointer-uri-fragment": {"#", "#/a/b", "#/a%20b", "#/a b", "#/a~0", "#/a~2", "/a", "#/%zz", "#/é", "#/a?b"},
	"regex":                     {"a+", "(", "[a-z", "a{2,1}", "\\p{L}", "(?<n>a)\\k<n>", "(?=a)", "\\", "a**", "\\1", "(?i:a)", "\\u{1F600}", "[\\d-x]", "a{", "]", "}", "\\c", "x{1}"},
	"relative-json-pointer":     {"0", "1/a", "0#", "01", "1#/a", "/a", "0/a~0", "10", "1/a~2", "-1", "1 "},
	"uri":                       {"http://example.com", "HTTP://EXAMPLE.COM/a?b#c", "a:b", "a", "//x", "http://ex ample", "http://[::1]/", "http://[v1.x]/", "http://a/b%2", "http://é.com", "urn:x:y", "http://a.b:80/p", "mailto:a@b.c", "http://u@h", "http://u:p@h", "a:/", "a://", "a:?q", "1a:b", "http://a#b#c"},
	"uri-reference":             {"/a", "a", "", "#f", "?q", "//h/p", "a b", "a:b", "../x", "http://x/%", "/é", "//[::1]", "a/b:c", "1:b"},
	"uri-template":              {"http://x/{id}", "{a,b}", "{+path}/x", "{?q*}", "{a:3}", "{a:0}", "{a:10000}", "{", "}", "{a b}", "{%41}", "%zz", "a b", "{/a}", "{.a.b}", "{a*:3}", "{}"},
	"url":                       {"http://example.com", "https://a.b/c?d#e", "a:b", "//x", "http://", "http://a b", "http://[::1]", "http://1.2.3.4", "http://a:99999", "file:///x", "javascript:1", "http://münchen.de", "http://xn--a.com", "HTTP://X", "http://a/%zz", "mailto:x", "data:,x", "http://%41.com", "http://a.b\t.c", "  http://x"},
	"uuid":                      {"123e4567-e89b-12d3-a456-426614174000", "123E4567-E89B-12D3-A456-426614174000", "123e4567e89b12d3a456426614174000", "123e4567-e89b-12d3-a456-42661417400", "{123e4567-e89b-12d3-a456-426614174000}", "123e4567-e89b-12d3-a456-42661417400\n"},
}

// formatAlphabet holds what a mutation inserts: characters the formats treat as special, letters whose case
// folding differs between Go and JavaScript, digits and separators of other scripts, and combining marks.
var formatAlphabet = []string{
	".", "-", "_", ":", "/", "?", "#", "@", "%", "[", "]", "{", "}", "~", "+", "*", ",", ";", "=", "!", "$", "&", "'", "(", ")", "<", ">", "^", "`", "|", "\\", "\"", " ", "\t", "\n", "\r", "\x00", "\x7f",
	"a", "A", "f", "F", "g", "k", "K", "s", "S", "x", "X", "n", "v", "e", "T", "t", "Z", "z", "P", "W", "0", "1", "2", "5", "9", "00", "255", "25", "::", "xn--", "--",
	"é", "ß", "ſ", "\u212a", "İ", "ı", "ς", "σ", "Ω", "\u2126", "ا", "א", "٣", "۳", "१", "中", "あ", "ア", "\u30fb", "\u00b7", "\u0375", "\u05f3", "\u200c", "\u200d", "\u094d", "\u0300", "\u0345", "\u00ad",
	"ａ", "\uff0e", "。", "\uff61", "\u2028", "\u2029", "\ufeff", "😀", "𝟘",
}

// formatCorpus is how many strings each format is asked about; POLYMUX_FORMATS_N asks for more when hunting differences.
func formatCorpus() int {
	if n, err := strconv.Atoi(os.Getenv("POLYMUX_FORMATS_N")); err == nil {
		return n
	}
	return 700
}

func mutateFormat(random *rand.Rand, seed string) string {
	runes := []rune(seed)
	for range 1 + random.IntN(3) {
		at := random.IntN(len(runes) + 1)
		switch random.IntN(4) {
		case 0:
			if at < len(runes) {
				runes = append(runes[:at], runes[at+1:]...)
			}
		case 1:
			runes = append(runes[:at], append([]rune(formatAlphabet[random.IntN(len(formatAlphabet))]), runes[at:]...)...)
		case 2:
			if at < len(runes) {
				runes[at] = []rune(formatAlphabet[random.IntN(len(formatAlphabet))])[0]
			}
		default:
			runes = runes[:at]
		}
	}
	return string(runes)
}

// TestFormatsGolden is the oracle for the Rust server's string formats: it runs every pi-schema format over a corpus
// (the seeds, then random mutations of them) and compares the answers with the file the Rust unit test reads.
// POLYMUX_FORMATS_WRITE=1 rewrites the file.
//
//	go test -count=1 -tags sqlite_fts5 -run '^TestFormatsGolden$' ./apps/server/evals
func TestFormatsGolden(t *testing.T) {
	checks := formats.Formats()
	names := make([]string, 0, len(checks))
	for name := range checks {
		names = append(names, name)
	}
	sort.Strings(names)
	got := map[string][][2]any{}
	random := rand.New(rand.NewPCG(7, 11))
	for _, name := range names {
		seeds := formatSeeds[name]
		if len(seeds) == 0 {
			t.Fatalf("no seeds for %s", name)
		}
		seen := map[string]bool{}
		var corpus []string
		add := func(text string) {
			if !seen[text] {
				seen[text] = true
				corpus = append(corpus, text)
			}
		}
		for _, seed := range seeds {
			add(seed)
		}
		for len(corpus) < formatCorpus() {
			add(mutateFormat(random, seeds[random.IntN(len(seeds))]))
		}
		for _, text := range corpus {
			answer := 0
			if checks[name](text) {
				answer = 1
			}
			got[name] = append(got[name], [2]any{text, answer})
		}
	}
	encoded, err := json.Marshal(got)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join("..", "..", "rust", "server", "src", "octet", "codemode", "formats_golden.json")
	if os.Getenv("POLYMUX_FORMATS_WRITE") == "1" {
		if err := os.WriteFile(path, append(encoded, '\n'), 0o644); err != nil {
			t.Fatal(err)
		}
		return
	}
	saved, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(bytes.TrimSpace(saved), encoded) {
		t.Fatal("the file no longer matches pi-schema's answers; rewrite it with POLYMUX_FORMATS_WRITE=1")
	}
}
