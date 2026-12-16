use std::{collections::HashMap, fs, sync::OnceLock};

// Match the Unix MIME sources and built-in defaults used by Go's mime.TypeByExtension.
static TYPES: OnceLock<HashMap<String, String>> = OnceLock::new();
const BUILTINS: &[(&str, &str)] = &[
    ("ai", "application/postscript"),
    ("apk", "application/vnd.android.package-archive"),
    ("apng", "image/apng"),
    ("avif", "image/avif"),
    ("bin", "application/octet-stream"),
    ("bmp", "image/bmp"),
    ("com", "application/octet-stream"),
    ("css", "text/css"),
    ("csv", "text/csv"),
    ("doc", "application/msword"),
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    ("ehtml", "text/html"),
    ("eml", "message/rfc822"),
    ("eps", "application/postscript"),
    ("exe", "application/octet-stream"),
    ("flac", "audio/flac"),
    ("gif", "image/gif"),
    ("gz", "application/gzip"),
    ("htm", "text/html"),
    ("html", "text/html"),
    ("ico", "image/vnd.microsoft.icon"),
    ("ics", "text/calendar"),
    ("jfif", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("jpg", "image/jpeg"),
    ("js", "text/javascript"),
    ("json", "application/json"),
    ("m4a", "audio/mp4"),
    ("mjs", "text/javascript"),
    ("mp3", "audio/mpeg"),
    ("mp4", "video/mp4"),
    ("oga", "audio/ogg"),
    ("ogg", "audio/ogg"),
    ("ogv", "video/ogg"),
    ("opus", "audio/ogg"),
    ("pdf", "application/pdf"),
    ("pjp", "image/jpeg"),
    ("pjpeg", "image/jpeg"),
    ("png", "image/png"),
    ("ppt", "application/vnd.ms-powerpoint"),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    ("ps", "application/postscript"),
    ("rdf", "application/rdf+xml"),
    ("rtf", "application/rtf"),
    ("shtml", "text/html"),
    ("svg", "image/svg+xml"),
    ("text", "text/plain"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("txt", "text/plain"),
    ("vtt", "text/vtt"),
    ("wasm", "application/wasm"),
    ("wav", "audio/wav"),
    ("weba", "audio/webm"),
    ("webm", "video/webm"),
    ("webp", "image/webp"),
    ("xbl", "text/xml"),
    ("xbm", "image/x-xbitmap"),
    ("xht", "application/xhtml+xml"),
    ("xhtml", "application/xhtml+xml"),
    ("xls", "application/vnd.ms-excel"),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    ("xml", "text/xml"),
    ("xsl", "text/xml"),
    ("zip", "application/zip"),
];

pub(crate) fn content_type(filename: &str, declared: &str) -> String {
    let known = filename
        .rsplit_once('.')
        .and_then(|(_, ext)| TYPES.get_or_init(load_types).get(&ext.to_lowercase()));
    if let Some(known) = known {
        return known.clone();
    }
    if declared.is_empty() {
        return "application/octet-stream".to_owned();
    }
    declared.split(';').next().unwrap().to_owned()
}

/// Go's `http.DetectContentType`: the MIME sniff of at most 512 leading bytes.
pub(crate) fn detect(data: &[u8]) -> String {
    let data = &data[..data.len().min(512)];
    let mut first = 0;
    while first < data.len() && matches!(data[first], b'\t' | b'\n' | 0x0c | b'\r' | b' ') {
        first += 1;
    }
    let text = &data[first..];
    for (tag, kind) in [
        (&b"<!DOCTYPE HTML"[..], "text/html"),
        (&b"<HTML"[..], "text/html"),
        (&b"<HEAD"[..], "text/html"),
        (&b"<SCRIPT"[..], "text/html"),
        (&b"<IFRAME"[..], "text/html"),
        (&b"<H1"[..], "text/html"),
        (&b"<DIV"[..], "text/html"),
        (&b"<FONT"[..], "text/html"),
        (&b"<TABLE"[..], "text/html"),
        (&b"<A"[..], "text/html"),
        (&b"<STYLE"[..], "text/html"),
        (&b"<TITLE"[..], "text/html"),
        (&b"<B"[..], "text/html"),
        (&b"<BODY"[..], "text/html"),
        (&b"<BR"[..], "text/html"),
        (&b"<P"[..], "text/html"),
        (&b"<!--"[..], "text/html"),
    ] {
        if html_sig(text, tag) {
            return kind.to_owned();
        }
    }
    if text.starts_with(b"<?xml") {
        return "text/xml".to_owned();
    }
    for (sig, kind) in [
        (&b"%PDF-"[..], "application/pdf"),
        (&b"%!PS-Adobe-"[..], "application/postscript"),
        (&b"\x00\x00\x01\x00"[..], "image/x-icon"),
        (&b"\x00\x00\x02\x00"[..], "image/x-icon"),
        (&b"BM"[..], "image/bmp"),
        (&b"GIF87a"[..], "image/gif"),
        (&b"GIF89a"[..], "image/gif"),
        (&b"\x89PNG\x0d\x0a\x1a\x0a"[..], "image/png"),
        (&b"\xff\xd8\xff"[..], "image/jpeg"),
        (&b"\x1f\x8b\x08"[..], "application/x-gzip"),
        (&b"PK\x03\x04"[..], "application/zip"),
        (&b"Rar!\x1a\x07\x00"[..], "application/x-rar-compressed"),
        (&b"Rar!\x1a\x07\x01\x00"[..], "application/x-rar-compressed"),
        (&b"\x00\x61\x73\x6d"[..], "application/wasm"),
        (&b"\x1a\x45\xdf\xa3"[..], "video/webm"),
    ] {
        if data.starts_with(sig) {
            return kind.to_owned();
        }
    }
    // Go's masked signatures: a zero in the mask skips that byte.
    for (sig, mask, kind) in [
        (
            &b"RIFF\0\0\0\0WEBPVP"[..],
            &b"\xff\xff\xff\xff\0\0\0\0\xff\xff\xff\xff\xff\xff"[..],
            "image/webp",
        ),
        (
            &b"FORM\0\0\0\0AIFF"[..],
            &b"\xff\xff\xff\xff\0\0\0\0\xff\xff\xff\xff"[..],
            "audio/aiff",
        ),
        (
            &b"RIFF\0\0\0\0AVI "[..],
            &b"\xff\xff\xff\xff\0\0\0\0\xff\xff\xff\xff"[..],
            "video/avi",
        ),
        (
            &b"RIFF\0\0\0\0WAVE"[..],
            &b"\xff\xff\xff\xff\0\0\0\0\xff\xff\xff\xff"[..],
            "audio/wave",
        ),
    ] {
        if data.len() >= sig.len()
            && sig
                .iter()
                .zip(mask)
                .zip(data)
                .all(|((expected, mask), actual)| actual & mask == *expected)
        {
            return kind.to_owned();
        }
    }
    for (sig, kind) in [
        (&b".snd"[..], "audio/basic"),
        (&b"ID3"[..], "audio/mpeg"),
        (&b"OggS\0"[..], "application/ogg"),
        (&b"MThd\0\0\0\x06"[..], "audio/midi"),
        (&b"\0\x01\0\0"[..], "font/ttf"),
        (&b"OTTO"[..], "font/otf"),
        (&b"ttcf"[..], "font/collection"),
        (&b"wOFF"[..], "font/woff"),
        (&b"wOF2"[..], "font/woff2"),
    ] {
        if data.starts_with(sig) {
            return kind.to_owned();
        }
    }
    if mp4(data) {
        return "video/mp4".to_owned();
    }
    // Any binary control byte means not text.
    for byte in &text[..text.len().min(512)] {
        if matches!(*byte, 0x00..=0x08 | 0x0b | 0x0e..=0x1a | 0x1c..=0x1f) {
            return "application/octet-stream".to_owned();
        }
    }
    "text/plain".to_owned()
}

/// Go's MP4 signature: an `ftyp` box whose major or compatible brands start with `mp4`.
fn mp4(data: &[u8]) -> bool {
    if data.len() < 12 {
        return false;
    }
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if data.len() < size || size % 4 != 0 || &data[4..8] != b"ftyp" {
        return false;
    }
    (8..size)
        .step_by(4)
        .any(|at| at != 12 && data.get(at..at + 3) == Some(&b"mp4"[..]))
}

fn html_sig(data: &[u8], tag: &[u8]) -> bool {
    if data.len() < tag.len() + 1 {
        return false;
    }
    for (index, expected) in tag.iter().enumerate() {
        let mut actual = data[index];
        if expected.is_ascii_uppercase() {
            actual &= 0xdf;
        }
        if *expected != actual {
            return false;
        }
    }
    matches!(data[tag.len()], b' ' | b'>')
}

fn load_types() -> HashMap<String, String> {
    let mut types: HashMap<_, _> = BUILTINS
        .iter()
        .map(|&(ext, mime)| (ext.to_owned(), mime.to_owned()))
        .collect();
    for source in ["/usr/local/share/mime/globs2", "/usr/share/mime/globs2"] {
        let Ok(data) = fs::read_to_string(source) else {
            continue;
        };
        for line in data.lines() {
            let mut fields = line.split(':');
            let (Some(mime), Some(glob)) = (fields.nth(1), fields.next()) else {
                continue;
            };
            let Some(ext) = glob.strip_prefix("*.") else {
                continue;
            };
            if !line.starts_with('#') && !ext.is_empty() && !ext.contains(['?', '*', '[']) {
                types
                    .entry(ext.to_owned())
                    .or_insert_with(|| mime.to_owned());
            }
        }
        return types;
    }
    for source in [
        "/etc/mime.types",
        "/etc/apache2/mime.types",
        "/etc/apache/mime.types",
        "/etc/httpd/conf/mime.types",
    ] {
        let Ok(data) = fs::read_to_string(source) else {
            continue;
        };
        for line in data.lines() {
            let mut fields = line.split_ascii_whitespace();
            let Some(mime) = fields.next().filter(|mime| !mime.starts_with('#')) else {
                continue;
            };
            for ext in fields.take_while(|ext| !ext.starts_with('#')) {
                types.insert(ext.to_owned(), mime.to_owned());
            }
        }
    }
    types
}

fn token_byte(byte: u8) -> bool {
    (b'!'..=b'~').contains(&byte) && !super::super::TSPECIAL.contains(&byte)
}

pub(super) fn is_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(token_byte)
}

pub(super) fn parse(value: &str) -> Option<(String, HashMap<String, String>)> {
    let (base, mut rest) = value
        .split_once(';')
        .map_or((value, ""), |(base, rest)| (base, rest));
    let base = base.trim().to_ascii_lowercase();
    if !base.split('/').all(is_token) || base.matches('/').count() > 1 {
        return None;
    }
    let mut params = HashMap::new();
    while !rest.trim().is_empty() {
        let (name, tail) = rest.split_once('=')?;
        let name = name.trim().to_ascii_lowercase();
        if !is_token(&name) {
            return None;
        }
        let tail = tail.trim_start();
        let (decoded, tail) = if let Some(tail) = tail.strip_prefix('"') {
            quoted(tail)?
        } else {
            let end = tail.bytes().take_while(|&b| token_byte(b)).count();
            if end == 0 {
                return None;
            }
            (tail[..end].to_owned(), &tail[end..])
        };
        if let Some(prior) = params.insert(name, decoded.clone())
            && prior != decoded
        {
            return None;
        }
        let tail = tail.trim_start();
        if tail.is_empty() {
            break;
        }
        rest = tail.strip_prefix(';')?;
    }
    for key in ["filename", "name", "boundary"] {
        if let Some(encoded) = params.get(&format!("{key}*"))
            && let Some((charset, tail)) = encoded.split_once('\'')
            && (charset.eq_ignore_ascii_case("utf-8") || charset.eq_ignore_ascii_case("us-ascii"))
            && let Some((_, encoded)) = tail.split_once('\'')
            && let Ok(decoded) = percent_encoding::percent_decode_str(encoded).decode_utf8()
        {
            params.insert(key.to_owned(), decoded.into_owned());
        }
    }
    Some((base, params))
}

fn quoted(value: &str) -> Option<(String, &str)> {
    let mut decoded = String::new();
    let mut chars = value.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '"' => return Some((decoded, &value[index + 1..])),
            '\\' if chars.peek().is_some_and(|&(_, ch)| {
                ch.is_ascii() && super::super::TSPECIAL.contains(&(ch as u8))
            }) =>
            {
                decoded.push(chars.next().unwrap().1)
            }
            '\r' | '\n' => return None,
            ch => decoded.push(ch),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::detect;

    #[test]
    fn sniffs_the_leading_bytes_like_go() {
        assert_eq!(detect(b"\x89PNG\x0d\x0a\x1a\x0a more"), "image/png");
        assert_eq!(detect(b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(detect(b"  <!doctype html><title>x"), "text/html");
        assert_eq!(detect(b"PK\x03\x04zip"), "application/zip");
        assert_eq!(detect(b"plain report\n"), "text/plain");
        assert_eq!(detect(b"\x00\x01\x02binary"), "application/octet-stream");
        assert_eq!(detect(b""), "text/plain");
    }
}
