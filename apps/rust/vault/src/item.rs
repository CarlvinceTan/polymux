use crate::{Error, otp};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Code {
    pub id: String,
    pub value: String,
    pub used: bool,
}

/// vault.Item. `None` is Go's nil map or slice.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Item {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub url: String,
    pub fields: Option<BTreeMap<String, String>>,
    pub codes: Option<Vec<Code>>,
    pub revision: i64,
    #[serde(skip_serializing_if = "none_or_empty")]
    pub origins: Option<Vec<String>>,
}

fn none_or_empty(list: &Option<Vec<String>>) -> bool {
    list.as_ref().is_none_or(Vec::is_empty)
}

impl Item {
    pub fn field(&self, name: &str) -> &str {
        self.fields
            .as_ref()
            .and_then(|fields| fields.get(name))
            .map_or("", String::as_str)
    }
}

#[derive(Debug, Serialize)]
pub struct Summary {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub origin: String,
    pub origins: Vec<String>,
    pub fields: Vec<String>,
    pub revision: i64,
}

pub(crate) fn kind_fields(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "login" => &["username", "password", "totp", "notes"],
        "api" => &["token", "notes"],
        "card" => &["holder", "number", "expiry", "cvc", "pin", "notes"],
        "totp" => &["username", "totp", "notes"],
        "note" => &["token", "notes"],
        "recovery" => &["username", "notes"],
        "wifi" => &["ssid", "security", "username", "password", "notes"],
        "passkey" => &[
            "username",
            "rpID",
            "credentialID",
            "userHandle",
            "privateKey",
            "signCount",
            "notes",
        ],
        _ => return None,
    })
}

pub(crate) fn identifier(value: &str) -> bool {
    (1..=80).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

pub fn validate(item: &Item) -> Result<(), Error> {
    let allowed = kind_fields(&item.kind).ok_or(Error::Invalid)?;
    if !identifier(&item.id)
        || item.title.trim().is_empty()
        || item.title.len() > 256
        || !(0..1 << 53).contains(&item.revision)
    {
        return Err(Error::Invalid);
    }
    if !item.url.is_empty() {
        origin(&item.url)?;
    }
    let origins = item.origins.as_deref().unwrap_or_default();
    if origins.len() > 20
        || origins
            .iter()
            .any(|value| strict_origin(value).ok().as_ref() != Some(value))
    {
        return Err(Error::Invalid);
    }
    let (Some(fields), Some(codes)) = (&item.fields, &item.codes) else {
        return Err(Error::Invalid);
    };
    if codes.len() > 100
        || fields
            .iter()
            .any(|(key, value)| !allowed.contains(&key.as_str()) || value.len() > 16384)
    {
        return Err(Error::Invalid);
    }
    if !item.field("totp").is_empty() {
        otp(item.field("totp"), now())?;
    }
    let (mut ids, mut values) = (HashSet::new(), HashSet::new());
    for code in codes {
        if !identifier(&code.id)
            || code.value.is_empty()
            || code.value.len() > 1024
            || !ids.insert(&code.id)
            || !values.insert(&code.value)
        {
            return Err(Error::Invalid);
        }
    }
    if item.kind == "passkey" {
        passkey(item)?;
    }
    // Go measures the encoded item, where <, > and & take six bytes.
    let encoded = serde_json::to_string(item).map_err(|_| Error::Invalid)?;
    let escaped = encoded
        .chars()
        .filter(|c| matches!(c, '<' | '>' | '&'))
        .count();
    if encoded.len() + escaped * 5 > 65536 {
        return Err(Error::Invalid);
    }
    Ok(())
}

pub(crate) fn passkey(item: &Item) -> Result<(), Error> {
    let bound = origin(&item.url)?;
    let authority = bound.split_once("://").map_or("", |(_, rest)| rest);
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    let rp = item.field("rpID");
    if rp.is_empty()
        || rp != rp.to_lowercase()
        || rp.contains(['/', ':', '@', '?', '#', ' '])
        || (host != rp && !host.ends_with(&format!(".{rp}")))
        || (rp != "localhost" && psl::domain_str(rp).is_none())
    {
        return Err(Error::Invalid);
    }
    let decoded = |name: &str, limit: usize| {
        let text = item.field(name).replace('+', "-").replace('/', "_");
        URL_SAFE_NO_PAD
            .decode(text.trim_end_matches('='))
            .ok()
            .filter(|bytes| !bytes.is_empty() && bytes.len() <= limit)
            .ok_or(Error::Invalid)
    };
    decoded("credentialID", 1024)?;
    decoded("userHandle", 64)?;
    let pem = item.field("privateKey").trim();
    let body = pem
        .strip_prefix("-----BEGIN PRIVATE KEY-----")
        .and_then(|rest| rest.strip_suffix("-----END PRIVATE KEY-----"))
        .ok_or(Error::Invalid)?;
    let body: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|_| Error::Invalid)?;
    ring::signature::EcdsaKeyPair::from_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
        &der,
        &ring::rand::SystemRandom::new(),
    )
    .map_err(|_| Error::Invalid)?;
    let count = item.field("signCount");
    if !count.is_empty() && (count.starts_with('+') || count.parse::<u32>().is_err()) {
        return Err(Error::Invalid);
    }
    Ok(())
}

/// Omits field values, notes, private keys and consumed recovery codes.
pub fn summarize(item: &Item) -> Summary {
    let mut fields: Vec<String> = item
        .fields
        .iter()
        .flatten()
        .filter(|(key, value)| {
            !value.is_empty() && !["notes", "privateKey", "signCount"].contains(&key.as_str())
        })
        .map(|(key, _)| key.clone())
        .collect();
    if item.codes.iter().flatten().any(|code| !code.used) {
        fields.push("recovery".into());
    }
    fields.sort();
    Summary {
        id: item.id.clone(),
        kind: item.kind.clone(),
        title: item.title.clone(),
        origin: origin(&item.url).unwrap_or_default(),
        origins: item.origins.clone().unwrap_or_default(),
        fields,
        revision: item.revision,
    }
}

struct Parts<'a> {
    scheme: String,
    host: &'a str,
    port: &'a str,
}

// The parts of Go's url.Parse that origins depend on.
fn split(raw: &str) -> Option<Parts<'_>> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let (body, fragment) = raw.split_once('#').unwrap_or((raw, ""));
    let (scheme, rest) = body.split_once("://")?;
    let (rest, _) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
    let escapes = |text: &str| {
        let bytes = text.as_bytes();
        bytes.iter().enumerate().all(|(n, b)| {
            *b != b'%'
                || bytes
                    .get(n + 1..n + 3)
                    .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        })
    };
    if !escapes(path) || !escapes(fragment) || authority.contains('@') {
        return None;
    }
    if authority.chars().any(|c| {
        c.is_ascii() && !(c.is_ascii_alphanumeric() || "-._~!$&'()*+,;=:[]<>\"".contains(c))
    }) {
        return None;
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        host.parse::<std::net::Ipv6Addr>().ok()?;
        match rest {
            "" => (host, ""),
            _ => (host, rest.strip_prefix(':')?),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, port),
            Some(_) => return None,
            None => (authority, ""),
        }
    };
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(Parts {
        scheme: scheme.to_ascii_lowercase(),
        host,
        port,
    })
}

/// Normalizes scheme, host and port, allowing HTTP only on loopback.
pub fn origin(raw: &str) -> Result<String, Error> {
    let parts = split(raw).ok_or(Error::Invalid)?;
    if raw.len() > 2048 || (parts.host.is_empty() && parts.port.is_empty()) {
        return Err(Error::Invalid);
    }
    let mut host = parts.host.to_lowercase();
    let local = host == "localhost"
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback());
    let scheme = parts.scheme;
    if scheme != "https" && !(scheme == "http" && local) {
        return Err(Error::Invalid);
    }
    let mut port = parts.port;
    if (port == "443" && scheme == "https") || (port == "80" && scheme == "http") {
        port = "";
    }
    if host.contains(':') {
        host = format!("[{host}]");
    }
    if !port.is_empty() {
        host = format!("{host}:{port}");
    }
    Ok(format!("{scheme}://{host}"))
}

/// Accepts only a bare origin: no path, query, fragment or wildcard.
pub fn strict_origin(raw: &str) -> Result<String, Error> {
    if raw.contains(['*', '?', '#', '@', ' ', '\\']) {
        return Err(Error::Invalid);
    }
    let parts = split(raw).ok_or(Error::Invalid)?;
    let path = raw
        .split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|at| &rest[at..]))
        .unwrap_or_default();
    let host = parts.host.to_lowercase();
    if !matches!(path, "" | "/")
        || (parts.scheme == "http" && host != "localhost" && host != "127.0.0.1")
    {
        return Err(Error::Invalid);
    }
    origin(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        for (raw, want) in [
            ("https://Example.com:443/a?b#c", "https://example.com"),
            ("HTTPS://example.com:8443", "https://example.com:8443"),
            ("http://127.0.0.1:80/", "http://127.0.0.1"),
            ("https://[::1]:9", "https://[::1]:9"),
        ] {
            assert_eq!(origin(raw).as_deref(), Ok(want), "{raw}");
        }
        for raw in [
            "http://example.com",
            "https://u@example.com",
            "example.com",
            "https://a b",
            "https://x:y",
            "https://a/%zz",
        ] {
            assert!(origin(raw).is_err(), "{raw}");
        }
        assert!(strict_origin("https://example.com/path").is_err());
        assert!(strict_origin("http://[::1]").is_err());
    }
}
