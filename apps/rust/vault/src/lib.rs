//! Go's `packages/vault`: a KeePass file holding items other apps can also read.
//! Chromium fill and the vault agent tools are not ported.

mod browser;
mod import;
mod item;
mod keys;
mod store;
mod totp;

pub use browser::{Binding, FillPlan, PasskeyPlan, fill, passkey};
pub use import::{
    IMPORT_LIMIT, ImportError, KDBX_LIMIT, KEY_FILE_LIMIT, is_kdbx, parse_import,
    parse_import_columns, parse_kdbx,
};
pub use item::{Code, Item, Summary, origin, strict_origin, summarize, validate};
pub use keys::{FileKeys, Keys, MacKeys, WinKeys, file_backend};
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
    /// A hand-off named no field.
    Choose,
    /// Every recovery code is already used.
    NoRecovery,
    /// A browser failure, in fixed text that never echoes a value.
    Browser(&'static str),
    Io,
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Browser(text) => text,
            Self::Conflict => "vault item changed",
            Self::Missing => "vault item is unavailable",
            Self::Unavailable => "vault key is unavailable",
            Self::Invalid => "invalid vault entry",
            Self::Unbound => "vault item has no saved origin",
            Self::Origin => "vault item is bound to another origin",
            Self::Field => "the requested vault field is unavailable",
            Self::Choose => "choose a vault field",
            Self::NoRecovery => "no unused recovery code",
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
