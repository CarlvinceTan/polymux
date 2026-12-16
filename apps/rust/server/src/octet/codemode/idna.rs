//! pi-schema's internal idna package (schema/formats/internal/idna): the hostname and idn-hostname formats.

use regex::Regex;
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization as _;

fn class(cell: &'static OnceLock<Regex>, source: &str, c: char) -> bool {
    let mut buffer = [0u8; 4];
    cell.get_or_init(|| Regex::new(source).unwrap())
        .is_match(c.encode_utf8(&mut buffer))
}

macro_rules! property {
    ($name:ident, $source:expr) => {
        fn $name(c: char) -> bool {
            static CELL: OnceLock<Regex> = OnceLock::new();
            class(&CELL, $source, c)
        }
    };
}

property!(is_letter, r"^\p{L}$");
property!(is_decimal, r"^\p{Nd}$");
property!(is_nonspacing, r"^\p{Mn}$");
property!(is_spacing, r"^\p{Mc}$");
property!(is_enclosing, r"^\p{Me}$");
property!(is_greek, r"^\p{Script=Greek}$");
property!(is_hebrew, r"^\p{Script=Hebrew}$");
property!(
    is_japanese,
    r"^[\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Han}]$"
);
property!(
    is_arabic_letter,
    r"^[\p{Script=Arabic}\p{Script=Syriac}\p{Script=Thaana}\p{Script=Mandaic}]$"
);

fn is_combining_mark(c: char) -> bool {
    is_nonspacing(c) || is_spacing(c) || is_enclosing(c)
}

fn is_virama(c: char) -> bool {
    matches!(
        c as u32,
        0x094d
            | 0x09cd
            | 0x0a4d
            | 0x0acd
            | 0x0b4d
            | 0x0bcd
            | 0x0c4d
            | 0x0ccd
            | 0x0d3b
            | 0x0d3c
            | 0x0d4d
            | 0x0dca
            | 0x1b44
            | 0x1baa
            | 0x1bab
            | 0xa9c0
            | 0x11046
            | 0x1107f
            | 0x110b9
            | 0x11133
            | 0x11134
            | 0x111c0
            | 0x11235
            | 0x1134d
            | 0x11442
            | 0x114c2
            | 0x115bf
            | 0x1163f
            | 0x116b6
            | 0x11c3f
            | 0x11d44
            | 0x11d45
    )
}

fn is_disallowed(c: char) -> bool {
    matches!(
        c as u32,
        0x0640 | 0x07fa | 0x302e | 0x302f | 0x3031 | 0x3032 | 0x3033 | 0x3034 | 0x3035 | 0x303b
    )
}

fn is_contexto(c: char) -> bool {
    matches!(
        c as u32,
        0x00b7 | 0x0375 | 0x05f3 | 0x05f4 | 0x200c | 0x200d | 0x30fb
    )
}

fn is_pvalid_exception(c: char) -> bool {
    matches!(
        c as u32,
        0x00df | 0x03c2 | 0x06fd | 0x06fe | 0x0f0b | 0x3007
    )
}

fn is_permitted(c: char) -> bool {
    is_letter(c)
        || matches!(c, '-' | '+' | '.' | ',' | ':' | '/')
        || is_decimal(c)
        || is_nonspacing(c)
        || is_spacing(c)
        || is_contexto(c)
        || is_pvalid_exception(c)
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn is_ace_prefixed(label: &str) -> bool {
    let bytes = label.as_bytes();
    bytes.len() >= 4
        && bytes[2] == b'-'
        && bytes[3] == b'-'
        && matches!(bytes[0], b'x' | b'X')
        && matches!(bytes[1], b'n' | b'N')
}

/// The label without its ACE prefix, lower-cased as JavaScript does; false for a non-ASCII character that is not U+212A.
fn lower_ace_body(label: &str) -> Option<String> {
    let mut body = String::new();
    for c in label[4..].chars() {
        match c {
            'A'..='Z' => body.push(c.to_ascii_lowercase()),
            '\u{212a}' => body.push('k'),
            c if (c as u32) > 0x7f => return None,
            c => body.push(c),
        }
    }
    Some(body)
}

const BASE: f64 = 36.0;
const T_MIN: f64 = 1.0;
const T_MAX: f64 = 26.0;
const SKEW: f64 = 38.0;
const DAMP: f64 = 700.0;

fn to_int32(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    let m = x.trunc().rem_euclid(4294967296.0);
    m as u32 as i32
}

fn adapt(delta: f64, points: f64, first: bool) -> f64 {
    let mut delta = if first {
        (delta / DAMP).floor()
    } else {
        f64::from(to_int32(delta) >> 1)
    };
    delta += (delta / points).floor();
    let mut k = 0.0;
    while delta > (((BASE - T_MIN) * T_MAX) as i64 >> 1) as f64 {
        delta = (delta / (BASE - T_MIN)).floor();
        k += BASE;
    }
    k + ((BASE - T_MIN + 1.0) * delta / (delta + SKEW)).floor()
}

/// Decodes a lower-case punycode payload to its code points, or None where Pi's Decode throws.
fn decode(value: &str) -> Option<Vec<char>> {
    if !value.is_ascii() {
        return None;
    }
    let bytes = value.as_bytes();
    let mut output: Vec<f64> = Vec::new();
    let mut n = 128.0f64;
    let mut i = 0.0f64;
    let mut bias = 72.0f64;
    let delimiter = value.rfind('-');
    if let Some(at) = delimiter.filter(|at| *at > 0) {
        output.extend(bytes[..at].iter().map(|byte| f64::from(*byte)));
    }
    let mut at = delimiter.map_or(0, |at| at + 1);
    while at < bytes.len() {
        let previous = i;
        let mut w = 1.0f64;
        let mut k = BASE;
        loop {
            let ch = *bytes.get(at)?;
            at += 1;
            let digit = match ch {
                0x61..=0x7a => f64::from(ch - 0x61),
                0x30..=0x39 => f64::from(ch - 0x30) + 26.0,
                _ => return None,
            };
            i += digit * w;
            let t = if k <= bias {
                T_MIN
            } else if k >= bias + T_MAX {
                T_MAX
            } else {
                k - bias
            };
            if digit < t {
                break;
            }
            w *= BASE - t;
            k += BASE;
        }
        let length = (output.len() + 1) as f64;
        bias = adapt(i - previous, length, previous == 0.0);
        n += (i / length).floor();
        i %= length;
        let place = if i.is_nan() { 0 } else { i as usize };
        output.insert(place, n);
        i += 1.0;
    }
    let mut points = Vec::with_capacity(output.len());
    for cp in output {
        if cp.is_nan() || !(0.0..=1114111.0).contains(&cp) || cp != cp.floor() {
            return None;
        }
        points.push(cp as u32);
    }
    // A high surrogate followed by a low one is the supplementary code point they make; a lone one stays a surrogate.
    let mut merged: Vec<u32> = Vec::with_capacity(points.len());
    let mut index = 0;
    while index < points.len() {
        let cp = points[index];
        if (0xd800..=0xdbff).contains(&cp)
            && points
                .get(index + 1)
                .is_some_and(|next| (0xdc00..=0xdfff).contains(next))
        {
            merged.push(0x10000 + ((cp - 0xd800) << 10) + (points[index + 1] - 0xdc00));
            index += 2;
        } else {
            merged.push(cp);
            index += 1;
        }
    }
    // A surrogate is no permitted category and no ASCII, so it is carried as U+FFFD, which fails the same checks.
    Some(
        merged
            .into_iter()
            .map(|cp| char::from_u32(cp).unwrap_or('\u{fffd}'))
            .collect(),
    )
}

fn digit_char(digit: i64) -> char {
    if digit < 26 {
        (digit as u8 + 0x61) as char
    } else {
        ((digit - 26) as u8 + 0x30) as char
    }
}

/// The punycode payload of the code points.
fn encode(points: &[char]) -> String {
    let mut result = String::new();
    let mut basic = 0usize;
    for c in points {
        if (*c as u32) <= 0x7f {
            result.push(*c);
            basic += 1;
        }
    }
    if basic > 0 {
        result.push('-');
    }
    let (mut n, mut delta, mut bias) = (128i64, 0i64, 72i64);
    let mut handled = basic;
    while handled < points.len() {
        let m = points
            .iter()
            .map(|c| *c as i64)
            .filter(|cp| *cp >= n)
            .min()
            .unwrap_or(i64::MAX);
        delta += (m - n) * (handled as i64 + 1);
        n = m;
        for c in points {
            let cp = *c as i64;
            if cp < n {
                delta += 1;
            }
            if cp == n {
                let mut q = delta;
                let mut k = 36i64;
                loop {
                    let t = if k <= bias {
                        1
                    } else if k >= bias + 26 {
                        26
                    } else {
                        k - bias
                    };
                    if q < t {
                        break;
                    }
                    result.push(digit_char(t + (q - t) % (36 - t)));
                    q = (q - t) / (36 - t);
                    k += 36;
                }
                result.push(digit_char(q));
                bias = adapt(delta as f64, (handled + 1) as f64, handled == basic) as i64;
                delta = 0;
                handled += 1;
            }
        }
        delta += 1;
        n += 1;
    }
    result
}

fn is_ltr_allowed(class: Bidi) -> bool {
    matches!(class, Bidi::L | Bidi::En | Bidi::On | Bidi::Nsm)
}

fn is_rtl_allowed(class: Bidi) -> bool {
    matches!(
        class,
        Bidi::R | Bidi::Al | Bidi::An | Bidi::En | Bidi::On | Bidi::Nsm
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Bidi {
    On,
    L,
    R,
    Al,
    An,
    En,
    Nsm,
}

fn bidi_class(c: char) -> Bidi {
    let cp = c as u32;
    if c.is_ascii_digit() || (0x06f0..=0x06f9).contains(&cp) {
        Bidi::En
    } else if (0x0660..=0x0669).contains(&cp) {
        Bidi::An
    } else if is_nonspacing(c) {
        Bidi::Nsm
    } else if is_hebrew(c) {
        Bidi::R
    } else if is_arabic_letter(c) {
        Bidi::Al
    } else if is_letter(c) {
        Bidi::L
    } else {
        Bidi::On
    }
}

fn has_rtl(points: &[char]) -> bool {
    points
        .iter()
        .any(|c| matches!(bidi_class(*c), Bidi::R | Bidi::Al | Bidi::An))
}

fn satisfies_bidi(points: &[char]) -> bool {
    let mut rtl = false;
    let mut allowed: fn(Bidi) -> bool = is_ltr_allowed;
    let (mut en, mut an) = (false, false);
    let mut first = true;
    for c in points {
        let class = bidi_class(*c);
        if first {
            if !matches!(class, Bidi::L | Bidi::R | Bidi::Al) {
                return false;
            }
            rtl = matches!(class, Bidi::R | Bidi::Al);
            allowed = if rtl { is_rtl_allowed } else { is_ltr_allowed };
            first = false;
        }
        if !allowed(class) {
            return false;
        }
        match class {
            Bidi::En => en = true,
            Bidi::An => an = true,
            _ => {}
        }
    }
    !rtl || !en || !an
}

/// Decodes a punycode label to its Unicode form (if it is one) and reports whether the result is an RTL label.
fn has_bidi_chars(label: &str) -> bool {
    if is_ace_prefixed(label) {
        let Some(body) = lower_ace_body(label) else {
            return false;
        };
        let Some(decoded) = decode(&body) else {
            return false;
        };
        return has_rtl(&decoded);
    }
    has_rtl(&label.chars().collect::<Vec<_>>())
}

fn is_unicode_label(points: &[char]) -> bool {
    if points.iter().any(|c| (*c as u32) > 0x7f) && encode(points).len() + 4 > 63 {
        return false;
    }
    if has_rtl(points) && !satisfies_bidi(points) {
        return false;
    }
    let length = points.len();
    if length > 0 {
        if points[0] == '-' || points[length - 1] == '-' {
            return false;
        }
        if length >= 4 && points[2] == '-' && points[3] == '-' {
            return false;
        }
        if is_combining_mark(points[0]) {
            return false;
        }
    }
    let mut japanese = false;
    let mut katakana_dot = false;
    for (at, c) in points.iter().copied().enumerate() {
        if is_disallowed(c) || !is_permitted(c) {
            return false;
        }
        if is_japanese(c) {
            japanese = true;
        }
        let previous = at.checked_sub(1).map(|at| points[at]);
        let next = points.get(at + 1).copied();
        match c as u32 {
            0x00b7 => {
                if previous != Some('l') || next != Some('l') {
                    return false;
                }
            }
            0x0375 => {
                if !next.is_some_and(is_greek) {
                    return false;
                }
            }
            0x05f3 | 0x05f4 => {
                if !previous.is_some_and(is_hebrew) {
                    return false;
                }
            }
            0x200c => {
                // Only a preceding ASCII code point that is not a Virama is rejected.
                if !previous.is_some_and(|prev| !((prev as u32) < 0x80 && !is_virama(prev))) {
                    return false;
                }
            }
            0x200d => {
                if !previous.is_some_and(is_virama) {
                    return false;
                }
            }
            0x30fb => katakana_dot = true,
            _ => {}
        }
    }
    !katakana_dot || japanese
}

fn is_puny_label(label: &str) -> bool {
    if !is_ace_prefixed(label) {
        return false;
    }
    let Some(body) = lower_ace_body(label) else {
        return false;
    };
    // A payload that is only a hyphen, or starts with the delimiter, has no basic characters before it.
    if body.rfind('-') == Some(0) {
        return false;
    }
    let Some(decoded) = decode(&body) else {
        return false;
    };
    // A U-label needs at least one non-ASCII character.
    if !decoded.iter().any(|c| (*c as u32) > 0x7f) {
        return false;
    }
    is_unicode_label(&decoded)
}

fn is_ascii_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    // No leading or trailing hyphen, and no line terminator.
    if bytes.first() == Some(&b'-') || bytes.last() == Some(&b'-') {
        return false;
    }
    if label.chars().any(is_line_terminator) {
        return false;
    }
    // The third and fourth UTF-16 units are not both hyphens when the first two are not line terminators.
    let units: Vec<u16> = label.encode_utf16().take(4).collect();
    if units.len() >= 4 {
        let terminator =
            |unit: u16| char::from_u32(u32::from(unit)).is_some_and(is_line_terminator);
        if !(terminator(units[0])
            || terminator(units[1])
            || units[2] != u16::from(b'-')
            || units[3] != u16::from(b'-'))
        {
            return false;
        }
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
}

fn label_length_ok(label: &str) -> bool {
    let length = utf16_len(label);
    length > 0 && length <= 63
}

pub(super) fn is_hostname(value: &str) -> bool {
    let length = utf16_len(value);
    if length == 0 || length > 253 || value.ends_with('.') {
        return false;
    }
    value
        .split('.')
        .all(|label| label_length_ok(label) && (is_puny_label(label) || is_ascii_label(label)))
}

/// Maps fullwidth code points to ASCII, normalizes to NFC, drops what IDNA mapping ignores and turns full stop variants into ".".
fn normalize_hostname(value: &str) -> String {
    let mapped: String = value
        .chars()
        .map(|c| {
            let cp = c as u32;
            if (0xff01..=0xff5e).contains(&cp) {
                char::from_u32(cp - 0xfee0).unwrap_or(c)
            } else {
                c
            }
        })
        .collect();
    mapped
        .nfc()
        .filter_map(|c| match c as u32 {
            0x00ad | 0x034f | 0x180b..=0x180d | 0x200b | 0xfe00..=0xfe0f | 0xe0100..=0xe01ef => {
                None
            }
            0x3002 | 0xff0e | 0xff61 => Some('.'),
            _ => Some(c),
        })
        .collect()
}

pub(super) fn is_idn_hostname(value: &str) -> bool {
    if value.is_empty() || value.contains(' ') {
        return false;
    }
    let normalized = normalize_hostname(value);
    if utf16_len(&normalized) > 253 {
        return false;
    }
    let labels: Vec<&str> = normalized.split('.').collect();
    let bidi = labels.iter().any(|label| has_bidi_chars(label));
    labels.iter().all(|label| {
        label_length_ok(label)
            && (is_puny_label(label) || is_unicode_label(&label.chars().collect::<Vec<_>>()))
            && !(bidi && !satisfies_bidi(&label.chars().collect::<Vec<_>>()))
    })
}
