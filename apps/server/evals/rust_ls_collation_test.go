//go:build unix

package evals

import (
	"bytes"
	"fmt"
	"math/rand/v2"
	"os"
	"slices"
	"strings"
	"testing"
	"unicode"

	"golang.org/x/text/collate"
	"golang.org/x/text/language"
)

// lsOrderGolden is where Go's ordering of single-character names is kept for
// the Rust server's own test, which has no Go to ask.
const (
	lsOrderGolden = "../../rust/server/src/octet/tools/ls-order.golden"
	lsNamesGolden = "../../rust/server/src/octet/tools/ls-names.golden"
)

// lsNames is a fixed set of file-name-like strings: ASCII, accented Latin and a
// few symbols, one to eight characters long, in the order they were drawn.
// U+0130 is left out: Go's strings.ToLower maps it to "i" where JavaScript's
// toLowerCase, which PiG's jsstring follows, gives "i" and a combining dot.
func lsNames() []string {
	alphabet := []rune("abcdefghijklmnopqrstuvwxyz0123456789 !#$%&'()+,-.;=@[]^_`{}~éèüñßæøåçı")
	random := rand.New(rand.NewPCG(7, 11))
	seen := map[string]bool{}
	var names []string
	for len(names) < 6000 {
		n := 1 + random.IntN(8)
		name := make([]rune, n)
		for i := range name {
			name[i] = alphabet[random.IntN(len(alphabet))]
		}
		if !seen[string(name)] {
			seen[string(name)] = true
			names = append(names, string(name))
		}
	}
	return names
}

// lsSorted orders names as PiG's ls does.
func lsSorted(names []string) []string {
	collator := collate.New(language.Und)
	var buf collate.Buffer
	type entry struct {
		name string
		key  []byte
	}
	sorted := make([]entry, len(names))
	for i, name := range names {
		sorted[i] = entry{name, collator.KeyFromString(&buf, strings.ToLower(name))}
	}
	slices.SortStableFunc(sorted, func(a, b entry) int { return bytes.Compare(a.key, b.key) })
	out := make([]string, len(sorted))
	for i, e := range sorted {
		out[i] = e.name
	}
	return out
}

// TestRustLsCollationGolden pins the order PiG's `ls` gives single-character
// names (golang.org/x/text/collate, root locale, on the lowercased name) and
// fails when the golden file no longer matches. UPDATE_LS_ORDER=1 rewrites it.
func TestRustLsCollationGolden(t *testing.T) {
	var names []string
	for r := rune(0x20); r <= 0x1FFFF; r++ {
		if r >= 0x7F && r < 0xA0 || r == 0xFFFD || r == '/' || r == 0 {
			continue
		}
		if !(unicode.IsGraphic(r) || unicode.Is(unicode.M, r)) {
			continue
		}
		if unicode.ToLower(r) != r {
			continue // the name is lowercased before it is weighed
		}
		names = append(names, string(r))
	}
	collator := collate.New(language.Und)
	var buf collate.Buffer
	type entry struct {
		name string
		key  []byte
	}
	sorted := make([]entry, len(names))
	for i, name := range names {
		sorted[i] = entry{name, collator.KeyFromString(&buf, name)}
	}
	slices.SortStableFunc(sorted, func(a, b entry) int { return bytes.Compare(a.key, b.key) })
	var out strings.Builder
	for _, e := range sorted {
		fmt.Fprintf(&out, "%X\n", []rune(e.name)[0])
	}
	names2 := strings.Join(lsSorted(lsNames()), "\n") + "\n"
	if os.Getenv("UPDATE_LS_ORDER") != "" {
		if err := os.WriteFile(lsOrderGolden, []byte(out.String()), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(lsNamesGolden, []byte(names2), 0o644); err != nil {
			t.Fatal(err)
		}
		return
	}
	if want, err := os.ReadFile(lsNamesGolden); err != nil || string(want) != names2 {
		t.Fatalf("Go's ls ordering of names changed (%v); run with UPDATE_LS_ORDER=1", err)
	}
	want, err := os.ReadFile(lsOrderGolden)
	if err != nil {
		t.Fatal(err)
	}
	if string(want) != out.String() {
		t.Fatal("Go's ls ordering changed; run with UPDATE_LS_ORDER=1 and re-pin the Rust residual set")
	}
}
