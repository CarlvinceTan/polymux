//! The text inside a message's `attributedBody`: an `NSAttributedString` archived as a typedstream, which newer
//! macOS writes when `text` is NULL. Only the string is read; attributes are skipped.

/// The string an archived attributed string holds, if the blob is one.
pub fn text(blob: &[u8]) -> Option<String> {
    if !blob.starts_with(b"\x04\x0bstreamtyped") {
        return None;
    }
    let class = find(blob, b"NSString")?;
    // After the class name come its version and the object's type tag; the string follows the `+` tag.
    let after = class + b"NSString".len();
    let window = &blob[after..blob.len().min(after + 16)];
    let tag = window.iter().position(|&byte| byte == b'+')?;
    let (length, start) = length(blob, after + tag + 1)?;
    let bytes = blob.get(start..start.checked_add(length)?)?;
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// A typedstream integer: one byte, or a marker followed by a little-endian 16- or 32-bit value.
fn length(blob: &[u8], at: usize) -> Option<(usize, usize)> {
    match *blob.get(at)? {
        0x81 => {
            let bytes = blob.get(at + 1..at + 3)?;
            Some((u16::from_le_bytes([bytes[0], bytes[1]]) as usize, at + 3))
        }
        0x82 => {
            let bytes = blob.get(at + 1..at + 5)?;
            Some((u32::from_le_bytes(bytes.try_into().ok()?) as usize, at + 5))
        }
        byte if byte < 0x80 => Some((byte as usize, at + 1)),
        _ => None,
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// A synthetic archive of `text` in the shape Messages writes, for tests and fixtures.
#[cfg(test)]
pub fn archive(text: &str) -> Vec<u8> {
    let mut blob = b"\x04\x0bstreamtyped\x81\xe8\x03\x84\x01@\x84\x84\x84\x12NSAttributedString\x00\x84\x84\x08NSObject\x00\x85\x92\x84\x84\x84\x08NSString\x01\x94\x84\x01+".to_vec();
    let bytes = text.as_bytes();
    match bytes.len() {
        n if n < 0x80 => blob.push(n as u8),
        n if n <= u16::MAX as usize => {
            blob.push(0x81);
            blob.extend_from_slice(&(n as u16).to_le_bytes());
        }
        n => {
            blob.push(0x82);
            blob.extend_from_slice(&(n as u32).to_le_bytes());
        }
    }
    blob.extend_from_slice(bytes);
    blob.extend_from_slice(b"\x86\x84\x02iI\x01\x00\x92\x84\x84\x84\x0cNSDictionary\x00\x94\x84\x01i\x01\x92\x86\x86");
    blob
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_of_every_length_encoding_come_back_whole() {
        for sample in ["hi", "café 🎉 /bots", &"x".repeat(200), &"long ".repeat(20_000)] {
            assert_eq!(text(&archive(sample)).as_deref(), Some(sample));
        }
    }

    #[test]
    fn anything_else_is_not_read() {
        assert_eq!(text(b""), None);
        assert_eq!(text(b"bplist00"), None);
        let mut cut = archive("hello there");
        cut.truncate(cut.len() - 40);
        assert_eq!(text(&cut), None, "a length past the end isn't read");
        let mut odd = archive("hi");
        let at = find(&odd, b"NSString").unwrap() + 12;
        odd[at] = 0x90;
        assert_eq!(text(&odd), None);
    }
}
