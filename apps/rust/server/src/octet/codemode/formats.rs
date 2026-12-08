//! Patterns and the string formats pi-schema checks (its `formats` entry point): every format of
//! schema/formats/index.go, ported from its typebox_*.go files and its internal idna package.

use super::{format_patterns as p, idna};
use regex::Regex;
use unicode_normalization::UnicodeNormalization as _;

/// Whether the text matches a schema pattern. Lookahead and backreferences compile; a pattern that still does not is
/// taken to match, so a schema this port cannot read never rejects a call Go would run.
pub(super) fn matches(pattern: &str, text: &str) -> bool {
    match fancy_regex::Regex::new(&ecmascript(pattern)) {
        Ok(re) => re.is_match(text).unwrap_or(true),
        Err(_) => true,
    }
}

const JS_SPACE: &str = "\\t\\n\\x0B\\x0C\\r \\u{a0}\\u{1680}\\u{2000}-\\u{200a}\\u{2028}\\u{2029}\\u{202f}\\u{205f}\\u{3000}\\u{feff}";
const JS_WORD: &str = "0-9A-Za-z_";

/// A pattern as ECMAScript reads it, spelled for the regex engine: `\d`, `\w`, `\s` and `\b` keep their ASCII and
/// JavaScript meanings, and `.` stops at every line terminator.
fn ecmascript(pattern: &str) -> String {
    let word = format!("[{JS_WORD}]");
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    let mut in_class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let Some(next) = chars.next() else {
                    out.push('\\');
                    break;
                };
                let (set, negated) = match next {
                    'd' => ("0-9".to_owned(), false),
                    'D' => ("0-9".to_owned(), true),
                    'w' => (JS_WORD.to_owned(), false),
                    'W' => (JS_WORD.to_owned(), true),
                    's' => (JS_SPACE.to_owned(), false),
                    'S' => (JS_SPACE.to_owned(), true),
                    'b' | 'B' if !in_class => {
                        let edge = if next == 'b' {
                            format!("(?:(?<={word})(?!{word})|(?<!{word})(?={word}))")
                        } else {
                            format!("(?:(?<={word})(?={word})|(?<!{word})(?!{word}))")
                        };
                        out.push_str(&edge);
                        continue;
                    }
                    other => {
                        out.push('\\');
                        out.push(other);
                        continue;
                    }
                };
                match (in_class, negated) {
                    (true, false) => out.push_str(&set),
                    (false, false) => out.push_str(&format!("[{set}]")),
                    (false, true) => out.push_str(&format!("[^{set}]")),
                    (true, true) => {
                        out.push('\\');
                        out.push(next);
                    }
                }
            }
            '[' if !in_class => {
                if chars.peek() == Some(&']') {
                    chars.next();
                    out.push_str("(?!)");
                } else if chars.clone().take(2).collect::<String>() == "^]" {
                    chars.next();
                    chars.next();
                    out.push_str("(?s:.)");
                } else {
                    in_class = true;
                    out.push('[');
                    if chars.peek() == Some(&'^') {
                        out.push(chars.next().unwrap_or('^'));
                    }
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            '.' if !in_class => out.push_str("[^\\n\\r\\u{2028}\\u{2029}]"),
            other => out.push(other),
        }
    }
    out
}

/// A pattern compiled once. A pattern that does not compile is a bug in this file, and the unit test below compiles every one.
fn compiled(pattern: &'static str) -> &'static Regex {
    static CACHE: std::sync::Mutex<Vec<(usize, &'static Regex)>> =
        std::sync::Mutex::new(Vec::new());
    let key = pattern.as_ptr() as usize;
    let mut cache = CACHE.lock().unwrap();
    if let Some((_, re)) = cache.iter().find(|(at, _)| *at == key) {
        return re;
    }
    let re = regex::RegexBuilder::new(pattern)
        .size_limit(64 << 20)
        .build()
        .unwrap_or_else(|error| panic!("format pattern {pattern}: {error}"));
    let re: &'static Regex = Box::leak(Box::new(re));
    cache.push((key, re));
    re
}

/// Go's lazyregexp.New: the pattern as written.
fn re(pattern: &'static str, text: &str) -> bool {
    compiled(pattern).is_match(text)
}

/// Go's lazyregexp.NewJSIgnoreCase: the pattern is in lower case, and the text's ASCII letters are lower-cased.
fn re_js(pattern: &'static str, text: &str) -> bool {
    compiled(pattern).is_match(&text.to_ascii_lowercase())
}

fn digits(text: &str) -> usize {
    text.parse().unwrap_or(0)
}

fn is_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !text
        .chars()
        .enumerate()
        .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return false;
    }
    let (year, month, day) = (digits(&text[..4]), digits(&text[5..7]), digits(&text[8..]));
    if !(1..=12).contains(&month) {
        return false;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let limit = [
        0,
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ][month];
    (1..=limit).contains(&day)
}

fn is_time(text: &str) -> bool {
    let Some(caps) = Regex::new(
        r"^([0-9]{2}):([0-9]{2}):([0-9]{2})(?:\.[0-9]+)?(?:([Zz])|([+-])([0-9]{2}):([0-9]{2}))?$",
    )
    .ok()
    .and_then(|re| re.captures(text)) else {
        return false;
    };
    if caps.get(4).is_none() && caps.get(5).is_none() {
        return false;
    }
    let part = |i: usize| caps.get(i).map_or(0, |m| digits(m.as_str()));
    let (hour, minute, second) = (part(1), part(2), part(3));
    if hour > 23 || minute > 59 || second > 60 {
        return false;
    }
    let (zone_hour, zone_minute) = (part(6), part(7));
    if caps.get(5).is_some() && (zone_hour > 23 || zone_minute > 59) {
        return false;
    }
    if second < 60 {
        return true;
    }
    let sign: i64 = if caps.get(5).is_some_and(|m| m.as_str() == "-") {
        -1
    } else {
        1
    };
    let total = (hour * 60 + minute) as i64 - sign * (zone_hour * 60 + zone_minute) as i64;
    (total % 1440 + 1440) % 1440 == 1439
}

fn is_date_time(text: &str) -> bool {
    let Some(at) = text.find(['T', 't']) else {
        return false;
    };
    if text[at + 1..].contains(['T', 't']) {
        return false;
    }
    is_date(&text[..at]) && is_time(&text[at + 1..])
}

/// Node's URL.canParse (ada 4): an ASCII domain is only lower-cased, so an "xn--" label in it is never decoded or
/// rejected, where the url crate runs UTS #46 over it. The prefix is renamed in an ASCII authority before parsing.
fn parses_as_url(text: &str, base: Option<&url::Url>) -> bool {
    // The parser drops tabs and newlines wherever they are.
    let mut text: String = text
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    // A base with a special scheme ignores slashes beyond the second of a relative reference.
    let slashes = text.chars().take_while(|c| matches!(c, '/' | '\\')).count();
    if base.is_some() && slashes >= 3 {
        text = format!("//{}", text.trim_start_matches(['/', '\\']));
    }
    let start = match text.find(':') {
        Some(at)
            if text[..at]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
                && at > 0 =>
        {
            at + 1
        }
        _ => 0,
    };
    let rest = &text[start..];
    let begin = start + (rest.len() - rest.trim_start_matches(['/', '\\']).len());
    let tail = &text[begin..];
    let end = begin + tail.find(['/', '\\', '?', '#']).unwrap_or(tail.len());
    let authority = &text[begin..end];
    if authority.is_ascii() && authority.to_ascii_lowercase().contains("xn--") {
        let lower = authority.to_ascii_lowercase();
        let mut renamed = String::new();
        let mut at = 0;
        while let Some(found) = lower[at..].find("xn--") {
            renamed.push_str(&authority[at..at + found]);
            renamed.push_str("xx--");
            at += found + 4;
        }
        renamed.push_str(&authority[at..]);
        text = format!("{}{renamed}{}", &text[..begin], &text[end..]);
    }
    url::Url::options().base_url(base).parse(&text).is_ok()
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Go's IsIPv6 and the formats beside it.
fn is_iri(text: &str) -> bool {
    if text
        .bytes()
        .any(|byte| byte <= 0x20 || b"<>^`{|}\\".contains(&byte))
        || bad_percent(text)
    {
        return false;
    }
    parses_as_url(&narrow_ip_future(text), None)
}

/// A "%" not followed by two hexadecimal digits.
fn bad_percent(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.iter().enumerate().any(|(at, byte)| {
        *byte == b'%'
            && (at + 2 >= bytes.len()
                || !bytes[at + 1].is_ascii_hexdigit()
                || !bytes[at + 2].is_ascii_hexdigit())
    })
}

/// The WHATWG URL parser rejects IPvFuture literals, which RFC 3987 allows, so the first one is read as [::1].
fn narrow_ip_future(text: &str) -> String {
    if utf16_len(text) < 2048 {
        static FUTURE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let future = FUTURE.get_or_init(|| Regex::new(r"\[[vV][0-9a-fA-F]+\.[^\]]+\]").unwrap());
        if let Some(found) = future.find(text) {
            return format!("{}[::1]{}", &text[..found.start()], &text[found.end()..]);
        }
    }
    text.to_owned()
}

fn is_iri_reference(text: &str) -> bool {
    if text
        .bytes()
        .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\\')
        || bad_percent(text)
    {
        return false;
    }
    // A scheme-like prefix followed by "//" without a colon, such as "httpx//example.com".
    let bytes = text.as_bytes();
    if bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        let end = bytes
            .iter()
            .skip(1)
            .position(|byte| !(byte.is_ascii_alphanumeric() || b"+-.".contains(byte)))
            .map_or(bytes.len(), |at| at + 1);
        if bytes[end..].starts_with(b"//") {
            return false;
        }
    }
    let Ok(base) = url::Url::parse("http://example.com") else {
        return false;
    };
    parses_as_url(text, Some(&base))
}

/// Whether the format is satisfied; None for a format that is not checked here.
pub(super) fn valid(name: &str, text: &str) -> Option<bool> {
    Some(match name {
        "date" => is_date(text),
        "time" => is_time(text),
        "date-time" => is_date_time(text),
        "duration" => re(p::DURATION, text),
        "email" => re_js(p::EMAIL, text),
        "hostname" => idna::is_hostname(text),
        "idn-email" => re(p::IDN_EMAIL, &text.nfc().collect::<String>()),
        "idn-hostname" => idna::is_idn_hostname(text),
        "ipv4" => re(p::IPV4, text),
        "ipv6" => re_js(p::IPV6, text),
        "iri" => is_iri(text),
        "iri-reference" => is_iri_reference(text),
        "json-pointer" => re(p::JSON_POINTER, text),
        "json-pointer-uri-fragment" => re_js(p::JSON_POINTER_URI_FRAGMENT, text),
        "regex" => super::ecma::valid(text),
        "relative-json-pointer" => re(p::RELATIVE_JSON_POINTER, text),
        "uri" => re_js(p::URI, text),
        "uri-reference" => re_js(p::URI_REFERENCE, text),
        "uri-template" => re_js(p::URI_TEMPLATE, text),
        "url" => parses_as_url(text, None),
        "uuid" => re_js(p::UUID, text),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every answer pi-schema gives over a corpus of seeds and their mutations (the Go test TestFormatsGolden writes it).
    #[test]
    fn answers_match_pi_schema() {
        let golden: std::collections::BTreeMap<String, Vec<(String, u8)>> =
            serde_json::from_str(include_str!("formats_golden.json")).unwrap();
        let mut wrong = Vec::new();
        for (format, cases) in &golden {
            for (text, want) in cases {
                let got = valid(format, text).unwrap_or_else(|| panic!("no check for {format}"));
                if got != (*want == 1) {
                    wrong.push(format!("{format} {text:?}: Go {} Rust {got}", *want == 1));
                }
            }
        }
        let mut shown: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        let mut lines = Vec::new();
        for line in &wrong {
            let name = line.split(' ').next().unwrap_or("");
            let count = shown.entry(name).or_default();
            *count += 1;
            if *count <= 12 {
                lines.push(line.clone());
            }
        }
        assert!(
            wrong.is_empty(),
            "{} differ: {shown:?}\n{}",
            wrong.len(),
            lines.join("\n")
        );
    }

    #[test]
    fn patterns_read_as_ecmascript() {
        assert!(matches("^\\d+$", "123") && !matches("^\\d+$", "\u{663}"));
        assert!(!matches("^\\w+$", "ñ") && matches("^a\\sb$", "a\u{a0}b"));
        assert!(matches("\\bfoo\\b", "éfoo") && !matches("^a.b$", "a\u{2028}b"));
    }

    /// `re` panics on a pattern that does not compile, so a bad copy fails here and not as a silent rejection.
    #[test]
    fn every_pattern_compiles() {
        for pattern in [
            p::EMAIL,
            p::IPV4,
            p::IPV6,
            p::UUID,
            p::URI,
            p::URI_REFERENCE,
            p::URI_TEMPLATE,
            p::DURATION,
            p::JSON_POINTER,
            p::JSON_POINTER_URI_FRAGMENT,
            p::RELATIVE_JSON_POINTER,
            p::IDN_EMAIL,
        ] {
            compiled(pattern);
        }
    }
}
