//! The order the Go server gives `ls`: golang.org/x/text/collate (root locale, default options)
//! over names lowercased the way PiG's jsstring.ToLower does, byte for byte.
//!
//! Go's tables are not ICU's (CLDR 23 and Unicode 6.2 weights, its own handling of combining marks), so
//! this is a port of x/text's collation element iterator and key builder running on the tables
//! `tables.bin`, which `go run ./tools/lscollategen` in `golang:apps/server` dumps from x/text itself.

use std::sync::OnceLock;

/// The dumped tables, as little-endian sections each prefixed by its byte length.
static BLOB: &[u8] = include_bytes!("tables.bin");

struct Tables {
    block_index: &'static [u8],
    blocks: &'static [u8],
    expand: &'static [u8],
    contract_elem: &'static [u8],
    contract_trie: &'static [u8],
    props: &'static [u8],
    decompose: &'static [u8],
    decompose_pool: &'static [u8],
    lower: &'static [u8],
    cased: &'static [u8],
    ignorable: &'static [u8],
    ideographic: &'static [u8],
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut rest = BLOB;
        let mut take = || {
            let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            let section = &rest[4..4 + len];
            rest = &rest[4 + len..];
            section
        };
        Tables {
            block_index: take(),
            blocks: take(),
            expand: take(),
            contract_elem: take(),
            contract_trie: take(),
            props: take(),
            decompose: take(),
            decompose_pool: take(),
            lower: take(),
            cased: take(),
            ignorable: take(),
            ideographic: take(),
        }
    })
}

fn u32_at(section: &[u8], index: usize) -> u32 {
    u32::from_le_bytes(section[4 * index..4 * index + 4].try_into().unwrap())
}

/// Number of u32 records of `width` words in a section.
fn records(section: &[u8], width: usize) -> usize {
    section.len() / (4 * width)
}

type Elem = u32;

const MAX_CE: Elem = 0xAFFF_FFFF;
const MAX_CONTRACT: Elem = 0xDFFF_FFFF;
const MAX_EXPAND: Elem = 0xEFFF_FFFF;
const CE_TYPE_MASK: Elem = 0xC000_0000;
const CE_TYPE_MASK_EXT: Elem = 0xE000_0000;
const CE_TYPE1: Elem = 0x4000_0000;
const CE_TYPE3_OR_4: Elem = 0x8000_0000;
const CE_TYPE4: Elem = 0xA000_0000;
const FIRST_NON_PRIMARY: Elem = 0x8000_0000;
const LAST_SPECIAL_PRIMARY: Elem = 0xA000_0000;
const PRIMARY_VALUE_MASK: Elem = 0x3FFF_FE00;
const PRIMARY_SHIFT: u32 = 9;
const DEFAULT_SECONDARY: u32 = 0x20;
const MIN_COMPACT_SECONDARY: u32 = DEFAULT_SECONDARY - 4;
const MAX_TERTIARY: u32 = 0x1F;
const MAX_COMBINING_CHARACTERS: usize = 30;
/// norm.MaxSegmentSize: the size of the buffer matchContraction keeps skipped non-starters in.
const MAX_SEGMENT_SIZE: usize = 128;

#[derive(PartialEq)]
enum CeType {
    Normal,
    Contraction,
    Expansion,
    Decompose,
}

fn ctype(ce: Elem) -> CeType {
    if ce <= MAX_CE {
        CeType::Normal
    } else if ce <= MAX_CONTRACT {
        CeType::Contraction
    } else if ce <= MAX_EXPAND {
        CeType::Expansion
    } else {
        CeType::Decompose
    }
}

fn ccc(ce: Elem) -> u8 {
    if ce & CE_TYPE3_OR_4 != 0 {
        if ce & CE_TYPE4 == CE_TYPE3_OR_4 {
            return (ce >> 16) as u8;
        }
        return (ce >> 20) as u8;
    }
    0
}

fn primary(ce: Elem) -> u32 {
    if ce >= FIRST_NON_PRIMARY {
        if ce > LAST_SPECIAL_PRIMARY {
            return 0;
        }
        return ce as u16 as u32;
    }
    (ce & PRIMARY_VALUE_MASK) >> PRIMARY_SHIFT
}

fn secondary(ce: Elem) -> u32 {
    match ce & CE_TYPE_MASK {
        CE_TYPE1 => ce as u8 as u32,
        0 => MIN_COMPACT_SECONDARY + ((ce >> 5) & 0xF),
        CE_TYPE3_OR_4 => {
            if ce < CE_TYPE4 {
                DEFAULT_SECONDARY
            } else {
                (ce >> 8) & 0xFFF
            }
        }
        _ => 0,
    }
}

fn tertiary(ce: Elem) -> u8 {
    if ce & CE_TYPE1 == 0 {
        if ce & CE_TYPE3_OR_4 == 0 {
            return (ce & 0x1F) as u8;
        }
        if ce & CE_TYPE4 == CE_TYPE4 {
            return ce as u8;
        }
        return ((ce >> 24) & 0x1F) as u8;
    } else if ce & CE_TYPE_MASK == CE_TYPE1 {
        return 2;
    }
    0
}

fn update_tertiary(mut ce: Elem, t: u8) -> Elem {
    let t = t as Elem;
    if ce & CE_TYPE_MASK == CE_TYPE1 {
        let mut nce = ce & PRIMARY_VALUE_MASK;
        nce |= ((ce as u8).wrapping_sub(MIN_COMPACT_SECONDARY as u8) as Elem) << 5;
        ce = nce;
    } else if ce & CE_TYPE_MASK_EXT == CE_TYPE3_OR_4 {
        ce &= !(MAX_TERTIARY << 24);
        return ce | (t << 24);
    } else {
        ce &= !MAX_TERTIARY;
    }
    ce | t
}

/// Decodes the first UTF-8 sequence of `b` like x/text's trie does for well-formed text: its code
/// point and byte length, or None when `b` ends inside it or is not well formed.
fn decode(b: &[u8]) -> Option<(u32, usize)> {
    let c0 = *b.first()?;
    let (len, init) = match c0 {
        0x00..=0x7F => return Some((c0 as u32, 1)),
        0xC0..=0xDF => (2, (c0 & 0x1F) as u32),
        0xE0..=0xEF => (3, (c0 & 0x0F) as u32),
        0xF0..=0xF7 => (4, (c0 & 0x07) as u32),
        _ => return None,
    };
    if b.len() < len {
        return None;
    }
    let mut r = init;
    for &c in &b[1..len] {
        if c & 0xC0 != 0x80 {
            return None;
        }
        r = r << 6 | (c & 0x3F) as u32;
    }
    Some((r, len))
}

/// colltab.Trie.lookup: the element of the first code point of `b` and the bytes it takes. Malformed
/// input weighs 0 over one byte and a truncated code point weighs 0 over none, as in Go.
fn trie_lookup(b: &[u8]) -> (Elem, usize) {
    let t = tables();
    match decode(b) {
        Some((r, len)) if r <= 0x10FFFF => {
            let block = u16::from_le_bytes(
                t.block_index[2 * (r as usize >> 7)..2 * (r as usize >> 7) + 2]
                    .try_into()
                    .unwrap(),
            ) as usize;
            (u32_at(t.blocks, block * 128 + (r as usize & 127)), len)
        }
        _ => {
            let c0 = b.first().copied().unwrap_or(0);
            let need = match c0 {
                0xC0..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF7 => 4,
                _ => 1,
            };
            if b.len() < need {
                (0, 0)
            } else {
                (0, 1)
            }
        }
    }
}

/// The code points that can start a contraction in the root table, for tests that want to probe them.
pub fn contraction_starters() -> Vec<u32> {
    (0..=0x10FFFFu32)
        .filter(|&r| {
            char::from_u32(r).is_some_and(|c| {
                let mut b = [0u8; 4];
                ctype(trie_lookup(c.encode_utf8(&mut b).as_bytes()).0) == CeType::Contraction
            })
        })
        .collect()
}

/// The Go unicode package's Ideographic, over the dumped ranges.
fn in_ranges(section: &[u8], r: u32) -> bool {
    let (mut lo, mut hi) = (0, records(section, 2));
    while lo < hi {
        let mid = (lo + hi) / 2;
        if r < u32_at(section, 2 * mid) {
            hi = mid;
        } else if r > u32_at(section, 2 * mid + 1) {
            lo = mid + 1;
        } else {
            return true;
        }
    }
    false
}

fn implicit_primary(r: u32) -> u32 {
    const COMMON: u32 = 0x10000;
    const RARE: u32 = 0x20000;
    const OTHER: u32 = 0x50000;
    if in_ranges(tables().ideographic, r) {
        if (0x4E00..=0x9FFF).contains(&r) || (0xF900..=0xFAFF).contains(&r) {
            return r + COMMON;
        }
        return r + RARE;
    }
    r + OTHER
}

/// What unicode/norm says about a code point that the contraction matcher asks.
#[derive(Clone, Copy, Default)]
struct Props {
    size: usize,
    lead_ccc: u8,
    trail_ccc: u8,
    leading_non_starters: u8,
}

/// norm.NFD.Properties for the first code point of `b`.
fn props(b: &[u8]) -> Props {
    let Some((r, size)) = decode(b) else {
        return Props {
            size: 1,
            ..Props::default()
        };
    };
    let t = tables();
    let (mut lo, mut hi) = (0, records(t.props, 2));
    while lo < hi {
        let mid = (lo + hi) / 2;
        let at = u32_at(t.props, 2 * mid);
        if r < at {
            hi = mid;
        } else if r > at {
            lo = mid + 1;
        } else {
            let packed = u32_at(t.props, 2 * mid + 1);
            return Props {
                size,
                lead_ccc: packed as u8,
                trail_ccc: (packed >> 8) as u8,
                leading_non_starters: (packed >> 16) as u8,
            };
        }
    }
    Props {
        size,
        ..Props::default()
    }
}

/// norm.NFD.FirstBoundary on a segment that starts at a code point boundary: where the next starter
/// (or the 31st non-starter) begins, or None when there is nothing to cut at. Where Go returns the end of
/// the text rather than -1 the cut changes nothing, so both are the whole text here.
fn first_boundary(b: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < b.len() && b[i] & 0xC0 == 0x80 {
        i += 1;
    }
    if i >= b.len() {
        return None;
    }
    let mut count = 0usize;
    loop {
        let info = props(&b[i..]);
        decode(&b[i..])?;
        count += info.leading_non_starters as usize;
        if count > MAX_COMBINING_CHARACTERS || info.leading_non_starters == 0 {
            return Some(i);
        }
        i += info.size;
        if i >= b.len() {
            return Some(b.len());
        }
    }
}

fn expansion(w: &mut Vec<Elem>, ce: Elem) {
    let t = tables();
    let i = ce as u16 as usize;
    let n = u32_at(t.expand, i) as usize;
    for k in 0..n {
        w.push(u32_at(t.expand, i + 1 + k));
    }
}

/// One state of x/text's contraction trie scanner (ctScanner).
struct Scanner<'a> {
    states: usize,
    s: &'a [u8],
    n: usize,
    index: usize,
    pindex: usize,
    done: bool,
}

impl Scanner<'_> {
    fn entry(&self, i: usize) -> [u8; 4] {
        let at = 4 * i;
        tables().contract_trie[at..at + 4].try_into().unwrap()
    }

    fn scan(&mut self, p: usize) -> usize {
        let mut pr = p;
        let mut p = p;
        let mut states = self.states;
        let mut n = self.n;
        let mut i = 0;
        while i < n && p < self.s.len() {
            let [l, h, en, ei] = self.entry(states + i);
            let c = self.s[p];
            if c >= l {
                if l == c {
                    p += 1;
                    if ei != 0xFF {
                        self.index = ei as usize;
                        self.pindex = p;
                    }
                    if en != 0 {
                        states += h as usize + n;
                        n = en as usize;
                        i = 0;
                        if p >= self.s.len() || self.s[p] & 0xC0 != 0x80 {
                            self.states = states;
                            self.n = n;
                            pr = p;
                        }
                    } else {
                        self.done = true;
                        return p;
                    }
                    continue;
                } else if en == 0 && c <= h {
                    p += 1;
                    self.done = true;
                    self.index = (c - l) as usize + ei as usize;
                    self.pindex = p;
                    return p;
                }
            }
            i += 1;
        }
        pr
    }
}

/// colltab.Table.matchContraction: the longest contraction at the start of `suffix`, which follows the
/// code point whose element is `ce`, possibly with non-starters skipped between its parts.
fn match_contraction(w: &mut Vec<Elem>, ce: Elem, suffix: &[u8]) -> usize {
    let t = tables();
    let n = (ce & 0xF) as usize;
    let index = ((ce >> 4) & 0xFFF) as usize;
    let offset = ((ce >> 16) & 0x1FFF) as usize;
    let mut scan = Scanner {
        states: index,
        s: suffix,
        n,
        index: 0,
        pindex: 0,
        done: false,
    };
    let mut buf = [0u8; MAX_SEGMENT_SIZE];
    let mut bufp = 0;
    let mut p = scan.scan(0);
    if !scan.done && p < suffix.len() && suffix[p] >= 0x80 {
        let mut p0 = p;
        let mut bufn = 0;
        let mut rune = props(&suffix[p..]);
        p += rune.size;
        if rune.lead_ccc != 0 {
            let mut prev_cc = rune.trail_ccc;
            if let Some(end) = first_boundary(&suffix[p..]) {
                scan.s = &suffix[..p + end];
            }
            while p < suffix.len() && !scan.done && suffix[p] >= 0x80 {
                rune = props(&suffix[p..]);
                let ccc = rune.lead_ccc;
                if ccc == 0 || prev_cc >= ccc {
                    break;
                }
                prev_cc = rune.trail_ccc;
                let pp = scan.scan(p);
                if pp != p {
                    let room = MAX_SEGMENT_SIZE - bufn;
                    let part = &suffix[p0..p];
                    let copied = part.len().min(room);
                    buf[bufn..bufn + copied].copy_from_slice(&part[..copied]);
                    bufn += copied;
                    if scan.pindex == pp {
                        bufp = bufn;
                    }
                    p = pp;
                    p0 = pp;
                } else {
                    p += rune.size;
                }
            }
        }
    }
    let (i, n) = (scan.index, scan.pindex);
    let ce = u32_at(t.contract_elem, i + offset);
    if ctype(ce) == CeType::Normal {
        w.push(ce);
    } else {
        expansion(w, ce);
    }
    let mut rest = &buf[..bufp];
    while !rest.is_empty() {
        let sz = append_next(w, rest);
        rest = &rest[sz..];
    }
    n
}

fn hangul_jamo(r: u32) -> Vec<u32> {
    let s = r - 0xAC00;
    let mut out = vec![0x1100 + s / 588, 0x1161 + (s % 588) / 28];
    if s % 28 != 0 {
        out.push(0x11A7 + s % 28);
    }
    out
}

fn encode_utf8(r: u32) -> Vec<u8> {
    char::from_u32(r)
        .map(|c| c.to_string().into_bytes())
        .unwrap_or_default()
}

/// colltab.Table.appendNext: the elements of the first code point of `b` (and of any contraction it
/// starts) appended to `w`; returns the bytes consumed.
fn append_next(w: &mut Vec<Elem>, b: &[u8]) -> usize {
    let (mut ce, mut sz) = trie_lookup(b);
    match ctype(ce) {
        CeType::Normal => {
            if ce == 0 {
                let r = decode(b).map(|(r, _)| r).unwrap_or(0xFFFD);
                if (0xAC00..=0xD7A3).contains(&r) {
                    for jamo in hangul_jamo(r) {
                        w.push(trie_lookup(&encode_utf8(jamo)).0);
                    }
                    return sz;
                }
                ce = (CE_TYPE1) | (implicit_primary(r) << PRIMARY_SHIFT) | DEFAULT_SECONDARY;
            }
            w.push(ce);
        }
        CeType::Expansion => expansion(w, ce),
        CeType::Contraction => {
            let n = match_contraction(w, ce, &b[sz..]);
            sz += n;
        }
        CeType::Decompose => {
            let (t1, t2) = (ce as u8, (ce >> 8) as u8);
            let i = w.len();
            let r = decode(b).map(|(r, _)| r).unwrap_or(0xFFFD);
            let mut nfkd = nfkd_of(r);
            while !nfkd.is_empty() {
                let p = append_next(w, nfkd);
                nfkd = &nfkd[p..];
            }
            w[i] = update_tertiary(w[i], t1);
            if i + 1 < w.len() {
                w[i + 1] = update_tertiary(w[i + 1], t2);
                for k in i + 2..w.len() {
                    w[k] = update_tertiary(w[k], MAX_TERTIARY as u8);
                }
            }
        }
    }
    sz
}

fn nfkd_of(r: u32) -> &'static [u8] {
    let t = tables();
    let (mut lo, mut hi) = (0, records(t.decompose, 3));
    while lo < hi {
        let mid = (lo + hi) / 2;
        let at = u32_at(t.decompose, 3 * mid);
        if r < at {
            hi = mid;
        } else if r > at {
            lo = mid + 1;
        } else {
            let off = u32_at(t.decompose, 3 * mid + 1) as usize;
            let len = u32_at(t.decompose, 3 * mid + 2) as usize;
            return &t.decompose_pool[off..off + len];
        }
    }
    &[]
}

/// colltab.Iter: converts text to collation elements in normalised order.
struct Iter<'a> {
    elems: Vec<Elem>,
    n: usize,
    text: &'a [u8],
    next: usize,
}

impl Iter<'_> {
    fn append_next(&mut self) -> bool {
        if self.next >= self.text.len() {
            return false;
        }
        let mut sz = append_next(&mut self.elems, &self.text[self.next..]);
        if sz == 0 {
            sz = 1;
        }
        self.next += sz;
        true
    }

    fn step(&mut self) -> bool {
        if self.n == self.elems.len() && !self.append_next() {
            return false;
        }
        let mut prev_ccc = ccc(*self.elems.last().unwrap());
        if prev_ccc == 0 {
            self.n = self.elems.len();
            return true;
        } else if ccc(self.elems[self.n]) == 0 {
            self.n += 1;
            while self.n < self.elems.len() && ccc(self.elems[self.n]) == 0 {
                self.n += 1;
            }
            return true;
        }
        loop {
            let p = self.elems.len();
            if !self.append_next() {
                break;
            }
            let c = ccc(self.elems[p]);
            if c == 0 || self.elems.len() - self.n > MAX_COMBINING_CHARACTERS {
                self.n = p;
                return true;
            } else if c < prev_ccc {
                self.reorder(p, c);
            } else {
                prev_ccc = c;
            }
        }
        let done = self.elems.len() != self.n;
        self.n = self.elems.len();
        done
    }

    /// Iter.doNorm: moves the block of elements added at `p` back to its place among the non-starters.
    fn reorder(&mut self, p: usize, c: u8) {
        let n = self.elems.len();
        let k = p;
        let mut p = p - 1;
        while p > self.n && c < ccc(self.elems[p - 1]) {
            p -= 1;
        }
        self.elems.extend_from_within(p..k);
        self.elems.copy_within(k.., p);
        self.elems.truncate(n);
    }
}

fn append_primary(key: &mut Vec<u8>, p: u32) {
    if p <= 0x7FFF {
        key.extend_from_slice(&[(p >> 8) as u8, p as u8]);
    } else {
        key.extend_from_slice(&[(p >> 16) as u8 | 0x80, (p >> 8) as u8, p as u8]);
    }
}

/// Collator.KeyFromString for collate.New(language.Und): primary weights, a 0 0 separator, secondary
/// weights, a 0 0 separator, then tertiary weights. Keys compare bytewise.
pub fn collation_key(s: &str) -> Vec<u8> {
    let mut iter = Iter {
        elems: Vec::new(),
        n: 0,
        text: s.as_bytes(),
        next: 0,
    };
    while iter.step() {}
    let mut key = Vec::new();
    for &e in &iter.elems {
        let p = primary(e);
        if p > 0 {
            append_primary(&mut key, p);
        }
    }
    key.extend_from_slice(&[0, 0]);
    for &e in &iter.elems {
        let w = secondary(e);
        if w > 0 {
            key.extend_from_slice(&[(w >> 8) as u8, w as u8]);
        }
    }
    key.extend_from_slice(&[0, 0]);
    for &e in &iter.elems {
        let w = tertiary(e);
        if w > 0 {
            key.push(w);
        }
    }
    key
}

fn is_cased(r: u32) -> bool {
    in_ranges(tables().cased, r)
}

fn is_case_ignorable(r: u32) -> bool {
    in_ranges(tables().ignorable, r)
}

fn is_final_sigma(runes: &[char], i: usize) -> bool {
    let mut before = false;
    for &r in runes[..i].iter().rev() {
        if is_case_ignorable(r as u32) {
            continue;
        }
        before = is_cased(r as u32);
        break;
    }
    if !before {
        return false;
    }
    for &r in &runes[i + 1..] {
        if is_case_ignorable(r as u32) {
            continue;
        }
        return !is_cased(r as u32);
    }
    true
}

/// PiG's jsstring.ToLower (String.prototype.toLowerCase): Go's simple lowercase mapping, U+0130 as "i"
/// and a combining dot, and the Final_Sigma rule, all on the Go toolchain's Unicode tables.
pub fn js_lower(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let t = tables();
    let runes: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (i, &r) in runes.iter().enumerate() {
        match r {
            '\u{130}' => out.push_str("i\u{307}"),
            '\u{3A3}' => out.push(if is_final_sigma(&runes, i) {
                'ς'
            } else {
                'σ'
            }),
            _ => {
                let (mut lo, mut hi) = (0, records(t.lower, 2));
                let mut mapped = r;
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let at = u32_at(t.lower, 2 * mid);
                    if (r as u32) < at {
                        hi = mid;
                    } else if (r as u32) > at {
                        lo = mid + 1;
                    } else {
                        mapped = char::from_u32(u32_at(t.lower, 2 * mid + 1)).unwrap_or(r);
                        break;
                    }
                }
                out.push(mapped);
            }
        }
    }
    out
}

/// localecompare's replacementCharacterLast: x/text weighs U+FFFD like a symbol where ICU puts it above
/// everything, so Go rewrites U+FFFD to U+FFFF and a tab and U+FFFF to two U+FFFF before weighing.
fn replacement_last(s: &str) -> String {
    s.replace('\u{FFFF}', "\u{FFFF}\u{FFFF}")
        .replace('\u{FFFD}', "\u{FFFF}\t")
}

/// Go's sortEntriesLikeLocaleCompare: names ordered by the collation key of their lowercase form,
/// stable. When a lowercase name holds U+FFFD Go compares through localecompare, which rewrites it.
pub fn sort_like_locale_compare(names: &mut [String]) {
    let lower: Vec<String> = names.iter().map(|name| js_lower(name)).collect();
    let replacement = lower.iter().any(|name| name.contains('\u{FFFD}'));
    let mut keyed: Vec<(Vec<u8>, usize)> = lower
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let key = if replacement {
                collation_key(&replacement_last(name))
            } else {
                collation_key(name)
            };
            (key, i)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    let original = names.to_vec();
    for (slot, (_, i)) in names.iter_mut().zip(keyed) {
        *slot = original[i].clone();
    }
}
