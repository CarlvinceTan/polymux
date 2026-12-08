//! Go's `vault/sync.go`: the embedded vault kept in step with a KeePass file in a
//! folder another service syncs. Each device keeps its own copy, so being offline
//! never blocks the vault; changes wait as `pending` until the folder is back.

use super::{Config, Open, Stamp, Store, merge::merge_into, stamp_of, write_atomic};
use crate::{Error, is_kdbx};
use keepass::{Database, DatabaseKey, config::DatabaseVersion};
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

/// `state` is "off", "synced", "pending" (changes not yet written there),
/// "unavailable" (the folder or file cannot be reached) or "locked" (the file there
/// does not open with the vault password).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatus {
    pub location: String,
    pub state: String,
    pub synced_at: i64,
}

/// Why a vault file would not open: what is there is not a vault this password opens
/// (`Locked`), or it could not be read at all.
pub(super) enum Read {
    Locked,
    Unavailable,
}

/// What `SetSync` refuses with, beyond the errors every vault call has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncError {
    /// The file there does not open with the password.
    Password,
    /// A new synced vault needs a password of at least 8 characters.
    Weak,
    /// The location is not an absolute folder or .kdbx path.
    Location,
    /// The folder cannot be reached.
    Unavailable,
    Vault(Error),
}

impl From<Error> for SyncError {
    fn from(err: Error) -> Self {
        Self::Vault(err)
    }
}

#[derive(Default)]
pub(super) struct SyncState {
    external: Option<Stamp>,
    state: &'static str,
    synced_at: Option<SystemTime>,
}

pub(super) fn read_database(path: &Path, password: &str) -> Result<Database, Read> {
    let data = fs::read(path).map_err(|_| Read::Unavailable)?;
    if !is_kdbx(&data) {
        return Err(Read::Locked);
    }
    let mut db = Database::parse(&data, DatabaseKey::new().with_password(password))
        .map_err(|_| Read::Locked)?;
    if matches!(db.config.version, DatabaseVersion::KDB4(_)) {
        db.config.version = DatabaseVersion::KDB4(1);
    }
    Ok(db)
}

/// The sync folder's own copies that services leave beside a file both devices
/// changed: iCloud "vault 2.kdbx", Syncthing "vault.sync-conflict-….kdbx", Dropbox
/// "vault (… conflicted copy …).kdbx" and Google Drive or OneDrive "vault (1).kdbx".
fn conflict_copies(path: &Path) -> Vec<PathBuf> {
    let Some(dir) = path.parent() else {
        return Vec::new();
    };
    let base = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Ok(names) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut copies: Vec<PathBuf> = names
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.strip_prefix(&base)
                .and_then(|rest| rest.strip_suffix(".kdbx"))
                .is_some_and(conflict_suffix)
        })
        .map(|entry| entry.path())
        .collect();
    copies.sort();
    copies
}

/// ' 2', ' (1)', '.sync-conflict-…' or ' (… conflicted copy …)'.
fn conflict_suffix(rest: &str) -> bool {
    if let Some(digits) = rest.strip_prefix(' ') {
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
        if let Some(inner) = digits.strip_prefix('(').and_then(|d| d.strip_suffix(')')) {
            return !inner.contains(')')
                && (inner.contains("conflicted copy")
                    || (!inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit())));
        }
    }
    rest.strip_prefix(".sync-conflict-")
        .is_some_and(|tail| !tail.is_empty() && !tail.contains('/'))
}

/// An iCloud file that is in the cloud but not on this Mac yet.
fn placeholder(path: &Path) -> bool {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    dir.join(format!(".{}.icloud", name.to_string_lossy()))
        .exists()
}

fn download(path: &Path) {
    if cfg!(target_os = "macos") {
        let _ = std::process::Command::new("/usr/bin/brctl")
            .arg("download")
            .arg(path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

impl Store {
    fn sync_path(&mut self) -> Option<PathBuf> {
        self.config()
            .ok()
            .map(|c| c.sync)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }

    fn save_config(&mut self, next: Config) -> Result<(), Error> {
        let data = serde_json::to_vec(&next).map_err(|_| Error::Io)?;
        write_atomic(&self.dir.join("config.json"), &data)?;
        self.config = Some(next);
        Ok(())
    }

    fn sync_status(&mut self) -> SyncStatus {
        let Some(path) = self.sync_path() else {
            return SyncStatus {
                location: String::new(),
                state: "off".into(),
                synced_at: 0,
            };
        };
        SyncStatus {
            location: path.to_string_lossy().into_owned(),
            state: self.sync.state.to_owned(),
            synced_at: self
                .sync
                .synced_at
                .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_millis() as i64),
        }
    }

    /// Reports the sync location after bringing in any changes from it.
    pub fn sync(&mut self) -> Result<SyncStatus, Error> {
        self.load()?;
        Ok(self.sync_status())
    }

    /// Keeps the vault in step with a KeePass file at `location`: a folder (using
    /// vault.kdbx in it) or a .kdbx path. An existing file must open with `password`,
    /// or the current vault password when it is empty, and is merged in. A new file
    /// needs a password. Either way that password becomes the vault's, so the synced
    /// file opens on other devices. An empty location turns sync off.
    pub fn set_sync(&mut self, location: &str, password: &str) -> Result<SyncStatus, SyncError> {
        self.load()?;
        if location.is_empty() {
            let mut next = self.config()?;
            next.sync = String::new();
            self.save_config(next)?;
            self.sync = SyncState::default();
            return Ok(self.sync_status());
        }
        let path = Path::new(location);
        if !path.is_absolute() {
            return Err(SyncError::Location);
        }
        let mut path: PathBuf = lexical_clean(path);
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("kdbx"))
        {
            path.push("vault.kdbx");
        }
        if path == self.file() {
            return Err(SyncError::Location);
        }
        if !path.parent().is_some_and(Path::is_dir) {
            return Err(SyncError::Unavailable);
        }
        let held = self
            .open
            .as_ref()
            .map(|open| open.password.clone())
            .ok_or(Error::Unavailable)?;
        let password = if stamp_of(&path).is_some() {
            let password = if password.is_empty() {
                held
            } else {
                password.to_owned()
            };
            read_database(&path, &password).map_err(|_| SyncError::Password)?;
            password
        } else if password.len() < 8 {
            return Err(SyncError::Weak);
        } else {
            password.to_owned()
        };
        self.rekey(&password)?;
        let mut next = self.config()?;
        next.sync = path.to_string_lossy().into_owned();
        self.save_config(next)?;
        self.sync = SyncState::default();
        self.exchange();
        let status = self.sync_status();
        match status.state.as_str() {
            "locked" => Err(SyncError::Password),
            "unavailable" | "pending" => Err(SyncError::Unavailable),
            _ => Ok(status),
        }
    }

    /// Makes `password` the vault's, keeping the held copy and the file in step.
    fn rekey(&mut self, password: &str) -> Result<(), Error> {
        let old = {
            let open = self.open.as_mut().ok_or(Error::Unavailable)?;
            if open.password == password {
                return Ok(());
            }
            open.password.clone()
        };
        self.keys
            .save(password.as_bytes())
            .map_err(|_| Error::Unavailable)?;
        if let Some(open) = self.open.as_mut() {
            open.password = password.to_owned();
        }
        if let Err(err) = self.write() {
            let _ = self.keys.save(old.as_bytes());
            return Err(err);
        }
        Ok(())
    }

    /// Brings in the sync location's changes when its file changed or a push is pending.
    pub(super) fn pull(&mut self) {
        let Some(path) = self.sync_path() else { return };
        if stamp_of(&path).is_some_and(|now| Some(now) == self.sync.external)
            && self.sync.state == "synced"
        {
            return;
        }
        self.exchange();
    }

    /// Sends local changes to the sync location; failures leave them pending.
    pub(super) fn push(&mut self) {
        if self.sync_path().is_some() {
            self.exchange();
        }
    }

    /// Merges the synced file and its conflict copies into the embedded vault, then
    /// writes the result back there when it lacks anything. The other service does
    /// the syncing.
    fn exchange(&mut self) {
        let Some(path) = self.sync_path() else { return };
        for _ in 0..3 {
            if !path.parent().is_some_and(Path::is_dir) {
                self.sync.state = "unavailable";
                return;
            }
            let before = stamp_of(&path);
            let exists = before.is_some();
            let Some(password) = self.open.as_ref().map(|open| open.password.clone()) else {
                self.sync.state = "unavailable";
                return;
            };
            let mut external = None;
            if exists {
                match read_database(&path, &password) {
                    Ok(db) => external = Some(db),
                    Err(Read::Locked) => {
                        self.sync.state = "locked";
                        return;
                    }
                    Err(Read::Unavailable) => {
                        self.sync.state = "unavailable";
                        return;
                    }
                }
            } else if placeholder(&path) {
                download(&path);
                self.sync.state = "unavailable";
                return;
            }
            let mut copies = Vec::new();
            let mut changed = false;
            let Some(Open { db, .. }) = self.open.as_mut() else {
                return;
            };
            for copy in conflict_copies(&path) {
                if let Ok(other) = read_database(&copy, &password) {
                    changed = merge_into(db, &other) || changed;
                    copies.push(copy);
                }
            }
            if let Some(external) = &external {
                changed = merge_into(db, external) || changed;
            }
            if changed && self.write().is_err() {
                self.sync.state = "pending";
                return;
            }
            let Some(Open { db, .. }) = self.open.as_mut() else {
                return;
            };
            let behind = match external.as_mut() {
                None => true,
                Some(external) => !copies.is_empty() || merge_into(external, db),
            };
            if behind {
                let now = stamp_of(&path);
                if now.is_some() != exists || now != before {
                    continue;
                }
                let written =
                    super::encode(db, &password).and_then(|data| write_atomic(&path, &data));
                if written.is_err() {
                    self.sync.state = "pending";
                    return;
                }
                for copy in copies {
                    let _ = fs::remove_file(copy);
                }
            }
            self.sync.external = stamp_of(&path);
            self.sync.state = "synced";
            self.sync.synced_at = Some(SystemTime::now());
            return;
        }
        self.sync.state = "pending";
    }

    /// Merges another vault file into this one the way a sync does, newer edits
    /// winning, without syncing with that file afterwards.
    pub fn merge_file(&mut self, path: &Path, password: &str) -> Result<(), Error> {
        let other = read_database(path, password).map_err(|read| match read {
            Read::Locked => Error::Invalid,
            Read::Unavailable => Error::Io,
        })?;
        self.mutate(|db| {
            merge_into(db, &other);
            Ok(())
        })
    }
}

/// filepath.Clean for an absolute path.
fn lexical_clean(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                clean.pop();
            }
            part => clean.push(part),
        }
    }
    clean
}
