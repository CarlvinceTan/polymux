//! Go's `encoding/json` as the settings file meets it. A document is read from raw
//! bytes, not text: an invalid UTF-8 byte or an unpaired surrogate escape inside a string
//! becomes U+FFFD, a repeated object member merges into the field it already filled
//! (arrays element by element, maps key by key, a `null` clearing only what can be nil),
//! and member names match struct fields case-insensitively. `json.RawMessage` values
//! keep their original bytes.

use serde_json::{Map, Value};

/// A parsed value with the bytes it came from.
pub(crate) struct Node<'a> {
    pub raw: &'a [u8],
    pub kind: Kind<'a>,
}

pub(crate) enum Kind<'a> {
    Null,
    Bool(bool),
    Number,
    Str(String),
    Array(Vec<Node<'a>>),
    Object(Vec<(String, Node<'a>)>),
}

/// Go stops at 10000 levels of nesting.
const MAX_DEPTH: usize = 10_000;

/// How deep a document nests, counting brackets outside strings.
fn nesting(data: &[u8]) -> usize {
    let (mut depth, mut deepest, mut quoted, mut escaped) = (0usize, 0usize, false, false);
    for byte in data {
        if quoted {
            match (escaped, byte) {
                (true, _) => escaped = false,
                (false, b'\\') => escaped = true,
                (false, b'"') => quoted = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => quoted = true,
            b'[' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

/// Parses a whole document, or hands `None` over when Go's scanner would reject it. A
/// deep document is parsed, read and dropped on a thread with room for it, since each
/// level is a stack frame.
pub(crate) fn with_parsed<R: Send>(
    data: &[u8],
    read: impl FnOnce(Option<&Node<'_>>) -> R + Send,
) -> R {
    let run = move || {
        let mut parser = Parser { data, at: 0 };
        let node = parser.value(0).filter(|_| {
            parser.space();
            parser.at == data.len()
        });
        read(node.as_ref())
    };
    if nesting(data) < 100 {
        return run();
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(512 << 20)
            .spawn_scoped(scope, run)
            .expect("a thread for a deep document")
            .join()
            .expect("a deep document")
    })
}

struct Parser<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Parser<'a> {
    fn space(&mut self) {
        while matches!(self.data.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.at).copied()
    }

    fn literal(&mut self, word: &[u8]) -> Option<()> {
        self.data
            .get(self.at..)?
            .starts_with(word)
            .then(|| self.at += word.len())
    }

    fn value(&mut self, depth: usize) -> Option<Node<'a>> {
        self.space();
        let start = self.at;
        let kind = match self.peek()? {
            b'n' => self.literal(b"null").map(|()| Kind::Null)?,
            b't' => self.literal(b"true").map(|()| Kind::Bool(true))?,
            b'f' => self.literal(b"false").map(|()| Kind::Bool(false))?,
            b'"' => Kind::Str(self.string()?),
            b'-' | b'0'..=b'9' => {
                self.number()?;
                Kind::Number
            }
            b'[' => {
                if depth + 1 > MAX_DEPTH {
                    return None;
                }
                self.at += 1;
                let mut items = Vec::new();
                self.space();
                if self.peek()? == b']' {
                    self.at += 1;
                } else {
                    loop {
                        items.push(self.value(depth + 1)?);
                        self.space();
                        match self.peek()? {
                            b',' => self.at += 1,
                            b']' => {
                                self.at += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                Kind::Array(items)
            }
            b'{' => {
                if depth + 1 > MAX_DEPTH {
                    return None;
                }
                self.at += 1;
                let mut members = Vec::new();
                self.space();
                if self.peek()? == b'}' {
                    self.at += 1;
                } else {
                    loop {
                        self.space();
                        if self.peek()? != b'"' {
                            return None;
                        }
                        let key = self.string()?;
                        self.space();
                        if self.peek()? != b':' {
                            return None;
                        }
                        self.at += 1;
                        members.push((key, self.value(depth + 1)?));
                        self.space();
                        match self.peek()? {
                            b',' => self.at += 1,
                            b'}' => {
                                self.at += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                Kind::Object(members)
            }
            _ => return None,
        };
        Some(Node {
            raw: &self.data[start..self.at],
            kind,
        })
    }

    fn digits(&mut self) -> Option<()> {
        let from = self.at;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
        }
        (self.at > from).then_some(())
    }

    fn number(&mut self) -> Option<()> {
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek()? {
            b'0' => self.at += 1,
            b'1'..=b'9' => self.digits()?,
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            self.digits()?;
        }
        Some(())
    }

    fn hex4(&self, at: usize) -> Option<u32> {
        let digits = self.data.get(at..at + 4)?;
        digits.iter().try_fold(0u32, |sum, byte| {
            Some(sum * 16 + (*byte as char).to_digit(16)?)
        })
    }

    /// A string as Go's unquote decodes it.
    fn string(&mut self) -> Option<String> {
        self.at += 1;
        let mut out = String::new();
        let mut run: Vec<u8> = Vec::new();
        loop {
            let byte = self.peek()?;
            match byte {
                b'"' => {
                    self.at += 1;
                    flush(&mut out, &mut run);
                    return Some(out);
                }
                0..=0x1f => return None,
                b'\\' => {
                    flush(&mut out, &mut run);
                    let escape = *self.data.get(self.at + 1)?;
                    self.at += 2;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let first = self.hex4(self.at)?;
                            self.at += 4;
                            let mut decoded = char::from_u32(first);
                            if (0xd800..=0xdfff).contains(&first) {
                                // A surrogate pairs only with a following low one.
                                let pair = (0xd800..0xdc00)
                                    .contains(&first)
                                    .then(|| {
                                        (self.data.get(self.at..self.at + 2) == Some(b"\\u"))
                                            .then(|| self.hex4(self.at + 2))
                                            .flatten()
                                    })
                                    .flatten()
                                    .filter(|low| (0xdc00..0xe000).contains(low));
                                decoded = match pair {
                                    Some(low) => {
                                        self.at += 6;
                                        char::from_u32(
                                            0x10000 + ((first - 0xd800) << 10) + (low - 0xdc00),
                                        )
                                    }
                                    None => Some('\u{fffd}'),
                                };
                            }
                            out.push(decoded.unwrap_or('\u{fffd}'));
                        }
                        _ => return None,
                    }
                }
                _ => {
                    run.push(byte);
                    self.at += 1;
                }
            }
        }
    }
}

/// Adds raw bytes to a string, each invalid byte becoming U+FFFD.
fn flush(out: &mut String, run: &mut Vec<u8>) {
    let mut rest: &[u8] = run;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                out.push_str(text);
                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                out.push_str(std::str::from_utf8(&rest[..valid]).unwrap_or_default());
                let bad = error.error_len().unwrap_or(rest.len() - valid);
                out.extend(std::iter::repeat_n('\u{fffd}', bad));
                rest = &rest[valid + bad..];
            }
        }
    }
    run.clear();
}

/// Go's case folding for member names against struct tags (ASCII, with the two
/// non-ASCII letters that fold into ASCII).
pub(crate) fn fold(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '\u{17f}' => 's',
            '\u{212a}' => 'k',
            _ => c.to_ascii_lowercase(),
        })
        .collect()
}

/// What Go's decoder does with a field: a scalar takes any value and a `null` leaves
/// it; a pointer, slice or map is cleared by `null`; a struct merges members; a slice
/// of structs merges element by element; a map merges key by key.
pub(crate) enum Shape {
    Scalar,
    Pointer,
    Struct(&'static [(&'static str, Shape)]),
    Slice(&'static Shape),
    Map(&'static Shape),
}

/// The Go value of a scalar node, left for the typed layer to accept or refuse.
fn plain(node: &Node<'_>) -> Result<Value, ()> {
    match &node.kind {
        Kind::Null => Ok(Value::Null),
        Kind::Bool(flag) => Ok(Value::Bool(*flag)),
        Kind::Number => {
            let text = std::str::from_utf8(node.raw).map_err(|_| ())?;
            // An integer reads as one, even "-0", which serde_json keeps as a float.
            if let Ok(whole) = text.parse::<i64>() {
                return Ok(Value::from(whole));
            }
            serde_json::from_str(text).map_err(|_| ())
        }
        Kind::Str(text) => Ok(Value::String(text.clone())),
        // A container where a scalar belongs is Go's UnmarshalTypeError.
        Kind::Array(_) | Kind::Object(_) => Err(()),
    }
}

/// Decodes `node` into `slot` the way Go decodes into an existing value. `None` is the
/// zero value; the typed layer reads `Value::Null` as nil.
pub(crate) fn decode(shape: &Shape, node: &Node<'_>, slot: &mut Option<Value>) -> Result<(), ()> {
    if matches!(node.kind, Kind::Null) {
        if matches!(shape, Shape::Pointer | Shape::Slice(_) | Shape::Map(_)) {
            *slot = Some(Value::Null);
        }
        return Ok(());
    }
    match shape {
        Shape::Scalar | Shape::Pointer => {
            *slot = Some(plain(node)?);
            Ok(())
        }
        Shape::Struct(fields) => {
            let Kind::Object(members) = &node.kind else {
                return Err(());
            };
            let mut object = match slot.take() {
                Some(Value::Object(object)) => object,
                _ => Map::new(),
            };
            for (name, member) in members {
                let name = fold(name);
                let Some((tag, shape)) = fields.iter().find(|(tag, _)| fold(tag) == name) else {
                    continue;
                };
                let mut field = object.remove(*tag);
                decode(shape, member, &mut field)?;
                if let Some(field) = field {
                    object.insert((*tag).to_owned(), field);
                }
            }
            *slot = Some(Value::Object(object));
            Ok(())
        }
        Shape::Slice(element) => {
            let Kind::Array(items) = &node.kind else {
                return Err(());
            };
            let mut before = match slot.take() {
                Some(Value::Array(items)) => items,
                _ => Vec::new(),
            }
            .into_iter();
            let mut after = Vec::with_capacity(items.len());
            for item in items {
                let mut value = before.next();
                decode(element, item, &mut value)?;
                after.push(value.unwrap_or(Value::Null));
            }
            *slot = Some(Value::Array(after));
            Ok(())
        }
        Shape::Map(element) => {
            let Kind::Object(members) = &node.kind else {
                return Err(());
            };
            let mut object = match slot.take() {
                Some(Value::Object(object)) => object,
                _ => Map::new(),
            };
            for (name, member) in members {
                let mut value = None;
                decode(element, member, &mut value)?;
                object.insert(name.clone(), value.unwrap_or(Value::Null));
            }
            *slot = Some(Value::Object(object));
            Ok(())
        }
    }
}

const STEP: Shape = Shape::Struct(&[
    ("provider", Shape::Scalar),
    ("model", Shape::Scalar),
    ("voice", Shape::Scalar),
]);
const MEDIA_STEP: Shape = Shape::Struct(&[("provider", Shape::Scalar), ("model", Shape::Scalar)]);
const LIVE_FALLBACK: Shape =
    Shape::Struct(&[("mode", Shape::Scalar), ("models", Shape::Slice(&STEP))]);
const MEDIA_ORDER: Shape = Shape::Struct(&[
    ("mode", Shape::Scalar),
    ("models", Shape::Slice(&MEDIA_STEP)),
]);
const WORDS: Shape = Shape::Slice(&Shape::Scalar);
const SETTINGS: Shape = Shape::Struct(&[
    ("revision", Shape::Scalar),
    ("appearance", Shape::Scalar),
    ("liveProvider", Shape::Scalar),
    ("liveModel", Shape::Scalar),
    ("liveVoice", Shape::Scalar),
    ("voicePrompt", Shape::Scalar),
    ("voiceLanguage", Shape::Scalar),
    ("liveFallback", LIVE_FALLBACK),
    ("imageOrder", MEDIA_ORDER),
    ("videoOrder", MEDIA_ORDER),
    ("speechKeys", WORDS),
    ("defaultProvider", Shape::Scalar),
    ("defaultModel", Shape::Scalar),
    ("defaultReasoning", Shape::Scalar),
    ("updateChannel", Shape::Scalar),
    ("updateMode", Shape::Scalar),
    ("switcherBadges", Shape::Pointer),
    ("transport", Shape::Scalar),
]);
const MODEL: Shape = Shape::Struct(&[
    ("id", Shape::Scalar),
    ("tags", WORDS),
    ("enabled", Shape::Scalar),
    ("contextWindow", Shape::Scalar),
    ("reasoning", WORDS),
]);
const CONNECTION: Shape = Shape::Struct(&[
    ("id", Shape::Scalar),
    ("name", Shape::Scalar),
    ("enabled", Shape::Scalar),
    ("status", Shape::Scalar),
    ("keyHint", Shape::Scalar),
]);
const PROVIDER: Shape = Shape::Struct(&[
    ("id", Shape::Scalar),
    ("type", Shape::Scalar),
    ("name", Shape::Scalar),
    ("baseURL", Shape::Scalar),
    ("headers", Shape::Map(&Shape::Scalar)),
    ("sessionHeader", Shape::Scalar),
    ("enabled", Shape::Scalar),
    ("order", Shape::Scalar),
    ("models", Shape::Slice(&MODEL)),
    ("connections", Shape::Slice(&CONNECTION)),
]);

/// The document's own fields other than its capabilities.
pub(crate) const DOCUMENT: Shape = Shape::Struct(&[
    ("providers", Shape::Slice(&PROVIDER)),
    ("settings", SETTINGS),
]);
