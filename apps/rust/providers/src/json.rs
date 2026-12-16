//! JSON helpers shared by this crate's writers.

/// Rewrites a raw token the way Go's encoder rewrites a `json.RawMessage`:
/// insignificant whitespace is dropped and HTML characters and line separators
/// inside strings are escaped. Everything else, including a number's spelling
/// and a nested object's repeated keys, survives exactly as written.
pub fn compact_escape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut at = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b' ' | b'\t' | b'\r' | b'\n' => at += 1,
            b'"' => {
                out.push(b'"');
                at += 1;
                while at < bytes.len() {
                    match bytes[at] {
                        b'"' => {
                            out.push(b'"');
                            at += 1;
                            break;
                        }
                        b'\\' if at + 1 < bytes.len() => {
                            out.push(b'\\');
                            out.push(bytes[at + 1]);
                            at += 2;
                        }
                        b'<' => {
                            out.extend_from_slice(b"\\u003c");
                            at += 1;
                        }
                        b'>' => {
                            out.extend_from_slice(b"\\u003e");
                            at += 1;
                        }
                        b'&' => {
                            out.extend_from_slice(b"\\u0026");
                            at += 1;
                        }
                        0xe2 if at + 2 < bytes.len()
                            && bytes[at + 1] == 0x80
                            && (bytes[at + 2] == 0xa8 || bytes[at + 2] == 0xa9) =>
                        {
                            let last = if bytes[at + 2] == 0xa8 { b'8' } else { b'9' };
                            out.push(b'\\');
                            out.extend_from_slice(b"u202");
                            out.push(last);
                            at += 3;
                        }
                        byte => {
                            out.push(byte);
                            at += 1;
                        }
                    }
                }
            }
            byte => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_compacts_and_escapes() {
        assert_eq!(
            compact_escape(r#"{"b" : 1.50 , "a" : "<x>&"}"#),
            r#"{"b":1.50,"a":"\u003cx\u003e\u0026"}"#
        );
        assert_eq!(compact_escape("1e21"), "1e21");
        assert_eq!(compact_escape("\"a\\u2028b\""), "\"a\\u2028b\"");
        assert_eq!(compact_escape("\"a\u{2028}b\""), "\"a\\u2028b\"");
    }
}
