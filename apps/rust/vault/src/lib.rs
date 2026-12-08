//! Go's `packages/vault`: a KeePass file holding items other apps can also read.
//! Chromium fill and the vault agent tools are not ported.

mod import;
mod item;
mod keys;
mod store;
mod totp;

pub use import::{
    IMPORT_LIMIT, ImportError, KDBX_LIMIT, KEY_FILE_LIMIT, is_kdbx, parse_import, parse_kdbx,
};
pub use item::{Code, Item, Summary, origin, strict_origin, summarize, validate};
pub use keys::{FileKeys, Keys, MacKeys, file_backend};
pub use store::{Imported, Receipt, Request, Status, Store, SyncError, SyncStatus, ValuesError};
pub use totp::otp;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Conflict,
    Missing,
    Unavailable,
    Invalid,
    /// The entry has no saved origin.
    Unbound,
    /// The entry is saved for another origin.
    Origin,
    /// The entry has no value for a requested field.
    Field,
    Io,
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Conflict => "vault item changed",
            Self::Missing => "vault item is unavailable",
            Self::Unavailable => "vault key is unavailable",
            Self::Invalid => "invalid vault entry",
            Self::Unbound => "vault item has no saved origin",
            Self::Origin => "vault item is bound to another origin",
            Self::Field => "the requested vault field is unavailable",
            Self::Io => "vault file error",
        })
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self::Io
    }
}
