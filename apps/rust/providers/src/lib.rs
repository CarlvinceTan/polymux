//! Provider rules, ported from `golang:apps/server/internal/providers`.
//!
//! PiG itself is not ported: the provider and model lists it serves arrive as a
//! fixture (`tests/meta.json`, recorded by Go), so every rule in this crate runs
//! on the same data the Go server runs on. `tests/parity.rs` replays the corpus
//! in `tests/cases.json` against `tests/go-golden.json`, the recorded behaviour
//! of the Go package.
//!
//! Two Go behaviours are deliberately not copied:
//! * `Models` appends the recommended generation models in Go's map order, which
//!   is unspecified, so this port appends them sorted by capability and the
//!   corpus compares that order.
//! * A credential's chunk and generation names carry random bytes, so the corpus
//!   records them with the random part masked.

pub mod catalogue;
pub mod codec;
pub mod connect;
pub mod credentials;
pub mod jsjson;
pub mod json;
pub mod keychain;
pub mod meta;
pub mod models;
pub mod random;
pub mod registry;
pub mod sha256;

pub use catalogue::{
    catalogue, generates, key_hint, media, preferences, preferred, recommended, settings_type,
    standalone, CATALOGUE, GENERATES, LOCAL_LEVELS, PREFERRED, RECOMMENDED, SUCCESSORS,
};
pub use connect::{active, key_id, migrate, new_connection_id, next_name, union, usable};
pub use credentials::{
    account, chunk_keys, Credential, Credentials, Error, MemoryStore, SecretStore, CHUNK, PREFIX,
};
pub use keychain::{Backend, Keychain, SERVICE};
pub use meta::{AuthKind, Meta, ModelMeta, ProviderMeta};
pub use models::{models, models_for, options, with_levels, ProviderOption};
pub use registry::{save, set_key, Refusal};
pub use sha256::{hex, sha256};
