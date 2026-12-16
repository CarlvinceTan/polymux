//! One-time grants that let an agent finish a passkey ceremony in the browser
//! without Touch ID. `vault passkey allow` writes one for a relying party; the
//! autofill host takes it (and deletes it) in place of Touch ID for the next
//! matching request, if it hasn't expired. Anything running as the user can
//! already run `vault passkey sign` itself, so a grant opens nothing new; it
//! only lets the browser extension do the same for one site, once.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// The longest a grant may wait to be used.
pub const MAX_SECONDS: u64 = 600;

/// What a grant allows: a sign-in, or saving a new passkey.
#[derive(Clone, Copy)]
pub enum Kind {
    Sign,
    Register,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Sign => "sign",
            Kind::Register => "register",
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support/vault/agent-grants"))
}

// One file per relying party and kind; the id is checked so it can't name a path.
fn file(rp: &str, kind: Kind) -> Option<PathBuf> {
    let rp = rp.to_ascii_lowercase();
    let plain = !rp.is_empty()
        && !rp.starts_with('.')
        && rp.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    if !plain {
        return None;
    }
    dir().map(|dir| dir.join(format!("{}-{rp}", kind.name())))
}

/// Allow one ceremony of this kind for this relying party within `seconds`.
pub fn grant(rp: &str, kind: Kind, seconds: u64) -> Result<u64, String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let seconds = seconds.clamp(1, MAX_SECONDS);
    let path = file(rp, kind).ok_or("not a relying party id")?;
    if let Some(parent) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| format!("can't make {}: {e}", parent.display()))?;
    }
    let expires = now() + seconds;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(expires.to_string().as_bytes()))
        .map_err(|e| format!("can't write the grant: {e}"))?;
    Ok(seconds)
}

/// Use up the grant for this relying party and kind. True only if there was
/// one and it hadn't expired; it is deleted either way.
pub fn take(rp: &str, kind: Kind) -> bool {
    let Some(path) = file(rp, kind) else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let _ = std::fs::remove_file(&path);
    text.trim().parse::<u64>().is_ok_and(|expires| now() < expires)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_that_could_name_a_path_are_refused() {
        assert!(file("../etc", Kind::Sign).is_none());
        assert!(file("a/b", Kind::Sign).is_none());
        assert!(file("", Kind::Sign).is_none());
        assert!(file("github.com", Kind::Sign).is_some());
    }
}
