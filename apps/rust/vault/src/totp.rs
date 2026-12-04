use crate::Error;
use ring::hmac;

/// vault.OTP: a Base32 seed or an otpauth URI to (code, expiry in Unix ms).
pub fn otp(seed: &str, now: i64) -> Result<(String, i64), Error> {
    let mut secret = seed.to_owned();
    let mut algorithm = "SHA1".to_owned();
    let (mut digits, mut period) = (6i64, 30i64);
    if seed.to_lowercase().starts_with("otpauth://") {
        let rest = &seed["otpauth://".len()..];
        let rest = rest.split('#').next().unwrap_or_default();
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        if path.split('/').next() != Some("totp") || seed.chars().any(|c| c.is_ascii_control()) {
            return Err(Error::Invalid);
        }
        // Go's Query drops pairs holding a semicolon and keeps the first of a repeat.
        let get = |name: &str| {
            query
                .split('&')
                .filter(|pair| !pair.contains(';'))
                .find_map(|pair| {
                    let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                    (unescape(key)? == name).then(|| unescape(value)).flatten()
                })
        };
        secret = get("secret").unwrap_or_default();
        if let Some(value) = get("algorithm") {
            algorithm = value.to_uppercase();
        }
        if let Some(value) = get("digits") {
            digits = value.parse().map_err(|_| Error::Invalid)?;
        }
        if let Some(value) = get("period") {
            period = value.parse().map_err(|_| Error::Invalid)?;
        }
    }
    if !matches!(digits, 6 | 8) || !(1..=300).contains(&period) || now < 0 {
        return Err(Error::Invalid);
    }
    let cleaned: String = secret
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_uppercase)
        .collect();
    let key = base32(cleaned.trim_end_matches('='))?;
    if !(10..=128).contains(&key.len()) {
        return Err(Error::Invalid);
    }
    let algorithm = match algorithm.as_str() {
        "SHA1" => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        "SHA256" => hmac::HMAC_SHA256,
        "SHA512" => hmac::HMAC_SHA512,
        _ => return Err(Error::Invalid),
    };
    let counter = ((now / period) as u64).to_be_bytes();
    let sum = hmac::sign(&hmac::Key::new(algorithm, &key), &counter);
    let sum = sum.as_ref();
    let offset = (sum[sum.len() - 1] & 15) as usize;
    let value = u32::from_be_bytes(sum[offset..offset + 4].try_into().unwrap()) & 0x7fff_ffff;
    let modulus = if digits == 8 { 100_000_000 } else { 1_000_000 };
    Ok((
        format!("{:0width$}", value % modulus, width = digits as usize),
        (now / period + 1) * period * 1000,
    ))
}

fn unescape(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    for (n, byte) in bytes.iter().enumerate() {
        if *byte == b'%'
            && !bytes
                .get(n + 1..n + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        {
            return None;
        }
    }
    let spaced = value.replace('+', " ");
    Some(
        percent_encoding::percent_decode_str(&spaced)
            .decode_utf8_lossy()
            .into_owned(),
    )
}

// RFC 4648 without padding, as Go decodes it: leftover bits are ignored.
fn base32(text: &str) -> Result<Vec<u8>, Error> {
    if matches!(text.len() % 8, 1 | 3 | 6) {
        return Err(Error::Invalid);
    }
    let (mut buffer, mut bits, mut out) = (0u32, 0u32, Vec::new());
    for byte in text.bytes() {
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'2'..=b'7' => byte - b'2' + 26,
            _ => return Err(Error::Invalid),
        };
        buffer = (buffer << 5 | u32::from(digit)) & 0xfff;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_vectors() {
        let seed = "otpauth://totp/x?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&digits=8";
        assert_eq!(otp(seed, 59).unwrap(), ("94287082".to_owned(), 60_000));
        assert_eq!(otp(seed, 1111111109).unwrap().0, "07081804");
        assert!(otp("short", 0).is_err());
    }
}
