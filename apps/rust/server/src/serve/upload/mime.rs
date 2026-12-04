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
