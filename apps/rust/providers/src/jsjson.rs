//! The JSON PiG's credential codec reads and writes.
//!
//! The Go layer is a v2-style codec: decoded strings keep their UTF-16 identity
//! (a lone surrogate escape stays one code unit), and its writers escape HTML
//! characters. PiG then rewrites stored entries with `JSON.parse`/
//! `JSON.stringify` semantics. This module carries those shapes:
//!
//! - `parse`: a decoded tree with JavaScript's object order (a repeated key
//!   keeps its first position and its last value) and strings as WTF-8 text.
//! - `canonicalize`: `JSON.stringify(JSON.parse(text))` (object order kept,
//!   numbers written in JavaScript form, HTML characters escaped).
//! - `object_entries` and `write_ordered`: read and re-lay an object while
//!   every value stays the exact bytes it was written with.
//!
//! Text is `Vec<u8>` holding UTF-8 or, for a lone surrogate, its three-byte
//! WTF-8 form; `quote` writes such a unit back as an escape.

use std::collections::BTreeMap;

/// Text as the codec holds it: UTF-8 bytes, plus lone UTF-16 surrogates in
/// their three-byte WTF-8 form.
pub type Text = Vec<u8>;

/// A JSON value as the credential codec decodes one: a number stays the token
/// it was written as, so a rewrite can keep it exactly.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    /// The token as written, with the document's own spelling.
    Number(String),
    Str(Text),
    Array(Vec<Value>),
    Object(Object),
}

/// A JSON object keeping the order JSON.parse gives one: a repeated key holds
/// its first position and its last value; integer-like keys come first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Object {
    keys: Vec<Text>,
    at: BTreeMap<Text, usize>,
    values: Vec<Value>,
}

impl Object {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn keys(&self) -> &[Text] {
        &self.keys
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn contains(&self, key: &[u8]) -> bool {
        self.at.contains_key(key)
    }

    pub fn get(&self, key: &[u8]) -> Option<&Value> {
        self.at.get(key).map(|index| &self.values[*index])
    }

    pub fn insert(&mut self, key: Text, value: Value) {
        match self.at.get(&key) {
            Some(index) => self.values[*index] = value,
            None => {
                self.at.insert(key.clone(), self.keys.len());
                self.keys.push(key);
                self.values.push(value);
            }
        }
    }

    pub fn remove(&mut self, key: &[u8]) -> bool {
        let Some(index) = self.at.remove(key) else {
            return false;
        };
        self.keys.remove(index);
        self.values.remove(index);
        for slot in self.at.values_mut() {
            if *slot > index {
                *slot -= 1;
            }
        }
        true
    }
}

/// Reads JSON text the way the credential codec's decoder does, with Go's
/// error wording.
pub fn parse(text: &str) -> Result<Value, String> {
    let bytes = text.as_bytes();
    let mut state = Parser { bytes, at: 0 };
    state.space();
    let value = state.value(0)?;
    state.space();
    if state.at != bytes.len() {
        return Err(format!(
            "invalid character {:?} after top-level value",
            char_at(bytes, state.at)
        ));
    }
    Ok(value)
}

/// `jsonstringify.Canonicalize`: `JSON.parse` then `JSON.stringify`.
pub fn canonicalize(text: &str) -> Result<String, String> {
    let value = parse(text.trim())?;
    render(&value).ok_or_else(|| "canonicalize failed".to_owned())
}

fn render(value: &Value) -> Option<String> {
    Some(match value {
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        // JSON.stringify writes a value too large for a double as null, and
        // negative zero as zero.
        Value::Number(text) => match parse_float(text).ok() {
            Some(number) if number.is_finite() => js_number_string(number),
            _ => "null".to_owned(),
        },
        Value::Str(text) => quote(text),
        Value::Array(items) => {
            let mut out = String::from('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&render(item)?);
            }
            out.push(']');
            out
        }
        Value::Object(object) => {
            // JSON.stringify keeps a parsed object's own key order, which the
            // parser already gave JavaScript's shape.
            let mut out = String::from('{');
            for (index, key) in object.keys().iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&quote(key));
                out.push(':');
                out.push_str(&render(object.get(key).unwrap())?);
            }
            out.push('}');
            out
        }
    })
}

/// Escapes text exactly as the credential codec's encoder writes a string:
/// HTML characters and line separators escaped, lone surrogates back to
/// escapes.
pub fn quote(text: &[u8]) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    let mut rest = text;
    while !rest.is_empty() {
        let byte = rest[0];
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b'<' => out.push_str("\\u003c"),
            b'>' => out.push_str("\\u003e"),
            b'&' => out.push_str("\\u0026"),
            _ if byte < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(byte))),
            _ if is_surrogate_start(rest) => {
                let unit = wtf8_unit(rest);
                out.push_str(&format!("\\u{:04x}", unit));
                rest = &rest[3..];
                continue;
            }
            _ => {
                let (size, character) = next_char(rest);
                match character {
                    '\u{2028}' => out.push_str("\\u2028"),
                    '\u{2029}' => out.push_str("\\u2029"),
                    _ => out.push_str(std::str::from_utf8(&rest[..size]).unwrap_or("\u{fffd}")),
                }
                rest = &rest[size..];
                continue;
            }
        }
        rest = &rest[1..];
    }
    out.push('"');
    out
}

/// Whether the bytes start with a lone surrogate in WTF-8 form.
fn is_surrogate_start(bytes: &[u8]) -> bool {
    bytes.len() >= 3
        && bytes[0] == 0xed
        && (0xa0..=0xbf).contains(&bytes[1])
        && (0x80..=0xbf).contains(&bytes[2])
}

/// The surrogate code point a WTF-8 unit holds.
fn wtf8_unit(bytes: &[u8]) -> u32 {
    u32::from(bytes[0] & 0x0f) << 12 | u32::from(bytes[1] & 0x3f) << 6 | u32::from(bytes[2] & 0x3f)
}

/// Appends one UTF-8 character (or one WTF-8 surrogate unit) of `bytes`.
fn next_char(bytes: &[u8]) -> (usize, char) {
    let character = bytes[0] as char;
    if bytes[0] < 0x80 {
        return (1, character);
    }
    let size = match bytes[0] {
        b if b & 0xe0 == 0xc0 => 2,
        b if b & 0xf0 == 0xe0 => 3,
        b if b & 0xf8 == 0xf0 => 4,
        _ => 1,
    };
    let size = size.min(bytes.len());
    let text = std::str::from_utf8(&bytes[..size]).ok();
    (
        size,
        text.and_then(|t| t.chars().next()).unwrap_or('\u{fffd}'),
    )
}

/// Whether a value decodes as a string, as the codec's projections require.
pub fn is_string(value: &Value) -> bool {
    matches!(value, Value::Str(_))
}

/// The text a string value holds.
pub fn text_of(value: &Value) -> Option<&[u8]> {
    match value {
        Value::Str(text) => Some(text),
        _ => None,
    }
}

/// The array index a key spells, as ECMAScript reads one: canonical digits
/// below the largest array index.
fn array_index(key: &[u8]) -> Option<u64> {
    if key.is_empty() || !key.iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let index: u64 = std::str::from_utf8(key).ok()?.parse().ok()?;
    (index < u64::from(u32::MAX) && index.to_string().as_bytes() == key).then_some(index)
}

fn may_be_array_index(key: &[u8]) -> bool {
    !key.is_empty() && key.iter().all(|byte| byte.is_ascii_digit())
}

/// JavaScript's object key order: integer-like keys first, ascending, the rest
/// in their own order.
pub fn javascript_key_order(keys: &[Text]) -> Vec<Text> {
    if !keys.iter().any(|key| may_be_array_index(key)) {
        return keys.to_vec();
    }
    split_index_keys(keys)
}

/// The key order Go's encoder gives a map: integer keys first as JavaScript
/// lists them, then the rest sorted by bytes.
pub fn go_map_key_order(keys: &[Text]) -> Vec<Text> {
    let (mut indices, mut names) = match keys
        .iter()
        .partition::<Vec<_>, _>(|key| array_index(key).is_some())
    {
        (indices, names) => (
            indices
                .into_iter()
                .map(|key| (array_index(key).unwrap(), (*key).clone()))
                .collect::<Vec<_>>(),
            names.into_iter().cloned().collect::<Vec<_>>(),
        ),
    };
    indices.sort_by_key(|(index, _)| *index);
    names.sort();
    indices
        .into_iter()
        .map(|(_, key)| key)
        .chain(names)
        .collect()
}

fn split_index_keys(keys: &[Text]) -> Vec<Text> {
    let mut indices = Vec::new();
    let mut names = Vec::new();
    for key in keys {
        match array_index(key) {
            Some(index) => indices.push((index, key.clone())),
            None => names.push(key.clone()),
        }
    }
    indices.sort_by_key(|(index, _)| *index);
    indices
        .into_iter()
        .map(|(_, key)| key)
        .chain(names)
        .collect()
}

/// Writes an object with `keys` first, each value kept as the text it was read
/// with.
pub fn write_ordered(keys: &[Text], values: &BTreeMap<Text, String>) -> Result<String, String> {
    let mut out = String::from('{');
    for (index, key) in keys.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&quote(key));
        out.push(':');
        match values.get(key) {
            Some(text) => out.push_str(text),
            None => return Err(format!("missing value for key {index}")),
        }
    }
    out.push('}');
    Ok(out)
}

/// Reads an object's members as `jsonObjectEntries` does: keys at their first
/// position, values at their last, each value kept as the exact bytes it was
/// written with, and the keys in JavaScript order.
pub fn object_entries(text: &str) -> Result<(Vec<Text>, BTreeMap<Text, String>), String> {
    let bytes = text.as_bytes();
    let mut at = 0usize;
    let skip_space = |at: &mut usize| {
        while *at < bytes.len() && matches!(bytes[*at], b' ' | b'\t' | b'\r' | b'\n') {
            *at += 1;
        }
    };
    skip_space(&mut at);
    if bytes.get(at) != Some(&b'{') {
        return Err("credential JSON is not an object".to_owned());
    }
    at += 1;
    skip_space(&mut at);
    let mut order: Vec<Text> = Vec::new();
    let mut values: BTreeMap<Text, String> = BTreeMap::new();
    if bytes.get(at) == Some(&b'}') {
        return Ok((order, values));
    }
    loop {
        skip_space(&mut at);
        if bytes.get(at) != Some(&b'"') {
            return Err(format!(
                "invalid character {:?} looking for beginning of object key string",
                char_at(bytes, at)
            ));
        }
        let key = scan_string(bytes, &mut at)?;
        skip_space(&mut at);
        if bytes.get(at) != Some(&b':') {
            return Err(format!(
                "invalid character {:?} after object key",
                char_at(bytes, at)
            ));
        }
        at += 1;
        skip_space(&mut at);
        let start = at;
        scan_value(bytes, &mut at, 0)?;
        let token = text[start..at].trim().to_owned();
        if !values.contains_key(&key) {
            order.push(key.clone());
        }
        values.insert(key, token);
        skip_space(&mut at);
        match bytes.get(at) {
            Some(b',') => at += 1,
            Some(b'}') => {
                at += 1;
                skip_space(&mut at);
                if at != bytes.len() {
                    return Err(format!(
                        "invalid character {:?} after top-level value",
                        char_at(bytes, at)
                    ));
                }
                return Ok((javascript_key_order(&order), values));
            }
            _ => {
                return Err(format!(
                    "invalid character {:?} after object key:value pair",
                    char_at(bytes, at)
                ))
            }
        }
    }
}

/// Reads one string token, returning its decoded text and advancing past it.
fn scan_string(bytes: &[u8], at: &mut usize) -> Result<Text, String> {
    let start = *at;
    let parser = &mut Parser { bytes, at: *at };
    let out = match parser.string() {
        Ok(text) => text,
        Err(error) => return Err(error),
    };
    *at = parser.at;
    debug_assert_eq!(bytes[start], b'"');
    Ok(out)
}

/// Advances past one JSON value without decoding it.
fn scan_value(bytes: &[u8], at: &mut usize, depth: usize) -> Result<(), String> {
    if depth > 32 {
        return Err("exceeded max depth".to_owned());
    }
    let Some(&byte) = bytes.get(*at) else {
        return Err("unexpected end of JSON input".to_owned());
    };
    match byte {
        b'{' => {
            *at += 1;
            scan_space(bytes, at);
            if bytes.get(*at) == Some(&b'}') {
                *at += 1;
                return Ok(());
            }
            loop {
                scan_space(bytes, at);
                if bytes.get(*at) != Some(&b'"') {
                    return Err("invalid object key while scanning".to_owned());
                }
                scan_raw_string(bytes, at)?;
                scan_space(bytes, at);
                if bytes.get(*at) != Some(&b':') {
                    return Err("expected : while scanning".to_owned());
                }
                *at += 1;
                scan_space(bytes, at);
                scan_value(bytes, at, depth + 1)?;
                scan_space(bytes, at);
                match bytes.get(*at) {
                    Some(b',') => *at += 1,
                    Some(b'}') => {
                        *at += 1;
                        return Ok(());
                    }
                    _ => return Err("expected , or } while scanning".to_owned()),
                }
            }
        }
        b'[' => {
            *at += 1;
            scan_space(bytes, at);
            if bytes.get(*at) == Some(&b']') {
                *at += 1;
                return Ok(());
            }
            loop {
                scan_space(bytes, at);
                scan_value(bytes, at, depth + 1)?;
                scan_space(bytes, at);
                match bytes.get(*at) {
                    Some(b',') => *at += 1,
                    Some(b']') => {
                        *at += 1;
                        return Ok(());
                    }
                    _ => return Err("expected , or ] while scanning".to_owned()),
                }
            }
        }
        b'"' => {
            scan_raw_string(bytes, at)?;
            Ok(())
        }
        b't' => expect_word(bytes, at, "true"),
        b'f' => expect_word(bytes, at, "false"),
        b'n' => expect_word(bytes, at, "null"),
        b'-' | b'0'..=b'9' => {
            let parser = &mut Parser { bytes, at: *at };
            parser.number()?;
            *at = parser.at;
            Ok(())
        }
        _ => Err(format!(
            "invalid character {:?} looking for beginning of value",
            byte as char
        )),
    }
}

fn scan_space(bytes: &[u8], at: &mut usize) {
    while *at < bytes.len() && matches!(bytes[*at], b' ' | b'\t' | b'\r' | b'\n') {
        *at += 1;
    }
}

fn expect_word(bytes: &[u8], at: &mut usize, word: &str) -> Result<(), String> {
    if bytes[*at..].starts_with(word.as_bytes()) {
        *at += word.len();
        return Ok(());
    }
    Err(format!(
        "invalid character {:?} looking for beginning of value",
        char_at(bytes, *at)
    ))
}

/// Advances past a string token without decoding it.
fn scan_raw_string(bytes: &[u8], at: &mut usize) -> Result<(), String> {
    *at += 1;
    loop {
        let Some(&byte) = bytes.get(*at) else {
            return Err("unexpected end of JSON input".to_owned());
        };
        match byte {
            b'"' => {
                *at += 1;
                return Ok(());
            }
            b'\\' => *at += 2,
            b if b < 0x20 => {
                return Err(format!(
                    "invalid character {:?} in string literal",
                    byte as char
                ))
            }
            _ => *at += 1,
        }
    }
}

/// Reads a JSON number token as the codec's decoder does. A value too large
/// for a double is Infinity, as JavaScript reads it.
pub fn parse_float(text: &str) -> Result<f64, String> {
    text.parse::<f64>().map_err(|_| {
        let byte = text.as_bytes().first().copied().unwrap_or(b'\0');
        format!("invalid character {:?} in numeric literal", byte as char)
    })
}

/// ECMAScript's Number::toString for a finite double.
pub fn js_number_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value == f64::INFINITY {
        return "Infinity".to_owned();
    }
    if value == f64::NEG_INFINITY {
        return "-Infinity".to_owned();
    }
    if value == 0.0 {
        // Number::toString writes both zeros as "0".
        return "0".to_owned();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let (digits, exponent) = shortest(&value.abs());
    let k = digits.len() as i32;
    let body = if k <= exponent && exponent <= 21 {
        format!("{}{}", digits, "0".repeat((exponent - k) as usize))
    } else if 0 < exponent && exponent <= 21 {
        let point = exponent as usize;
        format!("{}.{}", &digits[..point], &digits[point..])
    } else if -6 < exponent && exponent <= 0 {
        format!("0.{}{}", "0".repeat((-exponent) as usize), digits)
    } else {
        let fraction = if k > 1 {
            format!(".{}", &digits[1..])
        } else {
            String::new()
        };
        let power = exponent - 1;
        format!(
            "{}{fraction}e{}{}",
            &digits[..1],
            if power >= 0 { "+" } else { "-" },
            power.abs()
        )
    };
    format!("{sign}{body}")
}

/// The shortest decimal that parses back to `value`, as (digits, exponent) where
/// the value is 0.d1d2… × 10^exponent.
fn shortest(value: &f64) -> (String, i32) {
    let text = format!("{value:e}");
    let (mantissa, exp) = text.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let mut digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    while digits.ends_with('0') && digits.len() > 1 {
        digits.pop();
    }
    (digits, exp + 1)
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Parser<'a> {
    fn space(&mut self) {
        while self.at < self.bytes.len() {
            match self.bytes[self.at] {
                b' ' | b'\t' | b'\r' | b'\n' => self.at += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn literal(&mut self, word: &str, value: Value) -> Result<Value, String> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            return Ok(value);
        }
        Err(format!(
            "invalid character {:?} looking for beginning of value",
            char_at(self.bytes, self.at)
        ))
    }

    fn value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > 32 {
            return Err("exceeded max depth".to_owned());
        }
        let Some(byte) = self.peek() else {
            return Err("unexpected end of JSON input".to_owned());
        };
        match byte {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => Ok(Value::Str(self.string()?)),
            b't' => self.literal("true", Value::Bool(true)),
            b'f' => self.literal("false", Value::Bool(false)),
            b'n' => self.literal("null", Value::Null),
            b'-' | b'0'..=b'9' => Ok(Value::Number(self.number()?)),
            _ => Err(format!(
                "invalid character {:?} looking for beginning of value",
                byte as char
            )),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, String> {
        self.at += 1;
        let mut object = Object::new();
        self.space();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(Value::Object(object));
        }
        loop {
            self.space();
            if self.peek() != Some(b'"') {
                return Err(format!(
                    "invalid character {:?} looking for beginning of object key string",
                    char_at(self.bytes, self.at)
                ));
            }
            let key = self.string()?;
            self.space();
            if self.peek() != Some(b':') {
                return Err(format!(
                    "invalid character {:?} after object key",
                    char_at(self.bytes, self.at)
                ));
            }
            self.at += 1;
            self.space();
            let value = self.value(depth + 1)?;
            object.insert(key, value);
            self.space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Ok(Value::Object(sort_object(object)));
                }
                _ => {
                    return Err(format!(
                        "invalid character {:?} after object key:value pair",
                        char_at(self.bytes, self.at)
                    ))
                }
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, String> {
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.space();
            items.push(self.value(depth + 1)?);
            self.space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    return Ok(Value::Array(items));
                }
                _ => {
                    return Err(format!(
                        "invalid character {:?} after array element",
                        char_at(self.bytes, self.at)
                    ))
                }
            }
        }
    }

    /// Reads a number token, checking its shape the way Go's scanner does and
    /// reporting its failures with Go's wording.
    fn number(&mut self) -> Result<String, String> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.at += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(format!(
                        "invalid character {:?} after top-level value",
                        char_at(self.bytes, self.at)
                    ));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.at += 1;
                }
            }
            _ => {
                return Err(format!(
                    "invalid character {:?} in numeric literal",
                    char_at(self.bytes, self.at)
                ))
            }
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!(
                    "invalid character {:?} after decimal",
                    char_at(self.bytes, self.at)
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.at += 1;
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.at += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!(
                    "invalid character {:?} in exponent",
                    char_at(self.bytes, self.at)
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.at += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.at]).unwrap();
        parse_float(text).map(|_| text.to_owned())
    }

    /// Reads one string token into WTF-8 text: a lone surrogate escape stays
    /// one WTF-8 unit, as jsontext keeps it.
    fn string(&mut self) -> Result<Text, String> {
        self.at += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err("unexpected end of JSON input".to_owned());
            };
            match byte {
                b'"' => {
                    self.at += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.at += 1;
                    let Some(escape) = self.peek() else {
                        return Err("unexpected end of JSON input".to_owned());
                    };
                    self.at += 1;
                    match escape {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => self.unicode_escape(&mut out)?,
                        _ => {
                            return Err(format!(
                                "invalid escape sequence `\\{}` in string",
                                escape as char
                            ))
                        }
                    }
                }
                byte if byte < 0x20 => {
                    return Err(format!(
                        "invalid character {:?} in string literal",
                        byte as char
                    ))
                }
                _ => {
                    let start = self.at;
                    while let Some(byte) = self.peek() {
                        if byte == b'"' || byte == b'\\' || byte < 0x20 {
                            break;
                        }
                        self.at += 1;
                    }
                    out.extend_from_slice(&self.bytes[start..self.at]);
                }
            }
        }
    }

    fn unicode_escape(&mut self, out: &mut Vec<u8>) -> Result<(), String> {
        let unit = self.hex4()?;
        if (0xD800..0xDC00).contains(&unit) {
            if self.peek() == Some(b'\\') && self.bytes.get(self.at + 1) == Some(&b'u') {
                let keep = self.at;
                self.at += 2;
                match self.hex4() {
                    Ok(low) if (0xDC00..0xE000).contains(&low) => {
                        let combined =
                            0x10000 + (u32::from(unit) - 0xD800) * 0x400 + u32::from(low) - 0xDC00;
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(
                            char::from_u32(combined)
                                .unwrap_or('\u{fffd}')
                                .encode_utf8(&mut buf)
                                .as_bytes(),
                        );
                        return Ok(());
                    }
                    _ => {
                        // Not a pair: the high surrogate stands alone, as
                        // JSON.parse keeps it, and the low one follows.
                        self.at = keep;
                    }
                }
            }
            push_wtf8(out, u32::from(unit));
            return Ok(());
        }
        if (0xDC00..0xE000).contains(&unit) {
            push_wtf8(out, u32::from(unit));
            return Ok(());
        }
        match char::from_u32(u32::from(unit)) {
            Some(character) => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(character.encode_utf8(&mut buf).as_bytes());
            }
            None => return Err("invalid escape sequence in string".to_owned()),
        }
        Ok(())
    }

    fn hex4(&mut self) -> Result<u16, String> {
        if self.at + 4 > self.bytes.len() {
            return Err("unexpected end of JSON input".to_owned());
        }
        let text = std::str::from_utf8(&self.bytes[self.at..self.at + 4])
            .map_err(|_| "invalid escape sequence in string".to_owned())?;
        let unit = u16::from_str_radix(text, 16).map_err(|_| {
            format!(
                "invalid character {:?} in string escape code",
                text.as_bytes()[0] as char
            )
        })?;
        self.at += 4;
        Ok(unit)
    }
}

/// Appends a lone surrogate as its three-byte WTF-8 unit.
fn push_wtf8(out: &mut Vec<u8>, unit: u32) {
    out.push(0xe0 | (unit >> 12) as u8);
    out.push(0x80 | ((unit >> 6) & 0x3f) as u8);
    out.push(0x80 | (unit & 0x3f) as u8);
}

/// Re-lays an object out with JavaScript's key order, as JSON.parse does.
fn sort_object(object: Object) -> Object {
    let order = javascript_key_order(object.keys());
    if order == object.keys() {
        return object;
    }
    let mut sorted = Object::new();
    for key in order {
        let value = object.get(&key).unwrap().clone();
        sorted.insert(key, value);
    }
    sorted
}

fn char_at(bytes: &[u8], at: usize) -> char {
    match bytes.get(at) {
        Some(byte) => *byte as char,
        None => '\0',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_write_as_javascript_writes_them() {
        for (value, want) in [
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (0.5, "0.5"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (1.5e21, "1.5e+21"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (123456789012345680000.0, "123456789012345680000"),
            (12345678901234567890.0, "12345678901234567000"),
            (-42.0, "-42"),
            (9007199254740991.0, "9007199254740991"),
            (2f64.powi(60), "1152921504606847000"),
        ] {
            assert_eq!(js_number_string(value), want, "{value}");
        }
    }

    #[test]
    fn a_number_too_large_for_a_double_reads_as_infinity() {
        assert_eq!(parse_float("1e400"), Ok(f64::INFINITY));
        assert_eq!(parse_float("-1e400"), Ok(f64::NEG_INFINITY));
        assert_eq!(parse_float("1e-400"), Ok(0.0));
    }

    #[test]
    fn canonicalize_writes_what_javascript_stringifies() {
        assert_eq!(
            canonicalize("{\"b\":1,\"a\":2}").unwrap(),
            "{\"b\":1,\"a\":2}"
        );
        assert_eq!(canonicalize("{\"a\" : 1.50 }").unwrap(), "{\"a\":1.5}");
        assert_eq!(
            canonicalize("{ \"1\":\"x\",\"0\":\"y\" }").unwrap(),
            "{\"0\":\"y\",\"1\":\"x\"}"
        );
        assert_eq!(canonicalize("{\"a\":1,\"a\":2}").unwrap(), "{\"a\":2}");
        assert_eq!(canonicalize("1e2").unwrap(), "100");
        assert_eq!(canonicalize("1e400").unwrap(), "null");
        assert_eq!(canonicalize("-0").unwrap(), "0");
        assert_eq!(canonicalize("\"a\\u0026b\"").unwrap(), "\"a\\u0026b\"");
        assert_eq!(canonicalize("\"a\u{2028}b\"").unwrap(), "\"a\\u2028b\"");
        assert_eq!(
            canonicalize("\"a\\nb&<>\"").unwrap(),
            "\"a\\nb\\u0026\\u003c\\u003e\""
        );
        assert_eq!(canonicalize("\"a\\u0062\"").unwrap(), "\"ab\"");
    }

    #[test]
    fn lone_surrogates_keep_their_identity() {
        let parsed = parse("\"\\ud800x\"").unwrap();
        assert_eq!(quote(text_of(&parsed).unwrap()), "\"\\ud800x\"");
        assert_eq!(canonicalize("\"\\ud83d\\ude00\"").unwrap(), "\"\u{1f600}\"");
    }

    #[test]
    fn entries_keep_each_value_the_text_it_was_written_with() {
        let (keys, values) =
            object_entries("{ \"b\" : 1.50 , \"a\" : { \"n\" : 2 } , \"b\" : 2 }").unwrap();
        assert_eq!(keys, [b"b".to_vec(), b"a".to_vec()]);
        assert_eq!(
            values[b"b".as_slice()],
            "2",
            "a repeated key keeps its last value"
        );
        assert_eq!(values[b"a".as_slice()], "{ \"n\" : 2 }");
    }

    #[test]
    fn objects_keep_first_position_and_last_value() {
        let Value::Object(object) = parse("{\"a\":1,\"b\":2,\"a\":3}").unwrap() else {
            panic!()
        };
        assert_eq!(object.keys(), [b"a".to_vec(), b"b".to_vec()]);
        assert_eq!(
            object.get(b"a".as_slice()).unwrap(),
            &Value::Number("3".to_owned())
        );
    }

    #[test]
    fn syntax_errors_read_as_gos_do() {
        assert_eq!(
            parse("{not json").err().unwrap(),
            "invalid character 'n' looking for beginning of object key string"
        );
        assert_eq!(
            parse("{\"a\":.5}").err().unwrap(),
            "invalid character '.' looking for beginning of value"
        );
        assert_eq!(
            parse("--3").err().unwrap(),
            "invalid character '-' in numeric literal"
        );
        assert_eq!(
            parse("{\"a\":\"\\x\"}").err().unwrap(),
            "invalid escape sequence `\\x` in string"
        );
        assert_eq!(parse("  ").err().unwrap(), "unexpected end of JSON input");
        assert_eq!(
            parse("{}x").err().unwrap(),
            "invalid character 'x' after top-level value"
        );
    }
}
