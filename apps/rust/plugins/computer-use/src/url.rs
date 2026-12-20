//! The part of Go's `url.Parse` the browser policy relies on: is this an `http(s)` URL with a host
//! and no credentials?

pub fn is_http(raw: &str) -> bool {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let (without_fragment, fragment) = raw.split_once('#').unwrap_or((raw, ""));
    if !escapes_ok(fragment) {
        return false;
    }
    let Some((scheme, rest)) = split_scheme(without_fragment) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let rest = rest.split_once('?').map_or(rest, |(path, _)| path);
    let Some(rest) = rest.strip_prefix("//") else {
        return false;
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    if authority.contains('@') || !escapes_ok(path) {
        return false;
    }
    host_name(authority).is_some_and(|host| !host.is_empty())
}

/// The scheme and what follows it. `None` when there is no usable scheme.
fn split_scheme(raw: &str) -> Option<(&str, &str)> {
    let colon = raw.find(':')?;
    let scheme = &raw[..colon];
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    valid.then(|| (scheme, &raw[colon + 1..]))
}

/// The host without its port or brackets, or `None` when Go would refuse the authority.
fn host_name(authority: &str) -> Option<&str> {
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let end = inner.find(']')?;
        (&inner[..end], &inner[end + 1..])
    } else if let Some(colon) = authority.rfind(':') {
        (&authority[..colon], &authority[colon..])
    } else {
        (authority, "")
    };
    if !(port.is_empty()
        || (port.starts_with(':') && port[1..].bytes().all(|b| b.is_ascii_digit())))
    {
        return None;
    }
    let allowed =
        |b: u8| b.is_ascii_alphanumeric() || b"-_.~!$&'()*+,;=:[]<>\"".contains(&b) || b >= 0x80;
    if !authority.bytes().all(|b| allowed(b) || b == b'%') || !escapes_ok(authority) {
        return None;
    }
    Some(host)
}

/// Every `%` starts two hex digits.
fn escapes_ok(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.iter().enumerate().all(|(i, &b)| {
        b != b'%'
            || bytes
                .get(i + 1..i + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    })
}

#[cfg(test)]
mod tests {
    use super::is_http;

    #[test]
    fn accepts_plain_http_urls() {
        for url in [
            "https://example.com",
            "HTTP://example.com:8080/a?b#c",
            "http://[::1]:3000/",
            "https://a.b/%41",
        ] {
            assert!(is_http(url), "{url}");
        }
    }

    #[test]
    fn refuses_everything_else() {
        for url in [
            "",
            "file:///example",
            "https://",
            "https:///path",
            "javascript:alert(1)",
            "//example.com",
            "https://user:pass@example.com",
            "https://user@example.com",
            "https://exa mple.com",
            "https://example.com:port",
            "https://example.com/%zz",
            "https://example.com\n",
            "example.com",
            "https:example.com",
            "ftp://example.com",
            "https://:80",
        ] {
            assert!(!is_http(url), "{url:?}");
        }
    }
}
