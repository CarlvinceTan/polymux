// Command lscollategen dumps the golang.org/x/text collation data behind PiG's ls ordering into the
// compact table the Rust server embeds (apps/rust/collate/src/tables.bin).
//
// The Go server orders directory entries by golang.org/x/text/collate (root locale, default options)
// over names lowercased by PiG's jsstring.ToLower. Rust has to reproduce both exactly, so this dumps
// everything the algorithm reads:
//
//   - the root trie, flattened to one collation element per code point (deduplicated 128-code-point blocks);
//   - the expansion, contraction-element and contraction-trie arrays, which x/text keeps unexported and
//     which are read from its tables.go source;
//   - the normalisation facts the contraction matcher asks of unicode/norm: lead and trail combining class
//     and the stream-safe count of leading non-starters of every code point;
//   - the NFKD decomposition of every code point whose element says "decompose";
//   - the Go unicode data jsstring.ToLower and the implicit-weight rule read: simple lowercase mapping,
//     Cased, Case_Ignorable and Ideographic.
//
// Run from apps/server: go run ./tools/lscollategen [-check]. -check fails when the committed table
// differs from what this Go toolchain and x/text version would produce.
package main

import (
	"bytes"
	"encoding/binary"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"regexp"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"

	"golang.org/x/text/unicode/norm"
)

const out = "../rust/collate/src/tables.bin"

func main() {
	check := flag.Bool("check", false, "compare with the committed table instead of writing it")
	flag.Parse()
	dir, err := exec.Command("go", "list", "-m", "-f", "{{.Dir}}", "golang.org/x/text").Output()
	if err != nil {
		fail(err)
	}
	src, err := os.ReadFile(strings.TrimSpace(string(dir)) + "/collate/tables.go")
	if err != nil {
		fail(err)
	}
	text := string(src)
	lookup := parseArray(text, "mainLookup")
	values := parseArray(text, "mainValues")
	expand := parseArray(text, "mainExpandElem")
	contractElem := parseArray(text, "mainContractElem")
	entries := parseArray(text, "mainCTEntries")
	lookupOffset, valuesOffset := undOffsets(text)

	trie := func(r rune) uint32 {
		var b [4]byte
		n := encode(b[:], r)
		return trieLookup(lookup, values, lookupOffset, valuesOffset, b[:n])
	}

	var w bytes.Buffer
	section := func(data []byte) {
		binary.Write(&w, binary.LittleEndian, uint32(len(data)))
		w.Write(data)
	}

	// Sections 0 and 1: block index and blocks of the flattened trie.
	const blockBits = 7
	var blocks [][]uint32
	seen := map[string]uint16{}
	var index []uint16
	for base := 0; base <= unicode.MaxRune; base += 1 << blockBits {
		block := make([]uint32, 1<<blockBits)
		for i := range block {
			block[i] = trie(rune(base + i))
		}
		key := fmt.Sprint(block)
		id, ok := seen[key]
		if !ok {
			id = uint16(len(blocks))
			seen[key] = id
			blocks = append(blocks, block)
		}
		index = append(index, id)
	}
	section(u16s(index))
	var flat []uint32
	for _, b := range blocks {
		flat = append(flat, b...)
	}
	section(u32s(flat))
	section(u32s(expand))
	section(u32s(contractElem))
	var ct []byte
	for i := 0; i+3 < len(entries); i += 4 {
		ct = append(ct, byte(entries[i]), byte(entries[i+1]), byte(entries[i+2]), byte(entries[i+3]))
	}
	section(ct)

	// Section 5: normalisation facts, one record per code point that has any.
	var props []uint32
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if r >= 0xD800 && r <= 0xDFFF {
			continue
		}
		p := norm.NFD.PropertiesString(string(r))
		lead, trail, nlead := p.LeadCCC(), p.TrailCCC(), leadingNonStarters(r)
		if lead|trail|nlead != 0 {
			props = append(props, uint32(r), uint32(lead)|uint32(trail)<<8|uint32(nlead)<<16)
		}
	}
	section(u32s(props))

	// Sections 6 and 7: NFKD decompositions of the code points whose element is "decompose" (>= 0xF0000000).
	var dec []uint32
	var pool []byte
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if r >= 0xD800 && r <= 0xDFFF || trie(r) < 0xF0000000 {
			continue
		}
		d := norm.NFKD.PropertiesString(string(r)).Decomposition()
		dec = append(dec, uint32(r), uint32(len(pool)), uint32(len(d)))
		pool = append(pool, d...)
	}
	section(u32s(dec))
	section(pool)

	// Section 8: jsstring.ToLower's per-code-point mapping.
	var lower []uint32
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if l := unicode.ToLower(r); l != r {
			lower = append(lower, uint32(r), uint32(l))
		}
	}
	section(u32s(lower))

	// Sections 9, 10 and 11: Cased and Case_Ignorable as jsstring defines them, and Ideographic.
	section(u32s(ranges(func(r rune) bool {
		return unicode.IsUpper(r) || unicode.IsLower(r) || unicode.IsTitle(r) || unicode.Is(unicode.Other_Lowercase, r) || unicode.Is(unicode.Other_Uppercase, r)
	})))
	section(u32s(ranges(func(r rune) bool {
		switch r {
		case '\'', '.', ':', 0x00B7, 0x0387, 0x055F, 0x05F4, 0x2018, 0x2019, 0x2024, 0x2027, 0xFE13, 0xFE52, 0xFE55, 0xFF07, 0xFF0E, 0xFF1A:
			return true
		}
		return unicode.In(r, unicode.Mn, unicode.Me, unicode.Cf, unicode.Lm, unicode.Sk)
	})))
	section(u32s(ranges(func(r rune) bool { return unicode.Is(unicode.Ideographic, r) })))

	if *check {
		have, err := os.ReadFile(out)
		if err != nil || !bytes.Equal(have, w.Bytes()) {
			fmt.Fprintln(os.Stderr, "apps/rust/collate/src/tables.bin is stale: run go run ./tools/lscollategen")
			os.Exit(1)
		}
		return
	}
	if err := os.WriteFile(out, w.Bytes(), 0o644); err != nil {
		fail(err)
	}
	fmt.Printf("%s: %d bytes, %d blocks\n", out, w.Len(), len(blocks))
}

func fail(err error) {
	fmt.Fprintln(os.Stderr, err)
	os.Exit(1)
}

// leadingNonStarters is the stream-safe count of leading non-starters unicode/norm keeps for r (unexported
// there), found the way FirstBoundary reveals it: a run of r overflows the 30 non-starter limit at rune
// index 30/n when each rune counts n, and a rune that counts 0 is a boundary at once.
func leadingNonStarters(r rune) uint8 {
	if norm.NFD.FirstBoundaryInString(string(r)+"a") == 0 {
		return 0
	}
	at := norm.NFD.FirstBoundaryInString(strings.Repeat(string(r), 40) + "a")
	for n := 1; n <= 3; n++ {
		if at >= 0 && at/utf8.RuneLen(r) == 30/n {
			return uint8(n)
		}
	}
	panic(fmt.Sprintf("U+%04X: unexpected leading non-starter probe %d", r, at))
}

func ranges(in func(rune) bool) []uint32 {
	var out []uint32
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if !in(r) {
			continue
		}
		if n := len(out); n > 0 && out[n-1] == uint32(r)-1 {
			out[n-1] = uint32(r)
			continue
		}
		out = append(out, uint32(r), uint32(r))
	}
	return out
}

func u16s(v []uint16) []byte {
	b := make([]byte, 0, 2*len(v))
	for _, x := range v {
		b = binary.LittleEndian.AppendUint16(b, x)
	}
	return b
}

func u32s(v []uint32) []byte {
	b := make([]byte, 0, 4*len(v))
	for _, x := range v {
		b = binary.LittleEndian.AppendUint32(b, x)
	}
	return b
}

// encode writes r in the UTF-8 shape the trie is indexed by, surrogates included.
func encode(b []byte, r rune) int {
	switch {
	case r < 0x80:
		b[0] = byte(r)
		return 1
	case r < 0x800:
		b[0], b[1] = 0xC0|byte(r>>6), 0x80|byte(r)&0x3F
		return 2
	case r < 0x10000:
		b[0], b[1], b[2] = 0xE0|byte(r>>12), 0x80|byte(r>>6)&0x3F, 0x80|byte(r)&0x3F
		return 3
	}
	b[0], b[1], b[2], b[3] = 0xF0|byte(r>>18), 0x80|byte(r>>12)&0x3F, 0x80|byte(r>>6)&0x3F, 0x80|byte(r)&0x3F
	return 4
}

// trieLookup is colltab.Trie.lookup over x/text's arrays for the root locale.
func trieLookup(lookup, values []uint32, lookupOffset, valuesOffset int, s []byte) uint32 {
	index0 := lookup[64*lookupOffset:]
	values0 := values[64*valuesOffset:]
	value := func(n uint32, b byte) uint32 { return values[int(n)<<6+int(b)] }
	c0 := s[0]
	switch {
	case c0 < 0x80:
		return values0[c0]
	case c0 < 0xC0:
		return 0
	case c0 < 0xE0:
		return value(index0[c0], s[1])
	case c0 < 0xF0:
		i := lookup[int(index0[c0])<<6+int(s[1])]
		return value(i, s[2])
	}
	i := lookup[int(index0[c0])<<6+int(s[1])]
	i = lookup[int(i)<<6+int(s[2])]
	return value(i, s[3])
}

var numberToken = regexp.MustCompile("^(?:0x[0-9a-fA-F]+|[0-9]+)$")

// parseArray reads the Go array literal named name, with or without "index: value" elements, into a flat
// slice (four numbers per element for the contraction entries).
func parseArray(text, name string) []uint32 {
	header := regexp.MustCompile(fmt.Sprintf("(?m)^var %s = \\[([0-9]+)\\][^\n]*\\{$", name))
	loc := header.FindStringSubmatchIndex(text)
	if loc == nil {
		fail(fmt.Errorf("array %s not found", name))
	}
	count, _ := strconv.Atoi(text[loc[2]:loc[3]])
	body := text[loc[1]:]
	body = body[:strings.Index(body, "\n}\n")]
	structured := strings.Contains(text[loc[0]:loc[1]], "struct")
	var flat []uint32
	next := 0
	set := map[int]uint32{}
	for _, line := range strings.Split(body, "\n") {
		line = strings.TrimSpace(line)
		if i := strings.Index(line, "//"); i >= 0 {
			line = strings.TrimSpace(line[:i])
		}
		if line == "" {
			continue
		}
		if structured {
			line = strings.Trim(line, "{},")
			for _, tok := range strings.Split(line, ",") {
				flat = append(flat, parseNumber(strings.TrimSpace(tok)))
			}
			continue
		}
		for _, elem := range strings.Split(line, ",") {
			elem = strings.TrimSpace(elem)
			if elem == "" {
				continue
			}
			if k, v, ok := strings.Cut(elem, ":"); ok {
				next = int(parseNumber(strings.TrimSpace(k)))
				elem = strings.TrimSpace(v)
			}
			set[next] = parseNumber(elem)
			next++
		}
	}
	if structured {
		if len(flat) != 4*count {
			fail(fmt.Errorf("%s: %d numbers, want %d", name, len(flat), 4*count))
		}
		return flat
	}
	out := make([]uint32, count)
	for i, v := range set {
		if i >= count {
			fail(fmt.Errorf("%s: index %d beyond %d", name, i, count))
		}
		out[i] = v
	}
	return out
}

func parseNumber(tok string) uint32 {
	if !numberToken.MatchString(tok) {
		fail(fmt.Errorf("unexpected token %q", tok))
	}
	v, err := strconv.ParseUint(tok, 0, 32)
	if err != nil {
		fail(err)
	}
	return uint32(v)
}

func undOffsets(text string) (lookupOffset, valuesOffset int) {
	m := regexp.MustCompile("(?s)\\{ // und\\s+lookupOffset: (0x[0-9a-f]+),\\s+valuesOffset: (0x[0-9a-f]+),").FindStringSubmatch(text)
	if m == nil {
		fail(fmt.Errorf("und locale offsets not found"))
	}
	l, _ := strconv.ParseInt(m[1], 0, 32)
	v, _ := strconv.ParseInt(m[2], 0, 32)
	return int(l), int(v)
}
