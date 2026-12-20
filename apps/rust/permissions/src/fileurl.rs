//! The part of Go's url.Parse the plugin needs: the Path of a `file:` URL, or None when the text
//! isn't one or Go would refuse it.

use std::net::Ipv6Addr;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Path,
    Host,
    Zone,
    UserPassword,
    Fragment,
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn unhex(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        _ => b - b'A' + 10,
    }
}

fn should_escape(c: u8, mode: Mode) -> bool {
    if c.is_ascii_alphanumeric() {
        return false;
    }
    if matches!(mode, Mode::Host | Mode::Zone)
        && matches!(
            c,
            b'!' | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'['
                | b']'
                | b'<'
                | b'>'
                | b'"'
        )
    {
        return false;
    }
    if matches!(c, b'-' | b'_' | b'.' | b'~') {
        return false;
    }
    true
}

fn unescape(s: &str, mode: Mode) -> Option<String> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut any = false;
    while i < b.len() {
        match b[i] {
            b'%' => {
                any = true;
                if i + 2 >= b.len() || !is_hex(b[i + 1]) || !is_hex(b[i + 2]) {
                    return None;
                }
                if mode == Mode::Host && unhex(b[i + 1]) < 8 && &b[i..i + 3] != b"%25" {
                    return None;
                }
                if mode == Mode::Zone {
                    let v = unhex(b[i + 1]) << 4 | unhex(b[i + 2]);
                    if &b[i..i + 3] != b"%25" && v != b' ' && should_escape(v, Mode::Host) {
                        return None;
                    }
                }
                i += 3;
            }
            c => {
                if matches!(mode, Mode::Host | Mode::Zone) && c < 0x80 && should_escape(c, mode) {
                    return None;
                }
                i += 1;
            }
        }
    }
    if !any {
        return Some(s.to_string());
    }
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(unhex(b[i + 1]) << 4 | unhex(b[i + 2]));
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

fn valid_optional_port(port: &str) -> bool {
    match port.strip_prefix(':') {
        None => port.is_empty(),
        Some(digits) => digits.bytes().all(|b| b.is_ascii_digit()),
    }
}

fn parse_host(host: &str) -> Option<()> {
    if let Some(open) = host.rfind('[') {
        if open > 0 {
            return None;
        }
        let close = host.rfind(']')?;
        if !valid_optional_port(&host[close + 1..]) {
            return None;
        }
        unescape(&host[close + 1..], Mode::Host)?;
        let hostname = &host[1..close];
        let address = match hostname.find("%25") {
            Some(zone) => {
                unescape(&hostname[..zone], Mode::Host)?;
                unescape(&hostname[zone..], Mode::Zone)?;
                hostname[..zone].to_string()
            }
            None => unescape(hostname, Mode::Host)?,
        };
        address.parse::<Ipv6Addr>().ok()?;
        return Some(());
    }
    if let Some(first) = host.find(':') {
        let last = host.rfind(':').unwrap_or(first);
        if !valid_optional_port(&host[last..]) {
            return None;
        }
    }
    unescape(host, Mode::Host).map(|_| ())
}

fn parse_authority(authority: &str) -> Option<()> {
    let (host, userinfo) = match authority.rfind('@') {
        Some(i) => (&authority[i + 1..], Some(&authority[..i])),
        None => (authority, None),
    };
    parse_host(host)?;
    if let Some(userinfo) = userinfo {
        let valid = userinfo.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '-' | '.'
                        | '_'
                        | ':'
                        | '~'
                        | '!'
                        | '$'
                        | '&'
                        | '\''
                        | '('
                        | ')'
                        | '*'
                        | '+'
                        | ','
                        | ';'
                        | '='
                        | '%'
                        | '@'
                )
        });
        if !valid {
            return None;
        }
        match userinfo.split_once(':') {
            None => {
                unescape(userinfo, Mode::UserPassword)?;
            }
            Some((user, password)) => {
                unescape(user, Mode::UserPassword)?;
                unescape(password, Mode::UserPassword)?;
            }
        }
    }
    Some(())
}

/// The URL's Path when it parses as a `file:` URL.
pub fn file_path(raw: &str) -> Option<String> {
    let (url, fragment) = match raw.split_once('#') {
        Some((url, fragment)) => (url, Some(fragment)),
        None => (raw, None),
    };
    if url.bytes().any(|b| b < b' ' || b == 0x7f) {
        return None;
    }
    // The scheme: letters first, then letters, digits, "+", "-" or ".", ending at ":".
    let mut end = None;
    for (i, c) in url.bytes().enumerate() {
        match c {
            b'a'..=b'z' | b'A'..=b'Z' => {}
            b'0'..=b'9' | b'+' | b'-' | b'.' => {
                if i == 0 {
                    return None;
                }
            }
            b':' => {
                if i == 0 {
                    return None;
                }
                end = Some(i);
                break;
            }
            _ => return None,
        }
    }
    let end = end?;
    if !url[..end].eq_ignore_ascii_case("file") {
        return None;
    }
    let mut rest = &url[end + 1..];
    if rest.ends_with('?') && rest.matches('?').count() == 1 {
        rest = &rest[..rest.len() - 1];
    } else if let Some((before, _)) = rest.split_once('?') {
        rest = before;
    }
    let path = if !rest.starts_with('/') {
        String::new()
    } else if let Some(after) = rest.strip_prefix("//") {
        let (authority, path) = match after.find('/') {
            Some(i) => (&after[..i], &after[i..]),
            None => (after, ""),
        };
        parse_authority(authority)?;
        unescape(path, Mode::Path)?
    } else {
        unescape(rest, Mode::Path)?
    };
    if let Some(fragment) = fragment {
        if !fragment.is_empty() {
            unescape(fragment, Mode::Fragment)?;
        }
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::file_path;

    #[test]
    fn reads_file_urls() {
        assert_eq!(file_path("file:///a/b").as_deref(), Some("/a/b"));
        assert_eq!(
            file_path("FILE://host/a%2Essh/x").as_deref(),
            Some("/a.ssh/x")
        );
        assert_eq!(file_path("file:rel").as_deref(), Some(""));
        assert_eq!(file_path("file:///a%zz"), None);
        assert_eq!(file_path("http://x/a"), None);
        assert_eq!(file_path("plain/path"), None);
    }
}
