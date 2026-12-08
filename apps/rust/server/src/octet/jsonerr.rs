//! What Go's harness tells the model when the arguments of a tool call are not a JSON object: the error V8's
//! JSON.parse throws (Pi's validation shows it), then the text the model sent. Ports PiG's
//! internal/jsonparse and ai.parseToolCallArguments; every message is checked against Node's JSON.parse.

/// The message of the SyntaxError JSON.parse throws for the input, or None when it parses.
pub(super) fn syntax_error(input: &str) -> Option<String> {
    let mut parser = Parser {
        text: input.encode_utf16().collect(),
        pos: 0,
    };
    let message = match parser.value() {
        Some(message) => Some(message),
        None => {
            parser.space();
            (parser.pos < parser.text.len())
                .then(|| parser.at("Unexpected non-whitespace character after JSON"))
        }
    };
    message.map(|units| without_lone_surrogates(&units))
}

/// The message as text. A lone surrogate, which a Rust string cannot hold, is left out: the Go server's request body
/// carries nothing for the half of a pair that V8 cuts, so the text around it joins up.
fn without_lone_surrogates(units: &[u16]) -> String {
    char::decode_utf16(units.iter().copied())
        .filter_map(Result::ok)
        .collect()
}

struct Parser {
    text: Vec<u16>,
    pos: usize,
}

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// The escapes JSON allows after a backslash.
const ESCAPES: [u8; 8] = [b'"', b'\\', b'/', b'b', b'f', b'n', b'r', b't'];

impl Parser {
    fn char(&self) -> u16 {
        self.text.get(self.pos).copied().unwrap_or(0)
    }

    fn space(&mut self) {
        while self.pos < self.text.len() && matches!(self.char(), 0x20 | 0x09 | 0x0d | 0x0a) {
            self.pos += 1;
        }
    }

    fn at(&self, message: &str) -> Vec<u16> {
        let (mut line, mut column) = (1, 1);
        for (index, &unit) in self.text[..self.pos].iter().enumerate() {
            if unit == 0x0d || unit == 0x0a {
                if unit != 0x0a || index == 0 || self.text[index - 1] != 0x0d {
                    line += 1;
                }
                column = 1;
            } else {
                column += 1;
            }
        }
        let suffix = if message.ends_with("JSON") {
            ""
        } else {
            " in JSON"
        };
        units(&format!(
            "{message}{suffix} at position {} (line {line} column {column})",
            self.pos
        ))
    }

    fn unexpected(&self) -> Vec<u16> {
        if self.pos == self.text.len() {
            return units("Unexpected end of JSON input");
        }
        let unit = self.text[self.pos];
        if unit == 0x22 {
            return self.at("Unexpected string");
        }
        if unit == 0x2d || (0x30..=0x39).contains(&unit) {
            return self.at("Unexpected number");
        }
        let source = String::from_utf16_lossy(&self.text);
        if matches!(
            source.as_str(),
            "undefined" | "NaN" | "Infinity" | "[object Object]"
        ) {
            return units(&format!("\"{source}\" is not valid JSON"));
        }
        let (mut start, mut end) = (0, self.text.len());
        if self.text.len() > 20 {
            start = self.pos.saturating_sub(10);
            end = (self.pos + 10).min(self.text.len());
        }
        let mut message = units("Unexpected token '");
        message.push(unit);
        message.extend(units("', "));
        if self.text.len() > 20 && self.pos >= 10 {
            message.extend(units("..."));
        }
        message.push(0x22);
        message.extend_from_slice(&self.text[start..end]);
        message.push(0x22);
        if end < self.text.len() {
            message.extend(units("..."));
        }
        message.extend(units(" is not valid JSON"));
        message
    }

    fn digit(&self) -> bool {
        (0x30..=0x39).contains(&self.char())
    }

    fn value(&mut self) -> Option<Vec<u16>> {
        self.space();
        match self.char() {
            0x7b => {
                self.pos += 1;
                self.space();
                if self.char() == 0x7d {
                    self.pos += 1;
                    return None;
                }
                let mut key_error = "Expected property name or '}'";
                loop {
                    if self.char() != 0x22 {
                        return Some(self.at(key_error));
                    }
                    if let Some(error) = self.string() {
                        return Some(error);
                    }
                    self.space();
                    if self.char() != 0x3a {
                        return Some(self.at("Expected ':' after property name"));
                    }
                    self.pos += 1;
                    if let Some(error) = self.value() {
                        return Some(error);
                    }
                    self.space();
                    if self.char() == 0x7d {
                        self.pos += 1;
                        return None;
                    }
                    if self.char() != 0x2c {
                        return Some(self.at("Expected ',' or '}' after property value"));
                    }
                    self.pos += 1;
                    self.space();
                    key_error = "Expected double-quoted property name";
                }
            }
            0x5b => {
                self.pos += 1;
                self.space();
                if self.char() == 0x5d {
                    self.pos += 1;
                    return None;
                }
                loop {
                    if let Some(error) = self.value() {
                        return Some(error);
                    }
                    self.space();
                    if self.char() == 0x5d {
                        self.pos += 1;
                        return None;
                    }
                    if self.char() != 0x2c {
                        return Some(self.at("Expected ',' or ']' after array element"));
                    }
                    self.pos += 1;
                }
            }
            0x22 => self.string(),
            0x74 | 0x66 | 0x6e => {
                let literal = match self.char() {
                    0x74 => "true",
                    0x66 => "false",
                    _ => "null",
                };
                for expected in literal.bytes() {
                    if self.char() != u16::from(expected) {
                        return Some(self.unexpected());
                    }
                    self.pos += 1;
                }
                None
            }
            0x2d | 0x30..=0x39 => self.number(),
            _ => Some(self.unexpected()),
        }
    }

    fn number(&mut self) -> Option<Vec<u16>> {
        if self.char() == 0x2d {
            self.pos += 1;
            if !self.digit() {
                return Some(self.at("No number after minus sign"));
            }
        }
        if self.char() == 0x30 {
            self.pos += 1;
            if self.digit() {
                return Some(self.at("Unexpected number"));
            }
        } else {
            while self.digit() {
                self.pos += 1;
            }
        }
        if self.char() == 0x2e {
            self.pos += 1;
            if !self.digit() {
                return Some(self.at("Unterminated fractional number"));
            }
            while self.digit() {
                self.pos += 1;
            }
        }
        if self.char() == 0x65 || self.char() == 0x45 {
            self.pos += 1;
            if self.char() == 0x2b || self.char() == 0x2d {
                self.pos += 1;
            }
            if !self.digit() {
                return Some(self.at("Exponent part is missing a number"));
            }
            while self.digit() {
                self.pos += 1;
            }
        }
        None
    }

    fn string(&mut self) -> Option<Vec<u16>> {
        self.pos += 1;
        while self.pos < self.text.len() {
            let mut unit = self.char();
            if unit == 0x22 {
                self.pos += 1;
                return None;
            }
            if unit < 0x20 {
                return Some(self.at("Bad control character in string literal"));
            }
            self.pos += 1;
            if unit != 0x5c {
                continue;
            }
            if self.pos == self.text.len() {
                return Some(self.unexpected());
            }
            unit = self.char();
            if unit == 0x75 {
                self.pos += 1;
                for _ in 0..4 {
                    let hex = self.char();
                    if !self.digit()
                        && !(0x61..=0x66).contains(&hex)
                        && !(0x41..=0x46).contains(&hex)
                    {
                        return Some(self.at("Bad Unicode escape"));
                    }
                    self.pos += 1;
                }
            } else {
                // V8 looks escape characters up in a table of the first 256 code units; a later unit is an
                // unexpected token.
                if unit > 0xff {
                    return Some(self.unexpected());
                }
                if !ESCAPES.contains(&(unit as u8)) {
                    return Some(self.at("Bad escaped character"));
                }
                self.pos += 1;
            }
        }
        Some(self.at("Unterminated string"))
    }
}

/// JavaScript's String.prototype.trim whitespace.
fn is_space(c: char) -> bool {
    matches!(c as u32,
        0x09..=0x0d | 0x20 | 0xa0 | 0x1680 | 0x2000..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000 | 0xfeff)
}

/// Go's repairJSON: inside a string, a raw control character becomes its escape, and a backslash that starts no
/// valid escape is doubled.
fn repair(data: &str) -> String {
    let bytes = data.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut in_string = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if !in_string {
            out.push(byte);
            in_string = byte == b'"';
            index += 1;
            continue;
        }
        match byte {
            b'"' => {
                out.push(byte);
                in_string = false;
            }
            b'\\' => {
                if index + 1 >= bytes.len() {
                    out.extend_from_slice(b"\\\\");
                } else {
                    let next = bytes[index + 1];
                    if next == b'u'
                        && index + 5 < bytes.len()
                        && bytes[index + 2..index + 6]
                            .iter()
                            .all(u8::is_ascii_hexdigit)
                    {
                        out.extend_from_slice(&bytes[index..index + 6]);
                        index += 6;
                        continue;
                    }
                    if ESCAPES.contains(&next) {
                        out.push(byte);
                        out.push(next);
                        index += 2;
                        continue;
                    }
                    out.extend_from_slice(b"\\\\");
                }
            }
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0..=0x1f => out.extend_from_slice(format!("\\u{byte:04x}").as_bytes()),
            _ => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| data.to_owned())
}

/// The ArgumentsError Go records for the text of a finished call, or None when the text is a JSON object
/// (after the string repair) or blank.
pub(super) fn arguments_error(text: &str) -> Option<String> {
    if text.chars().all(is_space) {
        return None;
    }
    let mut candidate = text.to_owned();
    let mut error = None;
    if syntax_error(text).is_some() {
        error = syntax_error(text);
        let repaired = repair(text);
        if repaired != text {
            error = syntax_error(&repaired);
            candidate = repaired;
        }
        if error.is_none() && syntax_error(&candidate).is_some() {
            error = Some("Unexpected token in JSON".to_owned());
        }
    }
    let error = match error {
        Some(error) => error,
        None => {
            if serde_json::from_str::<serde_json::Value>(&candidate)
                .is_ok_and(|value| value.is_object())
            {
                return None;
            }
            "Tool arguments must be a JSON object".to_owned()
        }
    };
    Some(format!("{error}\n\nReceived arguments:\n{text}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3000 texts (about 2400 of them rejected) and the message Node's JSON.parse gave for each.
    #[test]
    fn syntax_errors_match_nodes_json_parse() {
        let golden: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("jsonerr.golden.json")).unwrap();
        let mut differences = Vec::new();
        for case in &golden {
            let input = case["input"].as_str().unwrap();
            let want = case["error"].as_str().map(str::to_owned);
            let got = syntax_error(input);
            if got != want {
                differences.push(format!("{input:?}\n  node: {want:?}\n  here: {got:?}"));
            }
        }
        assert!(
            differences.is_empty(),
            "{} of {} differ:\n{}",
            differences.len(),
            golden.len(),
            differences[..differences.len().min(8)].join("\n")
        );
    }

    #[test]
    fn arguments_error_is_go_s_text() {
        assert_eq!(arguments_error(r#"{"query":"x"}"#), None);
        assert_eq!(arguments_error("  "), None);
        assert_eq!(arguments_error(""), None);
        // Raw control characters and stray backslashes are repaired, as Go does.
        assert_eq!(arguments_error("{\"query\":\"a\nb\"}"), None);
        assert_eq!(arguments_error(r#"{"query":"a\xb"}"#), None);
        assert_eq!(
            arguments_error(r#"{"query":"x",}"#).unwrap(),
            "Expected double-quoted property name in JSON at position 13 (line 1 column 14)\n\nReceived arguments:\n{\"query\":\"x\",}"
        );
        assert_eq!(
            arguments_error("[1]").unwrap(),
            "Tool arguments must be a JSON object\n\nReceived arguments:\n[1]"
        );
        assert_eq!(
            arguments_error("{'a':1}").unwrap(),
            "Expected property name or '}' in JSON at position 1 (line 1 column 2)\n\nReceived arguments:\n{'a':1}"
        );
    }
}
