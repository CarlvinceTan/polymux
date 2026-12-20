//! Go's `wordsegmenter.Segments` (PiG internal/wordsegmenter): Unicode word rules with ICU's
//! tailoring, and ICU's Chinese/Japanese, Thai, Lao, Khmer and Burmese dictionary engines.
//! The dictionaries and tables come from ICU 78.3 and Unicode 17, as PiG ships them.

mod data;

use data::{COMPLEX_CONTEXT, UNHANDLED_SCRIPT, WORD_LIKE, WORD_RULE};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

static CJK: &[u8] = include_bytes!("words/cjk_dictionary.bin");
static THAI: &[u8] = include_bytes!("words/thai_dictionary.bin");
static LAO: &[u8] = include_bytes!("words/lao_dictionary.bin");
static KHMER: &[u8] = include_bytes!("words/khmer_dictionary.bin");
static BURMESE: &[u8] = include_bytes!("words/burmese_dictionary.bin");

const KANA_KANJI: u32 = 1;
const HANGUL: u32 = 2;
const DICTIONARY_CJK: u32 = 4;
const EXCLUDED: u32 = 8;
const EX_FM: u32 = 16;
const EXTEND_NUM_LET: u32 = 32;
const HEBREW: u32 = 64;

fn lookup(table: &[(u32, u32, u32)], r: u32) -> u32 {
    let at = table.partition_point(|entry| entry.1 < r);
    match table.get(at) {
        Some(entry) if entry.0 <= r => entry.2,
        _ => 0,
    }
}

fn word_rule_class(r: char) -> u32 {
    lookup(&WORD_RULE, r as u32)
}

fn complex_context(r: char) -> u32 {
    lookup(&COMPLEX_CONTEXT, r as u32)
}

fn unhandled_script(r: char) -> u32 {
    lookup(&UNHANDLED_SCRIPT, r as u32)
}

fn dictionary_character(r: char) -> bool {
    word_rule_class(r) & DICTIONARY_CJK != 0
}

fn utf16_length(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Whether a segment holds a word-like code point (ICU's rule status for one code point).
fn word_like(text: &str) -> bool {
    for r in text.chars() {
        if r.is_ascii() {
            if r.is_ascii_alphanumeric() {
                return true;
            }
            continue;
        }
        let at = WORD_LIKE.partition_point(|entry| entry.1 < r as u32);
        if WORD_LIKE.get(at).is_some_and(|entry| entry.0 <= r as u32) {
            return true;
        }
    }
    false
}

// ICU 18 letters, marks and numbers unassigned in Go's Unicode 17.
// Exclude before NFC and casing: new marks can reorder and new letters can fold to old ones.
fn unicode18(c: char) -> bool {
    matches!(c as u32,
        0x558 | 0x58b..=0x58c | 0x5c8..=0x5c9 | 0xb53..=0xb54 | 0x1ade..=0x1adf |
        0x1aec..=0x1af0 | 0x208f | 0x209d..=0x209f | 0xa7dd | 0xa7e2 | 0xab6c..=0xab6d |
        0x107bb..=0x107bf | 0x10ecb..=0x10ecf | 0x10ed9..=0x10eee | 0x10ef0..=0x10ef9 |
        0x11b0a | 0x11df0..=0x11df1 | 0x1246f | 0x12475..=0x1247f | 0x12550..=0x12686 |
        0x18cd6..=0x18cda | 0x18d1f..=0x18d20 | 0x18e00..=0x19191 | 0x191a0..=0x191d2 |
        0x1b123..=0x1b128 | 0x1b168 | 0x1d127..=0x1d128 | 0x1d250..=0x1d252 |
        0x1d25b..=0x1d25c | 0x1d25f | 0x1d280..=0x1d281 | 0x1d6a6 | 0x1df1f..=0x1df24 |
        0x1df2b..=0x1df81 | 0x1df90..=0x1df96 | 0x1dfcd..=0x1dfff | 0x2b81e | 0x3d000..=0x3fc3f)
}

pub(super) fn word_text(text: &str) -> String {
    use icu_properties::{
        CodePointMapData,
        props::{GeneralCategory, GeneralCategoryGroup},
    };

    let chars: Vec<char> = text
        .chars()
        .map(|c| if unicode18(c) { ' ' } else { c })
        .nfc()
        .collect();
    let mut split = String::with_capacity(text.len());
    for (i, &c) in chars.iter().enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            let prev = chars[i - 1];
            if prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase()
                    && chars.get(i + 1).is_some_and(char::is_ascii_lowercase))
            {
                split.push(' ');
            }
        }
        split.push(c);
    }

    let categories = CodePointMapData::<GeneralCategory>::new();
    let keep = GeneralCategoryGroup::Letter
        .union(GeneralCategoryGroup::Mark)
        .union(GeneralCategoryGroup::Number);
    let mut words = String::with_capacity(split.len());
    for c in split.to_lowercase().chars() {
        if keep.contains(categories.get(c)) {
            words.push(c);
        } else if !words.ends_with(' ') {
            words.push(' ');
        }
    }
    words
}

/// The text with ICU's word.txt tailoring applied through same-width representative characters.
fn tailored_word_rules(text: &str) -> String {
    text.chars()
        .map(|r| {
            let wide = r.len_utf8() == 4;
            if complex_context(r) & 8 != 0 {
                if wide { '\u{10400}' } else { '\u{a640}' }
            } else if word_rule_class(r) & EXCLUDED != 0 {
                if wide { '\u{20000}' } else { '\u{4e00}' }
            } else {
                r
            }
        })
        .collect()
}

fn join_word_rules(left: &str, right: &str) -> bool {
    let (Some(last), Some(first)) = (left.chars().next_back(), right.chars().next()) else {
        return false;
    };
    word_rule_class(last) & word_rule_class(first) & (KANA_KANJI | HANGUL) != 0
}

fn rule_word_like(text: &str) -> bool {
    let mut tail = text.len();
    while tail > 0 {
        let r = text[..tail].chars().next_back().unwrap();
        if word_rule_class(r) & EX_FM == 0 {
            break;
        }
        tail -= r.len_utf8();
    }
    if tail == 0 {
        return false;
    }
    let last = text[..tail].chars().next_back().unwrap();
    let size = last.len_utf8();
    let class = word_rule_class(last);
    if class & (HANGUL | EXTEND_NUM_LET) != 0 {
        return tail == text.len() && (class & HANGUL != 0 || tail > size);
    }
    if word_like(&text[tail - size..tail]) {
        return true;
    }
    if tail < text.len() {
        return false;
    }
    let mut previous = tail - size;
    while previous > 0 {
        let r = text[..previous].chars().next_back().unwrap();
        if word_rule_class(r) & EX_FM != 0 {
            previous -= r.len_utf8();
            continue;
        }
        return (last == '\'' && word_rule_class(r) & HEBREW != 0)
            || (previous == tail - last.len_utf8()
                && word_rule_class(r) & class & KANA_KANJI != 0);
    }
    false
}

/// The break-engine selection state ICU keeps on one break iterator.
#[derive(Default)]
struct Engines {
    cjk_on_stack: bool,
    unhandled: u32,
}

impl Engines {
    fn unhandled_handles(&self, r: char) -> bool {
        self.unhandled != 0 && unhandled_script(r) == self.unhandled
    }

    /// 1 to 4 for the Southeast Asian engines, 5 for the CJK engine, 0 for the unhandled one.
    fn engine_for(&mut self, r: char) -> u32 {
        let script = complex_context(r) & 7;
        if script != 0 {
            return script;
        }
        if dictionary_character(r) {
            if self.cjk_on_stack {
                return 5;
            }
            if !self.unhandled_handles(r) {
                self.cjk_on_stack = true;
                return 5;
            }
            return 0;
        }
        if !self.unhandled_handles(r) {
            self.unhandled = unhandled_script(r);
        }
        0
    }

    fn handles(&self, engine: u32, r: char) -> bool {
        match engine {
            0 => self.unhandled_handles(r),
            5 => dictionary_character(r),
            _ => complex_context(r) & 7 == engine,
        }
    }

    fn boundaries(&mut self, text: &str, visit: &mut dyn FnMut(usize)) {
        if text.len() <= 3 && utf16_length(text) <= 1 {
            return;
        }
        let mut i = 0;
        while i < text.len() {
            let r = text[i..].chars().next().unwrap();
            let first = r.len_utf8();
            let dictionary =
                complex_context(r) != 0 || word_rule_class(r) & (KANA_KANJI | HANGUL) != 0;
            if !dictionary {
                i += first;
                continue;
            }
            let engine = self.engine_for(r);
            let start = i;
            while i < text.len() {
                let r = text[i..].chars().next().unwrap();
                if !self.handles(engine, r) {
                    break;
                }
                i += r.len_utf8();
            }
            if i == start {
                i += first;
            }
            match engine {
                0 => {}
                5 => {
                    for boundary in cjk_boundaries(&text[start..i]) {
                        if start + boundary < i {
                            visit(start + boundary);
                        }
                    }
                }
                _ => sea_divide(&text[start..i], engine, &mut |boundary| {
                    visit(start + boundary)
                }),
            }
        }
    }
}

/// The segments of `text` with whether each is word-like, as Go's `Segments` yields them.
pub(super) fn segments(text: &str) -> Vec<(&str, bool)> {
    let tailored = tailored_word_rules(text);
    let mut pieces = Vec::new();
    let mut at = 0;
    for piece in tailored.split_word_bounds() {
        pieces.push((at, at + piece.len()));
        at += piece.len();
    }
    let mut out = Vec::new();
    let mut engines = Engines::default();
    let mut offset = 0;
    let mut k = 0;
    while k < pieces.len() {
        let (start, mut end) = pieces[k];
        k += 1;
        while k < pieces.len()
            && join_word_rules(&text[start..end], &text[pieces[k].0..pieces[k].1])
        {
            end = pieces[k].1;
            k += 1;
        }
        let part = &text[start..end];
        let like = rule_word_like(part);
        engines.boundaries(part, &mut |boundary| {
            out.push((&text[offset..start + boundary], like));
            offset = start + boundary;
        });
        out.push((&text[offset..end], like));
        offset = end;
    }
    out
}

fn u32_at(data: &[u8], offset: usize) -> usize {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap()) as usize
}

/// Go's `sort.Search`: the first index in `0..n` where `f` holds, or `n`.
fn search(n: usize, f: impl Fn(usize) -> bool) -> usize {
    let (mut low, mut high) = (0, n);
    while low < high {
        let middle = low + (high - low) / 2;
        if !f(middle) {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

fn cjk_word(index: usize) -> &'static [u8] {
    let count = u32_at(CJK, 0);
    let start = 4 + (count + 1) * 4 + count;
    &CJK[start + u32_at(CJK, 4 + index * 4)..start + u32_at(CJK, 8 + index * 4)]
}

fn cjk_matches(text: &str, offsets: &[usize], start: usize, visit: &mut dyn FnMut(usize, u32)) {
    let count = u32_at(CJK, 0);
    let (mut low, mut high) = (0, count);
    let mut length = 1;
    while length <= 20 && start + length < offsets.len() {
        let prefix = &text.as_bytes()[offsets[start]..offsets[start + length]];
        low += search(high - low, |i| cjk_word(low + i) >= prefix);
        high = low + search(high - low, |i| !cjk_word(low + i).starts_with(prefix));
        if low == high {
            return;
        }
        if cjk_word(low) == prefix {
            visit(length, u32::from(CJK[4 + (count + 1) * 4 + low]));
        }
        length += 1;
    }
}

fn katakana(r: char) -> bool {
    ('\u{30a1}'..='\u{30fe}').contains(&r) && r != '\u{30fb}'
        || ('\u{ff66}'..='\u{ff9f}').contains(&r)
}

/// ICU 78.3's `CjkBreakEngine::divideUpDictionaryRange` in word mode: NFKC mapping, weighted
/// shortest path, unknown-character cost and Katakana runs. Positions index the original text.
fn cjk_boundaries(text: &str) -> Vec<usize> {
    let normalized: String;
    let mut input_map: Option<Vec<usize>> = None;
    if text.nfkc().eq(text.chars()) {
        normalized = text.to_owned();
    } else {
        // Each fragment between points where normalization cannot change maps to its start.
        let whole: String = text.nfkc().collect();
        let starts: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
        let mut map = Vec::new();
        let mut builder = String::new();
        let mut from = 0;
        let valid = |at: usize| -> bool {
            let (head, tail) = text.split_at(starts.get(at).copied().unwrap_or(text.len()));
            let joined: String = head.nfkc().chain(tail.nfkc()).collect();
            joined == whole
        };
        for next in 1..=starts.len() {
            if next == starts.len() || valid(next) {
                let fragment: String = text
                    [starts[from]..starts.get(next).copied().unwrap_or(text.len())]
                    .nfkc()
                    .collect();
                for _ in fragment.chars() {
                    map.push(starts[from]);
                }
                builder.push_str(&fragment);
                from = next;
            }
        }
        map.push(text.len());
        normalized = builder;
        input_map = Some(map);
    }
    let mut offsets: Vec<usize> = normalized.char_indices().map(|(at, _)| at).collect();
    let chars: Vec<char> = normalized.chars().collect();
    offsets.push(normalized.len());
    let n = chars.len();
    const UNREACHABLE: u32 = u32::MAX;
    let mut best = vec![UNREACHABLE; n + 1];
    let mut previous = vec![usize::MAX; n + 1];
    best[0] = 0;
    let mut was_katakana = false;
    for (i, &r) in chars.iter().enumerate() {
        if best[i] == UNREACHABLE {
            continue;
        }
        let mut single = false;
        let mut consider =
            |length: usize, cost: u32, best: &mut Vec<u32>, previous: &mut Vec<usize>| {
                let next = i + length;
                let total = best[i].wrapping_add(cost);
                if total < best[next] {
                    best[next] = total;
                    previous[next] = i;
                }
            };
        let mut found = Vec::new();
        cjk_matches(&normalized, &offsets, i, &mut |length, cost| {
            found.push((length, cost))
        });
        for (length, cost) in found {
            if length == 1 {
                single = true;
            }
            consider(length, cost, &mut best, &mut previous);
        }
        if !single && !('\u{ac00}'..='\u{d7a3}').contains(&r) {
            consider(1, 255, &mut best, &mut previous);
        }
        let is_katakana = katakana(r);
        if !was_katakana && is_katakana {
            let mut length = 1;
            while i + length < n && length < 20 && katakana(chars[i + length]) {
                length += 1;
            }
            if length < 20 {
                const COSTS: [u32; 9] = [8192, 984, 408, 240, 204, 252, 300, 372, 480];
                let cost = COSTS.get(length).copied().unwrap_or(8192);
                consider(length, cost, &mut best, &mut previous);
            }
        }
        was_katakana = is_katakana;
    }
    let mut reversed = Vec::new();
    if best[n] == UNREACHABLE {
        reversed.push(n);
    } else {
        let mut i = n;
        while i > 0 {
            reversed.push(i);
            i = previous[i];
        }
    }
    let mut boundaries = Vec::new();
    let mut last = 0;
    for &index in reversed.iter().rev() {
        let position = match &input_map {
            Some(map) => map[index],
            None => offsets[index],
        };
        if position > last {
            boundaries.push(position);
            last = position;
        }
    }
    boundaries
}

/// ICU's `PossibleWord`: the three-position candidate cache of the Southeast Asian engines.
#[derive(Clone)]
struct PossibleWord {
    offset: isize,
    count: usize,
    prefix: usize,
    mark: isize,
    current: isize,
    lengths: [usize; 20],
}

impl PossibleWord {
    fn new() -> Self {
        Self {
            offset: -1,
            count: 0,
            prefix: 0,
            mark: 0,
            current: 0,
            lengths: [0; 20],
        }
    }

    fn candidates(
        &mut self,
        text: &[u32],
        pos: &mut usize,
        dictionary: &Dictionary,
        base: i64,
    ) -> usize {
        let start = *pos;
        if start as isize != self.offset {
            self.offset = start as isize;
            self.count = 0;
            self.prefix = 0;
            let (mut low, mut high) = (0, dictionary.count());
            for i in start..text.len() {
                let mut c = i64::from(text[i]) - base;
                match text[i] {
                    0x200c => c = 0xfe,
                    0x200d => c = 0xff,
                    _ => {}
                }
                self.prefix += 1;
                if c < 0 || (c > 0xfd && text[i] != 0x200c && text[i] != 0x200d) {
                    break;
                }
                let depth = i - start;
                let at = |index: usize| -> i64 {
                    let word = dictionary.word(index);
                    if word.len() <= depth {
                        -1
                    } else {
                        i64::from(word[depth])
                    }
                };
                low += search(high - low, |k| at(low + k) >= c);
                high = low + search(high - low, |k| at(low + k) > c);
                if low == high {
                    break;
                }
                if dictionary.word(low).len() == depth + 1 {
                    if self.count < self.lengths.len() {
                        self.lengths[self.count] = depth + 1;
                        self.count += 1;
                    }
                    if high - low == 1 {
                        break;
                    }
                }
            }
        }
        if self.count > 0 {
            *pos = start + self.lengths[self.count - 1];
        }
        self.current = self.count as isize - 1;
        self.mark = self.current;
        self.count
    }

    fn accept_marked(&self, pos: &mut usize) -> usize {
        let length = self.lengths[self.mark as usize];
        *pos = self.offset as usize + length;
        length
    }

    fn back_up(&mut self, pos: &mut usize) -> bool {
        if self.current <= 0 {
            return false;
        }
        self.current -= 1;
        *pos = self.offset as usize + self.lengths[self.current as usize];
        true
    }
}

struct Dictionary(&'static [u8]);

impl Dictionary {
    fn count(&self) -> usize {
        u32_at(self.0, 0)
    }

    fn word(&self, index: usize) -> &'static [u8] {
        let start = 4 + (self.count() + 1) * 4;
        &self.0[start + u32_at(self.0, 4 + index * 4)..start + u32_at(self.0, 8 + index * 4)]
    }
}

fn sea_begin_word(script: u32, r: u32) -> bool {
    match script {
        1 => (0x0e01..=0x0e2e).contains(&r) || (0x0e40..=0x0e44).contains(&r),
        2 => {
            (0x0e81..=0x0eae).contains(&r)
                || (0x0edc..=0x0edd).contains(&r)
                || (0x0ec0..=0x0ec4).contains(&r)
        }
        3 => (0x1780..=0x17b3).contains(&r),
        4 => (0x1000..=0x102a).contains(&r),
        _ => false,
    }
}

fn sea_end_word(script: u32, r: u32) -> bool {
    let Some(c) = char::from_u32(r) else {
        return false;
    };
    if complex_context(c) & 7 != script {
        return false;
    }
    match script {
        1 => r != 0x0e31 && !(0x0e40..=0x0e44).contains(&r),
        2 => !(0x0ec0..=0x0ec4).contains(&r),
        3 => r != 0x17d2,
        _ => true,
    }
}

fn sea_mark_best(
    words: &mut [PossibleWord; 3],
    found: usize,
    text: &[u32],
    pos: &mut usize,
    dictionary: &Dictionary,
    base: i64,
) {
    let (first, second, third) = (found % 3, (found + 1) % 3, (found + 2) % 3);
    if *pos >= text.len() {
        return;
    }
    loop {
        if words[second].candidates(text, pos, dictionary, base) > 0 {
            words[first].mark = words[first].current;
            if *pos >= text.len() {
                return;
            }
            loop {
                if words[third].candidates(text, pos, dictionary, base) > 0 {
                    words[first].mark = words[first].current;
                    return;
                }
                if !words[second].back_up(pos) {
                    break;
                }
            }
        }
        if !words[first].back_up(pos) {
            return;
        }
    }
}

/// ICU 78.3's four `divideUpDictionaryRange` implementations for Thai, Lao, Khmer and Burmese.
/// Offsets are bytes (every handled code point takes three) and leave out the range end.
fn sea_divide(text: &str, script: u32, visit: &mut dyn FnMut(usize)) {
    let chars: Vec<u32> = text.chars().map(|c| c as u32).collect();
    if chars.len() < 4 || (script == 1 && chars.len() == 4) {
        return;
    }
    let dictionary = Dictionary(match script {
        1 => THAI,
        2 => LAO,
        3 => KHMER,
        _ => BURMESE,
    });
    let base: i64 = match script {
        1 => 0xe00,
        2 => 0xe80,
        3 => 0x1780,
        _ => 0x1000,
    };
    let mut words = [
        PossibleWord::new(),
        PossibleWord::new(),
        PossibleWord::new(),
    ];
    let (mut found, mut pos) = (0usize, 0usize);
    let mark_set = |r: u32| -> bool {
        char::from_u32(r).is_some_and(|c| complex_context(c) & 16 != 0) || r == 0x20
    };
    while pos < chars.len() {
        let current = pos;
        let mut length = 0;
        let candidates = words[found % 3].candidates(&chars, &mut pos, &dictionary, base);
        if candidates > 0 {
            if candidates > 1 {
                sea_mark_best(&mut words, found, &chars, &mut pos, &dictionary, base);
            }
            length = words[found % 3].accept_marked(&mut pos);
            found += 1;
        }
        if pos < chars.len() && length < 3 {
            let next = words[found % 3].candidates(&chars, &mut pos, &dictionary, base);
            if next == 0 && (length == 0 || words[found % 3].prefix < 3) {
                loop {
                    let previous = chars[pos];
                    pos += 1;
                    if pos >= chars.len() {
                        break;
                    }
                    if sea_end_word(script, previous) && sea_begin_word(script, chars[pos]) {
                        let saved = pos;
                        let count =
                            words[(found + 1) % 3].candidates(&chars, &mut pos, &dictionary, base);
                        pos = saved;
                        if count > 0 {
                            break;
                        }
                    }
                }
                if length == 0 {
                    found += 1;
                }
                length = pos - current;
            } else {
                pos = current + length;
            }
        }
        while pos < chars.len() && mark_set(chars[pos]) {
            pos += 1;
            length += 1;
        }
        if script == 1 && pos < chars.len() && length > 0 {
            if words[found % 3].candidates(&chars, &mut pos, &dictionary, base) == 0 {
                let suffix = |r: u32| r == 0xe2f || r == 0xe46;
                if chars[pos] == 0xe2f && !suffix(chars[pos - 1]) {
                    pos += 1;
                    length += 1;
                }
                if pos < chars.len() && chars[pos] == 0xe46 && chars[pos - 1] != 0xe46 {
                    pos += 1;
                    length += 1;
                }
            } else {
                pos = current + length;
            }
        }
        if length > 0 && current + length < chars.len() {
            visit((current + length) * 3);
        }
    }
}
