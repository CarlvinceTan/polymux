#![doc = include_str!("../README.md")]
#![recursion_limit = "1024"]
// Optional features were removed from this copy's manifest; their cfg gates stay as upstream wrote them.
#![allow(unexpected_cfgs)]

mod compression;
pub mod config;
pub(crate) mod crypt;
pub mod db;
pub mod error;
pub(crate) mod format;

mod key;

pub use self::db::Database;

#[cfg(feature = "challenge_response")]
pub use self::key::ChallengeResponseKey;
pub use self::key::DatabaseKey;
