//go:build unix

package evals

import (
	"bytes"
	"encoding/hex"
	"math/rand/v2"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
	"unicode"
	"unicode/utf8"

	"golang.org/x/text/collate"
	"golang.org/x/text/language"
	"golang.org/x/text/unicode/norm"
)

// The Rust server orders ls with its own port of x/text's collation (apps/rust/collate). These tests ask the
// Go collator and a copy of PiG's lowercasing the same questions and compare the answers with the Rust
// port's (its ls-collate example): the collation key of every code point, the lowercase of every code
// point, and the keys and ls order of 200,000 random names built from the characters where collation is
// hardest (combining marks, contractions, Hangul, non-Latin digits, symbols, U+FFFD).

// lsCollateTool builds (or takes from POLYMUX_LS_COLLATE) the Rust ls-collate example.
func lsCollateTool(t *testing.T) string {
	t.Helper()
	if path := os.Getenv("POLYMUX_LS_COLLATE"); path != "" {
		return path
	}
	cargo, err := exec.LookPath("cargo")
	if err != nil {
		t.Skip("set POLYMUX_LS_COLLATE or install cargo")
	}
	target := os.Getenv("CARGO_TARGET_DIR")
	if target == "" {
		target = filepath.Join(t.TempDir(), "target")
	}
	build := exec.Command(cargo, "build", "--release", "--locked", "--example", "ls-collate", "--manifest-path", "../../rust/collate/Cargo.toml")
	build.Env = append(os.Environ(), "CARGO_TARGET_DIR="+target)
	if out, err := build.CombinedOutput(); err != nil {
		t.Fatalf("cargo build: %v\n%s", err, out)
	}
	return filepath.Join(target, "release", "examples", "ls-collate")
}

// lsAsk runs the Rust tool in mode over names (hex-encoded in, one line out per name or index).
func lsAsk(t *testing.T, tool, mode string, names []string) []string {
	t.Helper()
	var in strings.Builder
	for _, name := range names {
		in.WriteString(hex.EncodeToString([]byte(name)))
		in.WriteByte('\n')
	}
	cmd := exec.Command(tool, mode)
	cmd.Stdin = strings.NewReader(in.String())
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("%s %s: %v\n%s", tool, mode, err, stderr.String())
	}
	return strings.Split(strings.TrimSuffix(string(out), "\n"), "\n")
}

// lsGoLower is jsstring.ToLower (PiG internal/jsstring/case.go), which cannot be imported from here.
func lsGoLower(s string) string {
	ascii := true
	for i := 0; i < len(s); i++ {
		ascii = ascii && s[i] < utf8.RuneSelf
	}
	if ascii {
		return strings.ToLower(s)
	}
	runes := []rune(s)
	out := make([]byte, 0, len(s))
	for i, r := range runes {
		switch r {
		case 0x0130:
			out = append(out, "i̇"...)
		case 0x03A3:
			if lsFinalSigma(runes, i) {
				out = utf8.AppendRune(out, 'ς')
			} else {
				out = utf8.AppendRune(out, 'σ')
			}
		default:
			out = utf8.AppendRune(out, unicode.ToLower(r))
		}
	}
	return string(out)
}

func lsFinalSigma(runes []rune, i int) bool {
	cased := func(r rune) bool {
		return unicode.IsUpper(r) || unicode.IsLower(r) || unicode.IsTitle(r) || unicode.Is(unicode.Other_Lowercase, r) || unicode.Is(unicode.Other_Uppercase, r)
	}
	ignorable := func(r rune) bool {
		switch r {
		case '\'', '.', ':', 0x00B7, 0x0387, 0x055F, 0x05F4, 0x2018, 0x2019, 0x2024, 0x2027, 0xFE13, 0xFE52, 0xFE55, 0xFF07, 0xFF0E, 0xFF1A:
			return true
		}
		return unicode.In(r, unicode.Mn, unicode.Me, unicode.Cf, unicode.Lm, unicode.Sk)
	}
	before := false
	for j := i - 1; j >= 0; j-- {
		if ignorable(runes[j]) {
			continue
		}
		before = cased(runes[j])
		break
	}
	if !before {
		return false
	}
	for j := i + 1; j < len(runes); j++ {
		if ignorable(runes[j]) {
			continue
		}
		return !cased(runes[j])
	}
	return true
}

// lsGoOrder is sortEntriesLikeLocaleCompare (PiG internal/codingagent/tools/ls.go): the index of every name in its
// sorted place, by collation key of the lowercase name, or, when one holds U+FFFD, by localecompare's CompareString.
func lsGoOrder(names []string) []int {
	type entry struct {
		index int
		lower string
		key   []byte
	}
	entries := make([]entry, len(names))
	replacement := false
	for i, name := range names {
		lower := lsGoLower(name)
		entries[i] = entry{index: i, lower: lower}
		replacement = replacement || strings.Contains(lower, "�")
	}
	collator := collate.New(language.Und)
	if replacement {
		tokens := strings.NewReplacer("�", "￿\t", "￿", "￿￿")
		slices.SortStableFunc(entries, func(a, b entry) int {
			return collator.CompareString(tokens.Replace(a.lower), tokens.Replace(b.lower))
		})
	} else {
		var buf collate.Buffer
		for i := range entries {
			entries[i].key = collator.KeyFromString(&buf, entries[i].lower)
		}
		slices.SortStableFunc(entries, func(a, b entry) int { return bytes.Compare(a.key, b.key) })
	}
	order := make([]int, len(entries))
	for i, e := range entries {
		order[i] = e.index
	}
	return order
}

func lsGoKeys(names []string) []string {
	collator := collate.New(language.Und)
	var buf collate.Buffer
	keys := make([]string, len(names))
	for i, name := range names {
		buf.Reset()
		keys[i] = hex.EncodeToString(collator.KeyFromString(&buf, name))
	}
	return keys
}

func lsCompare(t *testing.T, what string, names, want, got []string) {
	t.Helper()
	if len(want) != len(got) {
		t.Fatalf("%s: Go answered %d names, Rust %d", what, len(want), len(got))
	}
	bad := 0
	for i := range want {
		if want[i] != got[i] {
			if bad++; bad <= 8 {
				t.Errorf("%s: %+q (% x): Go %s, Rust %s", what, names[i], names[i], want[i], got[i])
			}
		}
	}
	if bad > 0 {
		t.Fatalf("%s: %d of %d differ", what, bad, len(want))
	}
}

func allCodePoints() []string {
	var names []string
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if r >= 0xD800 && r <= 0xDFFF {
			continue
		}
		names = append(names, string(r))
	}
	return names
}

// TestRustLsCollationEveryCodePoint compares the collation key and the lowercase of every one of the 1,112,064
// scalar values, and the order Go and Rust give all of them as one directory.
func TestRustLsCollationEveryCodePoint(t *testing.T) {
	tool := lsCollateTool(t)
	names := allCodePoints()
	lsCompare(t, "key", names, lsGoKeys(names), lsAsk(t, tool, "key", names))
	lower := make([]string, len(names))
	for i, name := range names {
		lower[i] = hex.EncodeToString([]byte(lsGoLower(name)))
	}
	lsCompare(t, "lowercase", names, lower, lsAsk(t, tool, "lower", names))
	// ls order of single-character names (lowercase ones, as the golden does and as ls weighs them).
	var groups []string
	for i := 0; i < len(names); i += 2000 {
		groups = append(groups, names[i:min(i+2000, len(names))]...)
	}
	var want []string
	for i := 0; i < len(groups); i += 2000 {
		for _, idx := range lsGoOrder(groups[i:min(i+2000, len(groups))]) {
			want = append(want, strconv.Itoa(i+idx))
		}
	}
	lsCompare(t, "sort", nil2(len(want)), want, lsAsk(t, tool, "sort", groups))
}

func nil2(n int) []string { return make([]string, n) }

// lsPools are the characters random names are drawn from.
func lsPools(t *testing.T, tool string) (all, starters, marks []rune, byClass map[uint8][]rune) {
	t.Helper()
	for _, line := range lsAskStarters(t, tool) {
		v, err := strconv.ParseUint(line, 16, 32)
		if err != nil {
			t.Fatal(err)
		}
		starters = append(starters, rune(v))
	}
	var pool []rune
	byClass = map[uint8][]rune{}
	add := func(lo, hi rune) {
		for r := lo; r <= hi; r++ {
			pool = append(pool, r)
		}
	}
	add(0x20, 0x7E)
	add(0xA0, 0x24F)
	add(0x370, 0x3FF)
	add(0x400, 0x52F)
	add(0x590, 0x6FF)
	add(0x900, 0xDFF)
	add(0xE00, 0xEFF) // Thai, Lao (prefix vowels reorder)
	add(0xF00, 0xFFF) // Tibetan
	add(0x1100, 0x11FF)
	add(0x1E00, 0x1FFF)
	add(0x2000, 0x2BFF)
	add(0x3000, 0x30FF)
	add(0xAC00, 0xAC40) // Hangul syllables
	add(0xD7A0, 0xD7A3)
	add(0xFB00, 0xFB4F)
	add(0xFE20, 0xFE6F)
	add(0xFF00, 0xFFEF)
	add(0x1D400, 0x1D7FF)
	add(0x4E00, 0x4E40)
	add(0x3400, 0x3420)
	add(0x20000, 0x20010)
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if r >= 0xD800 && r <= 0xDFFF {
			continue
		}
		s := string(r)
		switch {
		case norm.NFD.PropertiesString(s).LeadCCC() != 0 || unicode.Is(unicode.Mn, r) && r < 0x20000:
			marks = append(marks, r)
			if c := norm.NFD.PropertiesString(s).LeadCCC(); c != 0 {
				byClass[c] = append(byClass[c], r)
			}
		case unicode.Is(unicode.Nd, r) || unicode.Is(unicode.No, r):
			pool = append(pool, r)
		case r < 0x10000 && string(norm.NFKD.String(s)) != string(norm.NFD.String(s)) && r%7 == 0:
			pool = append(pool, r) // compatibility decompositions
		}
	}
	pool = append(pool, 0xFFFD, 0xFFFF, 0x130, 0x3A3, 0x3C2, 0x1E9E, 0x2126, 0x212A, 0x212B, 0x10FFFF, 0xE0001, 0xE0100, 0x34F, 0x200D)
	pool = append(pool, marks...)
	pool = append(pool, starters...)
	return pool, starters, marks, byClass
}

func lsAskStarters(t *testing.T, tool string) []string {
	out, err := exec.Command(tool, "starters").Output()
	if err != nil {
		t.Fatal(err)
	}
	return strings.Fields(string(out))
}

// lsRandomName draws a name that stresses collation: runs of starters and marks that form contractions, long
// strings of combining marks in and out of canonical order, mixed with ordinary characters.
func lsRandomName(random *rand.Rand, all, starters, marks []rune, byClass map[uint8][]rune, classes []uint8) string {
	pick := func(from []rune) rune { return from[random.IntN(len(from))] }
	var name []rune
	switch random.IntN(8) {
	case 0: // pure draw from everything
		for n := 1 + random.IntN(10); n > 0; n-- {
			name = append(name, pick(all))
		}
	case 1: // starters followed by marks
		for n := 1 + random.IntN(4); n > 0; n-- {
			name = append(name, pick(starters))
			for m := random.IntN(4); m > 0; m-- {
				name = append(name, pick(marks))
			}
		}
	case 2: // a few starters in a row (contractions of several code points)
		for n := 1 + random.IntN(6); n > 0; n-- {
			name = append(name, pick(starters))
		}
	case 3: // letters with marks between and after
		for n := 1 + random.IntN(5); n > 0; n-- {
			name = append(name, rune('a'+random.IntN(26)))
			for m := random.IntN(3); m > 0; m-- {
				name = append(name, pick(marks))
			}
			if random.IntN(3) == 0 {
				name = append(name, pick(all))
			}
		}
	case 4: // many marks: past the 30 non-starter segment limit now and then
		name = append(name, pick(starters))
		for n := 20 + random.IntN(30); n > 0; n-- {
			name = append(name, pick(marks))
		}
		name = append(name, pick(all))
	case 5: // a long run of combining marks of few classes, so reordering crosses the 30-element segment limit
		name = append(name, pick(starters))
		few := classes[random.IntN(len(classes)):]
		for n := 24 + random.IntN(16); n > 0; n-- {
			c := few[random.IntN(min(4, len(few)))]
			name = append(name, pick(byClass[c]))
		}
		name = append(name, pick(all))
	case 6: // strictly rising combining classes after a starter: the contraction matcher keeps scanning
		name = append(name, pick(starters))
		for _, c := range classes {
			if random.IntN(5) != 0 {
				name = append(name, pick(byClass[c]))
			}
		}
		name = append(name, pick(all))
	default: // ASCII file names with a few strays
		for n := 1 + random.IntN(10); n > 0; n-- {
			if random.IntN(8) == 0 {
				name = append(name, pick(all))
			} else {
				name = append(name, rune(0x20+random.IntN(0x5F)))
			}
		}
	}
	return string(name)
}

// TestRustLsCollationRandomNames compares keys (of the name and of its lowercase) and ls order for 200,000
// random names, plus every starter followed by every mark and every starter pair.
func TestRustLsCollationRandomNames(t *testing.T) {
	tool := lsCollateTool(t)
	all, starters, marks, byClass := lsPools(t, tool)
	var classes []uint8
	for c := range byClass {
		classes = append(classes, c)
	}
	slices.Sort(classes)
	random := rand.New(rand.NewPCG(2026, 12))
	var names []string
	for len(names) < 200000 {
		name := lsRandomName(random, all, starters, marks, byClass, classes)
		if name == "" || !utf8.ValidString(name) {
			continue
		}
		names = append(names, name)
		if random.IntN(10) == 0 { // near duplicates: other case, other normalisation form
			names = append(names, strings.ToUpper(name), norm.NFC.String(name), norm.NFD.String(name))
		}
	}
	// Pairs: every contraction starter with every mark and every other starter.
	for _, a := range starters {
		for _, b := range marks {
			names = append(names, string([]rune{a, b}))
		}
		for _, b := range starters {
			names = append(names, string([]rune{a, b}))
		}
	}
	t.Logf("%d names, %d contraction starters, %d marks", len(names), len(starters), len(marks))
	lsCompare(t, "key", names, lsGoKeys(names), lsAsk(t, tool, "key", names))
	lower := make([]string, len(names))
	lowerKey := make([]string, len(names))
	collator := collate.New(language.Und)
	var buf collate.Buffer
	for i, name := range names {
		l := lsGoLower(name)
		lower[i] = hex.EncodeToString([]byte(l))
		buf.Reset()
		lowerKey[i] = hex.EncodeToString(collator.KeyFromString(&buf, l))
	}
	lsCompare(t, "lowercase", names, lower, lsAsk(t, tool, "lower", names))
	lsCompare(t, "lowercase key", names, lowerKey, lsAsk(t, tool, "lower-key", names))
	var want []string
	for i := 0; i < len(names); i += 2000 {
		for _, idx := range lsGoOrder(names[i:min(i+2000, len(names))]) {
			want = append(want, strconv.Itoa(i+idx))
		}
	}
	got := lsAsk(t, tool, "sort", names)
	if !slices.Equal(want, got) {
		for i := range want {
			if want[i] != got[i] {
				t.Fatalf("ls order differs from position %d of %d: Go %s, Rust %s", i, len(want), want[i], got[i])
			}
		}
	}
	// A directory with U+FFFD in it sorts through localecompare; make sure groups of that kind were drawn.
	withReplacement := 0
	for i := 0; i < len(names); i += 2000 {
		for _, name := range names[i:min(i+2000, len(names))] {
			if strings.Contains(lsGoLower(name), "�") {
				withReplacement++
				break
			}
		}
	}
	if withReplacement == 0 {
		t.Fatal("no directory held U+FFFD, so the localecompare path was not exercised")
	}
}

// TestRustLsCollationTablesFresh fails when tables.bin no longer matches what lscollategen produces from this
// Go toolchain and x/text.
func TestRustLsCollationTablesFresh(t *testing.T) {
	cmd := exec.Command("go", "run", "./tools/lscollategen", "-check")
	cmd.Dir = ".."
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("%v\n%s", err, out)
	}
}
