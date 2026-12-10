//! The optional options line of a script, ported from PiG's codemode/source.go and internal/jsonparse.

use super::js::{self, J};

pub(crate) const OPTIONS_PREFIX: &str = "// @options:";
const SUPPORTED: &str = "`max_output_tokens` and `timeout_ms`";
const MAX_TIMEOUT_MS: f64 = 2_147_483_647.0;

pub(crate) struct Parsed {
    pub(crate) code: String,
    pub(crate) max_output_tokens: Option<i64>,
    pub(crate) timeout_ms: Option<i64>,
}

fn safe_integer(value: &J) -> Option<i64> {
    match value {
        J::Num(n) if n.fract() == 0.0 && *n >= 0.0 && *n <= 9_007_199_254_740_991.0 => {
            Some(*n as i64)
        }
        _ => None,
    }
}

fn parse_options(directive: &str) -> Result<(Option<i64>, Option<i64>), String> {
    if directive.is_empty() {
        return Err(format!(
            "@options must be a JSON object with supported fields {SUPPORTED}"
        ));
    }
    if let Some(message) = syntax_error(directive) {
        return Err(format!(
            "@options must be valid JSON with supported fields {SUPPORTED}: {message}"
        ));
    }
    let Some(J::Obj(fields)) = js::parse(directive) else {
        return Err(format!(
            "@options must be a JSON object with supported fields {SUPPORTED}"
        ));
    };
    for key in fields.order() {
        if key != "max_output_tokens" && key != "timeout_ms" {
            return Err(format!("@options only supports {SUPPORTED}; got `{key}`"));
        }
    }
    let mut max = None;
    if let Some(value) = fields.get("max_output_tokens") {
        max = Some(safe_integer(value).ok_or(
            "@options field `max_output_tokens` must be a non-negative safe integer".to_owned(),
        )?);
    }
    let mut timeout = None;
    if let Some(value) = fields.get("timeout_ms") {
        match safe_integer(value) {
            Some(n) if n != 0 && (n as f64) <= MAX_TIMEOUT_MS => timeout = Some(n),
            _ => {
                return Err(
                    "@options field `timeout_ms` must be a positive integer up to 2147483647"
                        .to_owned(),
                );
            }
        }
    }
    Ok((max, timeout))
}

/// Splits an optional first-line options directive from the script.
pub(crate) fn parse(input: &str) -> Result<Parsed, String> {
    if js::trim(input).is_empty() {
        return Err("Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {\"max_output_tokens\": 1000}`.".into());
    }
    let lines: Vec<&str> = input.split('\n').collect();
    for (index, line) in lines.iter().enumerate().skip(1) {
        if js::trim_start(line).starts_with(OPTIONS_PREFIX) {
            return Err(format!(
                "The {OPTIONS_PREFIX} line must be the first line of the input; found one on line {}",
                index + 1
            ));
        }
    }
    let newline = input.find('\n');
    let first = lines[0].strip_suffix('\r').unwrap_or(lines[0]);
    let trimmed = js::trim_start(first);
    if !trimmed.starts_with(OPTIONS_PREFIX) {
        return Ok(Parsed {
            code: input.to_owned(),
            max_output_tokens: None,
            timeout_ms: None,
        });
    }
    let code = newline.map(|at| &input[at..]).unwrap_or("");
    if js::trim(code).is_empty() {
        return Err(
            "The @options line must be followed by JavaScript source on subsequent lines".into(),
        );
    }
    let (max, timeout) = parse_options(js::trim(&trimmed[OPTIONS_PREFIX.len()..]))?;
    Ok(Parsed {
        code: code.to_owned(),
        max_output_tokens: max,
        timeout_ms: timeout,
    })
}

/// V8's JSON.parse message for text that does not parse, or None when it does.
pub(crate) fn syntax_error(input: &str) -> Option<String> {
    if serde_json::from_str::<serde_json::Value>(input).is_ok() {
        return None;
    }
    let mut parser = Parser {
        text: input.encode_utf16().collect(),
        pos: 0,
    };
    let message = match parser.value() {
        Err(message) => message,
        Ok(()) => {
            parser.space();
            if parser.pos < parser.text.len() {
                parser.at("Unexpected non-whitespace character after JSON")
            } else {
                return None;
            }
        }
    };
    Some(message)
}

struct Parser {
    text: Vec<u16>,
    pos: usize,
}

type Check = Result<(), String>;

impl Parser {
    fn char(&self) -> u16 {
        self.text.get(self.pos).copied().unwrap_or(0)
    }

    fn space(&mut self) {
        while self.pos < self.text.len() && matches!(self.char(), 0x20 | 0x09 | 0x0d | 0x0a) {
            self.pos += 1;
        }
    }

    fn at(&self, message: &str) -> String {
        let (mut line, mut column) = (1, 1);
        for (i, c) in self.text[..self.pos].iter().enumerate() {
            if *c == 0x0d || *c == 0x0a {
                if *c != 0x0a || i == 0 || self.text[i - 1] != 0x0d {
                    line += 1;
                }
                column = 1;
            } else {
                column += 1;
            }
        }
        let message = if message.ends_with("JSON") {
            message.to_owned()
        } else {
            format!("{message} in JSON")
        };
        format!(
            "{message} at position {} (line {line} column {column})",
            self.pos
        )
    }

    fn units(&self, from: usize, to: usize) -> String {
        String::from_utf16_lossy(&self.text[from..to])
    }

    fn unexpected(&self) -> String {
        if self.pos == self.text.len() {
            return "Unexpected end of JSON input".into();
        }
        let c = self.text[self.pos];
        if c == b'"' as u16 {
            return self.at("Unexpected string");
        }
        if c == b'-' as u16 || (b'0' as u16..=b'9' as u16).contains(&c) {
            return self.at("Unexpected number");
        }
        let source = String::from_utf16_lossy(&self.text);
        if matches!(
            source.as_str(),
            "undefined" | "NaN" | "Infinity" | "[object Object]"
        ) {
            return format!("\"{source}\" is not valid JSON");
        }
        let (mut start, mut end) = (0, self.text.len());
        if self.text.len() > 20 {
            start = self.pos.saturating_sub(10);
            end = (self.pos + 10).min(self.text.len());
        }
        let mut message = format!(
            "Unexpected token '{}', ",
            self.units(self.pos, self.pos + 1)
        );
        if self.text.len() > 20 && self.pos >= 10 {
            message.push_str("...");
        }
        message.push('"');
        message.push_str(&self.units(start, end));
        message.push('"');
        if end < self.text.len() {
            message.push_str("...");
        }
        message.push_str(" is not valid JSON");
        message
    }

    fn digit(&self) -> bool {
        (b'0' as u16..=b'9' as u16).contains(&self.char())
    }

    fn value(&mut self) -> Check {
        self.space();
        let c = self.char();
        match c {
            0x7b => {
                self.pos += 1;
                self.space();
                if self.char() == 0x7d {
                    self.pos += 1;
                    return Ok(());
                }
                let mut key_error = "Expected property name or '}'";
                loop {
                    if self.char() != 0x22 {
                        return Err(self.at(key_error));
                    }
                    self.string()?;
                    self.space();
                    if self.char() != 0x3a {
                        return Err(self.at("Expected ':' after property name"));
                    }
                    self.pos += 1;
                    self.value()?;
                    self.space();
                    if self.char() == 0x7d {
                        self.pos += 1;
                        return Ok(());
                    }
                    if self.char() != 0x2c {
                        return Err(self.at("Expected ',' or '}' after property value"));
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
                    return Ok(());
                }
                loop {
                    self.value()?;
                    self.space();
                    if self.char() == 0x5d {
                        self.pos += 1;
                        return Ok(());
                    }
                    if self.char() != 0x2c {
                        return Err(self.at("Expected ',' or ']' after array element"));
                    }
                    self.pos += 1;
                }
            }
            0x22 => self.string(),
            0x74 | 0x66 | 0x6e => {
                let literal = match c {
                    0x74 => "true",
                    0x66 => "false",
                    _ => "null",
                };
                for expected in literal.encode_utf16() {
                    if self.char() != expected {
                        return Err(self.unexpected());
                    }
                    self.pos += 1;
                }
                Ok(())
            }
            _ => {
                if c == b'-' as u16 || self.digit() {
                    self.number()
                } else {
                    Err(self.unexpected())
                }
            }
        }
    }

    fn number(&mut self) -> Check {
        if self.char() == b'-' as u16 {
            self.pos += 1;
            if !self.digit() {
                return Err(self.at("No number after minus sign"));
            }
        }
        if self.char() == b'0' as u16 {
            self.pos += 1;
            if self.digit() {
                return Err(self.at("Unexpected number"));
            }
        } else {
            while self.digit() {
                self.pos += 1;
            }
        }
        if self.char() == b'.' as u16 {
            self.pos += 1;
            if !self.digit() {
                return Err(self.at("Unterminated fractional number"));
            }
            while self.digit() {
                self.pos += 1;
            }
        }
        if self.char() == b'e' as u16 || self.char() == b'E' as u16 {
            self.pos += 1;
            if self.char() == b'+' as u16 || self.char() == b'-' as u16 {
                self.pos += 1;
            }
            if !self.digit() {
                return Err(self.at("Exponent part is missing a number"));
            }
            while self.digit() {
                self.pos += 1;
            }
        }
        Ok(())
    }

    fn string(&mut self) -> Check {
        self.pos += 1;
        while self.pos < self.text.len() {
            let c = self.char();
            if c == 0x22 {
                self.pos += 1;
                return Ok(());
            }
            if c < 0x20 {
                return Err(self.at("Bad control character in string literal"));
            }
            self.pos += 1;
            if c != 0x5c {
                continue;
            }
            if self.pos == self.text.len() {
                return Err(self.unexpected());
            }
            let c = self.char();
            if c == b'u' as u16 {
                self.pos += 1;
                for _ in 0..4 {
                    let c = self.char();
                    let hex = self.digit()
                        || (b'a' as u16..=b'f' as u16).contains(&c)
                        || (b'A' as u16..=b'F' as u16).contains(&c);
                    if !hex {
                        return Err(self.at("Bad Unicode escape"));
                    }
                    self.pos += 1;
                }
            } else {
                let known = c < 0x80 && "\"\\/bfnrt".contains(c as u8 as char);
                if !known {
                    if c > 0xff {
                        return Err(self.unexpected());
                    }
                    return Err(self.at("Bad escaped character"));
                }
                self.pos += 1;
            }
        }
        Err(self.at("Unterminated string"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_v8_messages() {
        assert_eq!(
            syntax_error("{nope}").unwrap(),
            "Expected property name or '}' in JSON at position 1 (line 1 column 2)"
        );
        assert_eq!(syntax_error("").unwrap(), "Unexpected end of JSON input");
        assert!(syntax_error("{\"a\":1}").is_none());
    }

    #[test]
    fn splits_the_options_line() {
        let parsed = parse("// @options: {\"timeout_ms\": 5}\nreturn 1;").unwrap();
        assert_eq!(parsed.timeout_ms, Some(5));
        assert_eq!(parsed.code, "\nreturn 1;");
        assert!(parse("// @options: {\"timeout_ms\": 0}\nx").is_err());
    }
}
