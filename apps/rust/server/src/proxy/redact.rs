//! Go's `redact.go`: a reply streamed back with every filled value replaced.

/// What a filled value becomes, matching Go's `hidden`.
pub(super) const HIDDEN: &[u8] = b"[redacted]";

/// Streams a reply with filled values replaced, holding back just enough to
/// catch a value split across reads.
pub(super) struct Redactor {
    values: Vec<Vec<u8>>,
    keep: usize,
    pending: Vec<u8>,
}

impl Redactor {
    /// Collects the plain, URL-encoded and JSON-escaped form of each value.
    pub(super) fn new(values: &[String]) -> Self {
        let mut seen: Vec<Vec<u8>> = Vec::new();
        let mut keep = 0;
        for value in values {
            let escaped = json_body(value);
            for form in [
                value.as_bytes(),
                percent(value).as_bytes(),
                escaped.as_slice(),
            ] {
                if form.is_empty() || seen.iter().any(|other| other == form) {
                    continue;
                }
                seen.push(form.to_vec());
                keep = keep.max(form.len() - 1);
            }
        }
        Self {
            values: seen,
            keep,
            pending: Vec::new(),
        }
    }

    /// Returns the bytes that are safe to send on after this chunk.
    pub(super) fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(chunk);
        for value in &self.values {
            self.pending = replace(&self.pending, value);
        }
        let cut = self.pending.len().saturating_sub(self.keep);
        let ready = self.pending[..cut].to_vec();
        self.pending.drain(..cut);
        ready
    }

    /// Returns the last bytes once the reply has ended.
    pub(super) fn end(&mut self) -> Vec<u8> {
        // A value cannot be split any further, so everything left is safe.
        std::mem::take(&mut self.pending)
    }
}

/// Replaces every occurrence of `value` with the hidden marker.
fn replace(data: &[u8], value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut at = 0;
    while let Some(found) = find(&data[at..], value) {
        out.extend_from_slice(&data[at..at + found]);
        out.extend_from_slice(HIDDEN);
        at += found + value.len();
    }
    out.extend_from_slice(&data[at..]);
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The value as Go's JSON encoder writes it inside a string, without the quotes.
/// Go HTML-escapes `<`, `>` and `&`, which `serde_json` leaves alone.
fn json_body(value: &str) -> Vec<u8> {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.into_bytes()
}

/// The value percent-encoded the way Go's `url.QueryEscape` writes it.
fn percent(value: &str) -> String {
    crate::octet::tools::Escape::Query.apply(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_a_value_split_across_reads() {
        const SECRET: &str = "proxy-test-secret-value";
        let mut redactor = Redactor::new(&[SECRET.to_owned()]);
        let source = format!("before {SECRET} after {SECRET}");
        let mut out = Vec::new();
        for byte in source.as_bytes() {
            out.extend(redactor.feed(&[*byte]));
        }
        out.extend(redactor.end());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "before [redacted] after [redacted]"
        );
    }

    #[test]
    fn replaces_encoded_and_json_forms() {
        const SECRET: &str = "a b&c";
        let mut redactor = Redactor::new(&[SECRET.to_owned()]);
        let source = "plain a b&c query a+b%26c json a b\\u0026c";
        let mut out = redactor.feed(source.as_bytes());
        out.extend(redactor.end());
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("a b&c"), "{out}");
        assert!(!out.contains("a+b%26c"), "{out}");
        assert!(!out.contains("a b\\u0026c"), "{out}");
    }
}
