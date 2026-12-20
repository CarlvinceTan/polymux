//! PiG's wording of a refused request, per wire API: the status line a provider's SDK error carries, composed the way
//! PiG's error-body policy does (`ai/errors.go`, `ai/openai_error.go`, the Anthropic and Codex adapters).
//! JSON is read and written with JavaScript's rules (insertion order but for integer keys, ECMAScript numbers).

/// A JSON value with its object members in the order JavaScript keeps them.
#[derive(Clone, Debug, PartialEq)]
enum Js {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Js>),
    Obj(Vec<(String, Js)>),
}

struct Reader<'a> {
    text: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn space(&mut self) {
        while matches!(self.text.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, word: &str) -> Option<()> {
        self.text[self.at..]
            .starts_with(word.as_bytes())
            .then(|| self.at += word.len())
    }

    fn value(&mut self, depth: usize) -> Option<Js> {
        if depth > 512 {
            return None;
        }
        self.space();
        match *self.text.get(self.at)? {
            b'n' => self.eat("null").map(|()| Js::Null),
            b't' => self.eat("true").map(|()| Js::Bool(true)),
            b'f' => self.eat("false").map(|()| Js::Bool(false)),
            b'"' => self.string().map(Js::Str),
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                self.space();
                if self.text.get(self.at) == Some(&b']') {
                    self.at += 1;
                    return Some(Js::Arr(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    self.space();
                    match self.text.get(self.at)? {
                        b',' => self.at += 1,
                        b']' => {
                            self.at += 1;
                            return Some(Js::Arr(items));
                        }
                        _ => return None,
                    }
                }
            }
            b'{' => {
                self.at += 1;
                let mut members: Vec<(String, Js)> = Vec::new();
                self.space();
                if self.text.get(self.at) == Some(&b'}') {
                    self.at += 1;
                    return Some(Js::Obj(members));
                }
                loop {
                    self.space();
                    let key = self.string()?;
                    self.space();
                    (*self.text.get(self.at)? == b':').then_some(())?;
                    self.at += 1;
                    let value = self.value(depth + 1)?;
                    // A repeated name keeps its first place and takes the last value.
                    match members.iter_mut().find(|(name, _)| *name == key) {
                        Some(slot) => slot.1 = value,
                        None => members.push((key, value)),
                    }
                    self.space();
                    match self.text.get(self.at)? {
                        b',' => self.at += 1,
                        b'}' => {
                            self.at += 1;
                            return Some(Js::Obj(members));
                        }
                        _ => return None,
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = self.at;
                if self.text[self.at] == b'-' {
                    self.at += 1;
                }
                match self.text.get(self.at)? {
                    b'0' => self.at += 1,
                    b'1'..=b'9' => self.digits(),
                    _ => return None,
                }
                if self.text.get(self.at) == Some(&b'.') {
                    self.at += 1;
                    (self.text.get(self.at)?.is_ascii_digit()).then_some(())?;
                    self.digits();
                }
                if matches!(self.text.get(self.at), Some(b'e' | b'E')) {
                    self.at += 1;
                    if matches!(self.text.get(self.at), Some(b'+' | b'-')) {
                        self.at += 1;
                    }
                    (self.text.get(self.at)?.is_ascii_digit()).then_some(())?;
                    self.digits();
                }
                std::str::from_utf8(&self.text[start..self.at])
                    .ok()?
                    .parse()
                    .ok()
                    .map(Js::Num)
            }
            _ => None,
        }
    }

    fn digits(&mut self) {
        while self.text.get(self.at).is_some_and(u8::is_ascii_digit) {
            self.at += 1;
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.text.get(self.at..self.at + 4)?;
        self.at += 4;
        u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        (*self.text.get(self.at)? == b'"').then_some(())?;
        self.at += 1;
        let mut bytes = Vec::new();
        loop {
            let byte = *self.text.get(self.at)?;
            self.at += 1;
            match byte {
                b'"' => return String::from_utf8(bytes).ok(),
                0..=0x1f => return None,
                b'\\' => {
                    let escape = *self.text.get(self.at)?;
                    self.at += 1;
                    let ch = match escape {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let high = self.hex4()?;
                            if (0xd800..0xdc00).contains(&high)
                                && self.text[self.at..].starts_with(b"\\u")
                            {
                                let save = self.at;
                                self.at += 2;
                                match self.hex4() {
                                    Some(low) if (0xdc00..0xe000).contains(&low) => char::from_u32(
                                        0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00),
                                    )
                                    .unwrap_or('\u{fffd}'),
                                    _ => {
                                        self.at = save;
                                        '\u{fffd}'
                                    }
                                }
                            } else {
                                char::from_u32(high).unwrap_or('\u{fffd}')
                            }
                        }
                        _ => return None,
                    };
                    let mut buffer = [0; 4];
                    bytes.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
                }
                _ => bytes.push(byte),
            }
        }
    }
}

/// JSON.parse and then JSON.stringify: a value Go's `json.Valid` accepts, or nothing.
fn parse(raw: &[u8]) -> Option<Js> {
    let mut reader = Reader { text: raw, at: 0 };
    let value = reader.value(0)?;
    reader.space();
    (reader.at == raw.len()).then(|| order(value))
}

/// An array index is a canonical decimal below 2^32 - 1; JavaScript lists those names first, ascending.
fn index(name: &str) -> Option<u32> {
    let canonical = name == "0" || (!name.starts_with('0') && !name.is_empty());
    if !canonical || !name.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    name.parse::<u32>().ok().filter(|value| *value != u32::MAX)
}

fn order(value: Js) -> Js {
    match value {
        Js::Arr(items) => Js::Arr(items.into_iter().map(order).collect()),
        Js::Obj(members) => {
            let mut members: Vec<(String, Js)> = members
                .into_iter()
                .map(|(name, value)| (name, order(value)))
                .collect();
            let mut indexed: Vec<(u32, (String, Js))> = Vec::new();
            let mut named = Vec::new();
            for member in members.drain(..) {
                match index(&member.0) {
                    Some(at) => indexed.push((at, member)),
                    None => named.push(member),
                }
            }
            indexed.sort_by_key(|(at, _)| *at);
            Js::Obj(
                indexed
                    .into_iter()
                    .map(|(_, member)| member)
                    .chain(named)
                    .collect(),
            )
        }
        other => other,
    }
}

/// ECMAScript's Number::toString.
fn number(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    if !value.is_finite() {
        return "null".into();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exponent.parse::<i32>().unwrap_or(0) + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let sign = if n - 1 < 0 { '-' } else { '+' };
        let exponent = (n - 1).abs();
        if k == 1 {
            format!("{digits}e{sign}{exponent}")
        } else {
            format!("{}.{}e{sign}{exponent}", &digits[..1], &digits[1..])
        }
    };
    format!("{sign}{body}")
}

fn quote(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write(value: &Js, out: &mut String) {
    match value {
        Js::Null => out.push_str("null"),
        Js::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Js::Num(value) => out.push_str(&number(*value)),
        Js::Str(text) => quote(text, out),
        Js::Arr(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write(item, out);
            }
            out.push(']');
        }
        Js::Obj(members) => {
            out.push('{');
            for (at, (name, item)) in members.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                quote(name, out);
                out.push(':');
                write(item, out);
            }
            out.push('}');
        }
    }
}

fn stringify(value: &Js) -> String {
    let mut out = String::new();
    write(value, &mut out);
    out
}

/// JavaScript truthiness of a parsed value.
fn truthy(value: &Js) -> bool {
    match value {
        Js::Null => false,
        Js::Bool(flag) => *flag,
        Js::Num(value) => *value != 0.0 && !value.is_nan(),
        Js::Str(text) => !text.is_empty(),
        Js::Arr(_) | Js::Obj(_) => true,
    }
}

fn member<'a>(value: &'a Js, name: &str) -> Option<&'a Js> {
    match value {
        Js::Obj(members) => members
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value),
        _ => None,
    }
}

/// `TruncateErrorText`: a cap in UTF-16 units and a count of those left out.
fn truncate(text: &str, limit: usize) -> String {
    let length = text.encode_utf16().count();
    if length <= limit {
        return text.to_owned();
    }
    let mut kept = String::new();
    let mut units = 0;
    for ch in text.chars() {
        if units + ch.len_utf16() > limit {
            break;
        }
        units += ch.len_utf16();
        kept.push(ch);
    }
    format!("{kept}... [truncated {} chars]", length - units)
}

/// What the OpenAI SDK's error message says of its error object (`openAIStreamErrorMessage`).
fn stream_message(error: Option<&Js>) -> (String, bool) {
    let Some(error) = error.filter(|value| truthy(value)) else {
        return (String::new(), false);
    };
    if let Some(message) = member(error, "message").filter(|value| truthy(value)) {
        return (
            match message {
                Js::Str(text) => text.clone(),
                other => stringify(other),
            },
            true,
        );
    }
    (stringify(error), true)
}

/// `FormatProviderError` over a status, an SDK message and a body.
fn format(status: u16, message: String, body: Option<String>, prefix: Option<&str>) -> String {
    let carried = body
        .as_ref()
        .is_none_or(|body| message.contains(body.as_str()));
    let shown = match (&body, carried) {
        (Some(body), false) => body.clone(),
        _ => message.clone(),
    };
    match prefix {
        Some(prefix) => format!("{prefix} ({status}): {shown}"),
        None if !carried => format!("{status}: {shown}"),
        None => message,
    }
}

/// `openAIHTTPError`: the Chat Completions and Responses adapters.
fn openai(status: u16, raw: &[u8], prefix: Option<&str>) -> String {
    let parsed = parse(raw).filter(truthy);
    let sdk_error = parsed.as_ref().and_then(|value| match value {
        Js::Obj(_) => Some(match member(value, "error") {
            Some(inner) if *inner != Js::Null => inner.clone(),
            _ => value.clone(),
        }),
        Js::Arr(_) => Some(value.clone()),
        _ => None,
    });
    let (mut message, has_message) = stream_message(sdk_error.as_ref());
    if !has_message && parsed.is_none() {
        message = String::from_utf8_lossy(raw).into_owned();
    }
    let message = if message.is_empty() {
        format!("{status} status code (no body)")
    } else {
        format!("{status} {message}")
    };
    let body = match &sdk_error {
        Some(object @ Js::Obj(members)) if !members.is_empty() => {
            let text = stringify(object);
            let text = text
                .trim_matches(|c: char| c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace()));
            (!text.is_empty()).then(|| truncate(text, 4000))
        }
        _ => None,
    };
    format(status, message, body, prefix)
}

/// `anthHTTPErrorMessage`.
fn anthropic(status: u16, raw: &[u8]) -> String {
    let message = match parse(raw).filter(truthy) {
        None => String::from_utf8_lossy(raw).into_owned(),
        Some(value) => match member(&value, "message").filter(|inner| truthy(inner)) {
            Some(Js::Str(text)) => text.clone(),
            Some(inner) => stringify(inner),
            None => stringify(&value),
        },
    };
    if message.is_empty() {
        format!("{status} status code (no body)")
    } else {
        format!("{status} {message}")
    }
}

/// JavaScript's String(value) for a parsed member.
fn display(value: &Js) -> String {
    match value {
        Js::Null => "null".into(),
        Js::Bool(flag) => flag.to_string(),
        Js::Num(value) => number(*value),
        Js::Str(text) => text.clone(),
        Js::Arr(items) => items
            .iter()
            .map(|item| {
                if matches!(item, Js::Null) {
                    String::new()
                } else {
                    display(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Js::Obj(_) => "[object Object]".into(),
    }
}

fn status_text(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Request Entity Too Large",
        422 => "Unprocessable Entity",
        _ => "",
    }
}

/// `codexHTTPError`: the ChatGPT backend reads the body as text and words a few of its errors.
fn codex(status: u16, raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let text = text.trim_start_matches('\u{feff}');
    let mut message = if !text.is_empty() {
        text.to_owned()
    } else if !status_text(status).is_empty() {
        status_text(status).to_owned()
    } else {
        "Request failed".to_owned()
    };
    let Some(top @ Js::Obj(_)) = parse(raw) else {
        return message;
    };
    let Some(error) = member(&top, "error").filter(|value| truthy(value)) else {
        return message;
    };
    let field = |name: &str| member(error, name).filter(|value| truthy(value));
    let code = field("code")
        .or_else(|| field("type"))
        .map(display)
        .unwrap_or_default()
        .to_lowercase();
    if status == 429
        || [
            "usage_limit_reached",
            "usage_not_included",
            "rate_limit_exceeded",
        ]
        .iter()
        .any(|pattern| code.contains(pattern))
    {
        let plan = match field("plan_type") {
            Some(Js::Str(plan)) => format!(" ({} plan)", plan.to_lowercase()),
            Some(_) => return message,
            None => String::new(),
        };
        let when = field("resets_at")
            .map(|resets| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0.0, |elapsed| elapsed.as_millis() as f64);
                let at = match resets {
                    Js::Num(value) => *value,
                    Js::Str(text) => text.trim().parse().unwrap_or(f64::NAN),
                    _ => f64::NAN,
                };
                let minutes = ((at * 1000.0 - now) / 60000.0 + 0.5).floor().max(0.0);
                format!(" Try again in ~{} min.", number(minutes))
            })
            .unwrap_or_default();
        return format!("You have hit your ChatGPT usage limit{plan}.{when}")
            .trim()
            .to_owned();
    }
    if let Some(words) = field("message") {
        message = display(words);
    }
    message
}

/// PiG's error text for a refused request on a wire API, or nothing for one the host does not word itself.
pub fn refusal(api: &str, provider: &str, status: u16, raw: &[u8]) -> Option<String> {
    Some(match api {
        "openai-completions" => openai(status, raw, None),
        "openai-responses" => {
            let name = if provider == "openai" {
                "OpenAI"
            } else {
                provider
            };
            openai(status, raw, Some(&format!("{name} API error")))
        }
        "anthropic-messages" => anthropic(status, raw),
        "openai-codex-responses" => codex(status, raw),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_follow_ecmascript() {
        for (value, text) in [
            (1.0, "1"),
            (-0.5, "-0.5"),
            (1e21, "1e+21"),
            (1e-7, "1e-7"),
            (123456789012345680000.0, "123456789012345680000"),
            (0.000001, "0.000001"),
            (1.5e300, "1.5e+300"),
        ] {
            assert_eq!(number(value), text);
        }
    }

    #[test]
    fn objects_keep_javascript_order() {
        let value = parse(br#"{"b":1,"2":2,"a":3,"1":4,"b":5}"#).unwrap();
        assert_eq!(stringify(&value), r#"{"1":4,"2":2,"b":5,"a":3}"#);
    }
    /// PiG's own text for every wire API, status and body shape, recorded by calling its error constructors
    /// (the generator is tests/refusals.gen.go.txt: drop it into a copy of PiG's ai package as a _test.go file).
    #[test]
    fn matches_pig_recordings() {
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/refusals.json")).unwrap();
        let mut failures = Vec::new();
        for row in &rows {
            let status = row["status"].as_u64().unwrap() as u16;
            let body = row["body"].as_str().unwrap();
            let got = refusal(
                row["api"].as_str().unwrap(),
                row["provider"].as_str().unwrap(),
                status,
                body.as_bytes(),
            );
            if got.as_deref() != row["text"].as_str() {
                failures.push(format!(
                    "{} {} {status} {:.80?}: {:?} != {:?}",
                    row["api"],
                    row["provider"],
                    body,
                    got.map(|t| t.chars().take(100).collect::<String>()),
                    row["text"]
                        .as_str()
                        .map(|t| t.chars().take(100).collect::<String>())
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} differ:\n{}",
            failures.len(),
            rows.len(),
            failures.join("\n")
        );
    }
}
