//! Shared plumbing for the first-party plugin services: the loopback server with bearer auth and
//! Go-style routing, JSON helpers that match Go's encoding, subprocess helpers and logging.

#[cfg(windows)]
mod event;
pub mod json;
pub mod proc;
mod server;
pub mod testing;

pub use hyper::body::Incoming;
pub use server::{
    App, Reply, Route, Server, bind, bytes_reply, os_error, plain, read_body, shutdown, status,
};
use time::{OffsetDateTime, macros::format_description};

/// Writes one slog-style text line to stderr.
pub fn log(level: &str, message: &str, attrs: &[(&str, &str)]) {
    let stamp = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let format = format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3][offset_hour sign:mandatory]:[offset_minute]"
    );
    let mut text = format!(
        "time={} level={level} msg={}",
        stamp.format(format).unwrap(),
        log_value(message)
    );
    for (key, value) in attrs {
        text.push_str(&format!(" {key}={}", log_value(value)));
    }
    eprintln!("{text}");
}

fn log_value(value: &str) -> String {
    if value.is_empty()
        || value.contains(|c: char| c.is_whitespace() || c.is_control() || "\"=\\".contains(c))
    {
        return serde_json::to_string(value).unwrap();
    }
    value.into()
}

/// A random 26-letter base32 token, like Go's `rand.Text`.
pub fn random_text() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    let read = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    // Windows has no /dev/urandom; Go's crypto/rand reads ProcessPrng there.
    #[cfg(windows)]
    // SAFETY: the buffer is writable for its length.
    let read = unsafe {
        windows_sys::Win32::Security::Cryptography::ProcessPrng(bytes.as_mut_ptr(), bytes.len())
    } != 0;
    if !read {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        bytes = nanos.to_le_bytes();
    }
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut bits = u128::from_be_bytes(bytes);
    let mut text = String::with_capacity(26);
    for _ in 0..26 {
        text.push(ALPHABET[(bits >> 123) as usize] as char);
        bits <<= 5;
    }
    text
}

/// Formats a whole-second wait the way Go prints a `time.Duration`, such as `20s` or `6m0s`.
pub fn go_duration(wait: std::time::Duration) -> String {
    let seconds = wait.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m{}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{}m{}s", seconds / 3600, seconds / 60 % 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn durations_print_like_go() {
        assert_eq!(go_duration(Duration::from_secs(20)), "20s");
        assert_eq!(go_duration(Duration::from_secs(360)), "6m0s");
    }

    #[test]
    fn random_text_is_26_base32_letters() {
        let text = random_text();
        assert_eq!(text.len(), 26);
        assert!(text.chars().all(|c| matches!(c, 'A'..='Z' | '2'..='7')));
        assert_ne!(text, random_text());
    }
}
