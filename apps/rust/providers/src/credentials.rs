//! Credentials: how a provider key or sign-in is stored in the secret store,
//! including the chunked manifest PiG's credential JSON is kept behind.

use crate::catalogue::key_hint;
pub use crate::codec::Credential;
use crate::sha256::{hex, unhex};
use std::collections::BTreeMap;

/// Settings credentials are stored under this prefix, so they never collide with
/// a connection ID.
pub const PREFIX: &str = "settings:";

/// Hex encoding doubles each `security -i` line; keep chunks below its 4 KB
/// limit.
pub const CHUNK: usize = 1500;

/// Where a secret lives: the macOS Keychain, or the owner-only file fallback.
pub trait SecretStore {
    fn set(&mut self, id: &str, value: &[u8]) -> Result<(), String>;
    fn get(&mut self, id: &str) -> Result<Vec<u8>, String>;
    fn delete(&mut self, id: &str) -> Result<(), String>;
}

impl<T: SecretStore + ?Sized> SecretStore for Box<T> {
    fn set(&mut self, id: &str, value: &[u8]) -> Result<(), String> {
        (**self).set(id, value)
    }

    fn get(&mut self, id: &str) -> Result<Vec<u8>, String> {
        (**self).get(id)
    }

    fn delete(&mut self, id: &str) -> Result<(), String> {
        (**self).delete(id)
    }
}

/// A store held in memory, for tests and the parity replay.
#[derive(Debug, Default, Clone)]
pub struct MemoryStore {
    pub values: BTreeMap<String, Vec<u8>>,
    /// When set, the nth write fails, as a Keychain that refuses one does.
    pub fail_at: Option<usize>,
    pub writes: usize,
}

impl MemoryStore {
    /// Every secret, sorted, as text: what the parity corpus compares.
    pub fn dump(&self) -> Vec<(String, String)> {
        self.values
            .iter()
            .map(|(key, value)| (key.clone(), String::from_utf8_lossy(value).into_owned()))
            .collect()
    }
}

impl SecretStore for MemoryStore {
    fn set(&mut self, id: &str, value: &[u8]) -> Result<(), String> {
        self.writes += 1;
        if self.fail_at == Some(self.writes) {
            return Err("store unavailable".to_owned());
        }
        self.values.insert(id.to_owned(), value.to_vec());
        Ok(())
    }

    fn get(&mut self, id: &str) -> Result<Vec<u8>, String> {
        self.values
            .get(id)
            .cloned()
            .ok_or_else(|| "secret not found".to_owned())
    }

    fn delete(&mut self, id: &str) -> Result<(), String> {
        self.values.remove(id);
        Ok(())
    }
}

/// What a credential store call failed with. The text is what the Go server
/// reports; `kind` is what the parity corpus compares, because the detail behind
/// a wrapped error belongs to the encoder that raised it.
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// The secret store itself refused.
    Secret(String),
    Incomplete,
    BadManifest,
    BadGeneration,
    Decode(String),
    StoreKey(String),
    StoreChunk(String),
    Publish(String),
    Generation(String),
    /// Go's `errors.Join` of several failures.
    Joined(Vec<Error>),
}

impl Error {
    /// How the message classifies, so the two ports can be compared.
    pub fn kind(&self) -> String {
        match self {
            Error::Secret(_) => "secret".to_owned(),
            Error::Incomplete => "incomplete".to_owned(),
            Error::BadManifest => "manifest".to_owned(),
            Error::BadGeneration => "generation".to_owned(),
            Error::Decode(_) => "decode".to_owned(),
            Error::StoreKey(_) => "store-key".to_owned(),
            Error::StoreChunk(_) => "store-chunk".to_owned(),
            Error::Publish(_) => "publish".to_owned(),
            Error::Generation(_) => "generation".to_owned(),
            Error::Joined(parts) => parts.iter().map(Error::kind).collect::<Vec<_>>().join("+"),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Secret(message) => f.write_str(message),
            Error::Incomplete => f.write_str("incomplete provider credential"),
            Error::BadManifest => f.write_str("invalid provider credential manifest"),
            Error::BadGeneration => f.write_str("invalid provider credential generation"),
            Error::Decode(detail) => write!(f, "decode provider credential: {detail}"),
            Error::StoreKey(detail) => write!(f, "store provider key: {detail}"),
            Error::StoreChunk(detail) => write!(f, "store credential chunk: {detail}"),
            Error::Publish(detail) => write!(f, "publish provider credential: {detail}"),
            Error::Generation(detail) => write!(f, "create credential generation: {detail}"),
            Error::Joined(parts) => {
                let text = parts
                    .iter()
                    .map(|part| part.to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                f.write_str(&text)
            }
        }
    }
}

/// The chunk keys a manifest names, as `chunkKeys` lists them.
pub fn chunk_keys(id: &str, meta: &str) -> Result<Vec<String>, Error> {
    let (generation, size) = match meta.split_once(':') {
        Some(parts) => parts,
        None => return Err(Error::BadManifest),
    };
    let Ok(count) = size.parse::<i64>() else {
        return Err(Error::BadManifest);
    };
    if count < 1 || count > 1024 || generation.len() != 16 {
        return Err(Error::BadManifest);
    }
    if unhex(generation).is_none() {
        return Err(Error::BadGeneration);
    }
    Ok((0..count)
        .map(|index| format!("{id}.{generation}.{index}"))
        .collect())
}

/// The credential store the Settings server uses: PiG credentials as chunked
/// JSON, alongside the bare API keys media providers read.
pub struct Credentials<S: SecretStore> {
    secrets: S,
}

impl<S: SecretStore> Credentials<S> {
    pub fn new(secrets: S) -> Self {
        Credentials { secrets }
    }

    pub fn secrets(&self) -> &S {
        &self.secrets
    }

    pub fn secrets_mut(&mut self) -> &mut S {
        &mut self.secrets
    }

    /// How to show a provider's credential: its type, and a hint at its key.
    pub fn describe(&mut self, id: &str) -> (String, String) {
        match self.read(id) {
            Ok(Some(credential)) if credential.is_api_key() && !credential.key.is_empty() => {
                let key = String::from_utf8_lossy(&credential.key);
                (
                    String::from_utf8_lossy(&credential.kind).into_owned(),
                    key_hint(&key),
                )
            }
            Ok(Some(credential)) => (
                String::from_utf8_lossy(&credential.kind).into_owned(),
                String::new(),
            ),
            _ => (String::new(), String::new()),
        }
    }

    /// The credential stored under an ID that may carry the Settings prefix.
    pub fn read_prefixed(&mut self, id: &str) -> Result<Option<Credential>, Error> {
        self.read(account(id))
    }

    pub fn read(&mut self, id: &str) -> Result<Option<Credential>, Error> {
        let manifest = self.text(&format!("{id}#auth")).unwrap_or_default();
        if !manifest.is_empty() {
            let keys = chunk_keys(&format!("{id}#auth"), &String::from_utf8_lossy(&manifest))?;
            let mut data = Vec::new();
            for key in keys {
                let part = self.text(&key).unwrap_or_default();
                if part.is_empty() {
                    return Err(Error::Incomplete);
                }
                data.extend_from_slice(&part);
            }
            return Credential::decoded(&String::from_utf8_lossy(&data))
                .map(Some)
                .map_err(|detail| Error::Decode(detail));
        }
        let key = self.text(id).unwrap_or_default();
        if !key.is_empty() {
            return Ok(Some(Credential::api_key(&String::from_utf8_lossy(&key))));
        }
        Ok(None)
    }

    /// Stores a credential. Go returns the new credential even when the cleanup
    /// behind it fails, so both come back.
    pub fn modify<F>(&mut self, id: &str, change: F) -> (Option<Credential>, Option<Error>)
    where
        F: FnOnce(Option<&Credential>) -> Result<Option<Credential>, Error>,
    {
        let id = account(id).to_owned();
        let current = match self.read(&id) {
            Ok(credential) => credential,
            Err(error) => return (None, Some(error)),
        };
        let next = match change(current.as_ref()) {
            Ok(Some(next)) => next,
            Ok(None) => return (current, None),
            Err(error) => return (current, Some(error)),
        };
        let bare_key = next.is_api_key()
            && !next.key.is_empty()
            && next.env.as_ref().is_none_or(|env| env.is_empty())
            && !next.has_extra()
            && next.key.len() <= CHUNK;
        if bare_key {
            if let Err(detail) = self.secrets.set(&id, &next.key) {
                return (None, Some(Error::StoreKey(detail)));
            }
            let cleanup = self.drop_manifest(&format!("{id}#auth"));
            return (Some(next), cleanup.err());
        }
        let data = match next.encoded() {
            Ok(data) => data,
            Err(detail) => return (None, Some(Error::Decode(detail))),
        };
        if let Err(error) = self.put(&format!("{id}#auth"), data.as_bytes()) {
            return (None, Some(error));
        }
        let cleanup = self.remove(&id);
        (Some(next), cleanup.err())
    }

    /// Stores an API key before its connection is saved.
    pub fn store_key(&mut self, connection: &str, key: &str) -> Result<(), Error> {
        self.modify(&format!("{PREFIX}{connection}"), |_| {
            Ok(Some(Credential::api_key(key)))
        })
        .1
        .map_or(Ok(()), Err)
    }

    pub fn delete(&mut self, id: &str) -> Result<(), Error> {
        let id = account(id).to_owned();
        let mut parts = Vec::new();
        if let Err(error) = self.drop_manifest(&format!("{id}#auth")) {
            parts.push(error);
        }
        if let Err(error) = self.remove(&id) {
            parts.push(error);
        }
        match parts.is_empty() {
            true => Ok(()),
            false => Err(Error::Joined(parts)),
        }
    }

    /// Publishes a manifest last, so a failed refresh leaves the old credential
    /// readable.
    fn put(&mut self, id: &str, value: &[u8]) -> Result<(), Error> {
        let old = self.text(id).unwrap_or_default();
        let Some(bytes) = random_bytes(8) else {
            return Err(Error::Generation("no random source".to_owned()));
        };
        let generation = hex(&bytes);
        let meta = format!("{generation}:{}", (value.len() + CHUNK - 1) / CHUNK);
        let keys = chunk_keys(id, &meta)?;
        let mut failure: Option<Error> = None;
        for (index, key) in keys.iter().enumerate() {
            let start = index * CHUNK;
            let end = ((index + 1) * CHUNK).min(value.len());
            if let Err(detail) = self.secrets.set(key, &value[start..end]) {
                failure = Some(Error::StoreChunk(detail));
                break;
            }
        }
        if failure.is_none() {
            if let Err(detail) = self.secrets.set(id, meta.as_bytes()) {
                failure = Some(Error::Publish(detail));
            }
        }
        if let Some(error) = failure {
            let mut parts = vec![error];
            for key in &keys {
                if let Err(error) = self.remove(key) {
                    parts.push(error);
                }
            }
            return Err(Error::Joined(parts));
        }
        // Once published, cleanup must not remove the new generation on failure.
        if !old.is_empty() {
            if let Ok(previous) = chunk_keys(id, &String::from_utf8_lossy(&old)) {
                for key in previous {
                    let _ = self.remove(&key);
                }
            }
        }
        Ok(())
    }

    fn drop_manifest(&mut self, id: &str) -> Result<(), Error> {
        let meta = self.text(id).unwrap_or_default();
        if meta.is_empty() {
            return Ok(());
        }
        let keys = chunk_keys(id, &String::from_utf8_lossy(&meta))?;
        for key in &keys {
            self.remove(key)?;
        }
        self.remove(id)
    }

    fn remove(&mut self, id: &str) -> Result<(), Error> {
        match self.secrets.get(id) {
            Ok(value) if !value.is_empty() => self.secrets.delete(id).map_err(Error::Secret),
            _ => Ok(()),
        }
    }

    fn text(&mut self, id: &str) -> Result<Vec<u8>, Error> {
        self.secrets.get(id).map_err(Error::Secret)
    }
}

/// Drops the `settings:` prefix a Settings credential is stored under.
pub fn account(id: &str) -> &str {
    id.strip_prefix(PREFIX).unwrap_or(id)
}

fn random_bytes(count: usize) -> Option<Vec<u8>> {
    let mut bytes = vec![0u8; count];
    crate::random::fill(&mut bytes).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::text;

    fn api_key(key: &str) -> Credential {
        Credential::api_key(key)
    }

    #[test]
    fn a_short_key_is_stored_bare() {
        let mut store = Credentials::new(MemoryStore::default());
        let (next, error) = store.modify("one", |_| Ok(Some(api_key("a-key"))));
        assert!(error.is_none());
        assert_eq!(next.unwrap().key, text("a-key"));
        assert_eq!(
            store.secrets().dump(),
            vec![("one".to_owned(), "a-key".to_owned())]
        );
        assert_eq!(store.read("one").unwrap().unwrap().key, text("a-key"));
        assert_eq!(
            store.describe("one"),
            ("api_key".to_owned(), "••••••••".to_owned())
        );
        store.delete("one").unwrap();
        assert!(store.secrets().values.is_empty());
        assert_eq!(store.describe("one"), (String::new(), String::new()));
    }

    #[test]
    fn a_sign_in_is_chunked_and_survives_a_failed_refresh() {
        let mut store = Credentials::new(MemoryStore::default());
        let long = "token".repeat(3000);
        let (next, error) = store.modify("one", |_| {
            Ok(Some(Credential {
                kind: text("oauth"),
                access: text(&long),
                refresh: text("refresh"),
                expires: 123,
                ..Default::default()
            }))
        });
        assert!(error.is_none() && next.is_some());
        for (_, value) in store.secrets().dump() {
            assert!(value.len() <= CHUNK, "a chunk exceeds one keychain line");
        }
        assert_eq!(store.read("one").unwrap().unwrap().access, text(&long));
        assert_eq!(store.describe("one"), ("oauth".to_owned(), String::new()));

        // A failed write keeps the previous sign-in and leaves no chunks behind.
        let before = store.secrets().values.len();
        store.secrets_mut().writes = 0;
        store.secrets_mut().fail_at = Some(2);
        let (_, error) = store.modify("one", |_| {
            Ok(Some(Credential {
                kind: text("oauth"),
                access: text(&"x".repeat(CHUNK * 3)),
                refresh: text("new"),
                ..Default::default()
            }))
        });
        assert_eq!(error.unwrap().kind(), "store-chunk");
        assert_eq!(store.read("one").unwrap().unwrap().access, text(&long));
        assert_eq!(store.secrets().values.len(), before, "chunks leaked");
    }

    #[test]
    fn a_credential_switches_between_forms() {
        let mut store = Credentials::new(MemoryStore::default());
        let sign_in = Credential {
            kind: text("oauth"),
            access: text("access"),
            refresh: text("refresh"),
            ..Default::default()
        };
        let with_env = Credential {
            env: Some(BTreeMap::from([(
                text("GOOGLE_CLOUD_PROJECT"),
                text("project"),
            )])),
            ..api_key("")
        };
        for next in [sign_in, api_key("replacement-key"), with_env] {
            let (stored, error) = store.modify("one", |_| Ok(Some(next.clone())));
            assert!(error.is_none());
            assert_eq!(stored.unwrap(), next);
            assert_eq!(store.read("one").unwrap().unwrap(), next);
        }
        store.delete("one").unwrap();
        assert!(store.secrets().values.is_empty(), "stale secrets survived");
    }

    #[test]
    fn manifests_are_checked_as_gos_are() {
        let generation = "0123456789abcdef";
        assert_eq!(
            chunk_keys("c#auth", &format!("{generation}:2"))
                .unwrap()
                .len(),
            2
        );
        let first = format!("c#auth.{generation}.0");
        assert_eq!(
            chunk_keys("c#auth", &format!("{generation}:2")).unwrap()[0],
            first
        );
        for bad in [
            "",
            "no-colon",
            "0123456789abc:1",
            "zz23456789abcdef:1",
            "0123456789abcdef:0",
            "0123456789abcdef:1025",
            "0123456789abcdef:x",
            "0123456789abcdef: 1",
            "0123456789abcdef:-2",
        ] {
            assert_ne!(
                chunk_keys("c#auth", bad).err().unwrap().kind(),
                "none",
                "{bad}"
            );
        }
        assert_eq!(
            chunk_keys("c#auth", "zz23456789abcdef:1")
                .err()
                .unwrap()
                .kind(),
            "generation"
        );
    }

    #[test]
    fn a_broken_credential_is_reported_not_stored() {
        let mut secrets = MemoryStore::default();
        secrets
            .values
            .insert("one#auth".to_owned(), b"deadbeefdeadbeef:1".to_vec());
        secrets.values.insert(
            "one#auth.deadbeefdeadbeef.0".to_owned(),
            b"{not json".to_vec(),
        );
        let mut store = Credentials::new(secrets);
        assert_eq!(store.read("one").err().unwrap().kind(), "decode");

        let mut secrets = MemoryStore::default();
        secrets
            .values
            .insert("one#auth".to_owned(), b"ffffffffffffffff:1".to_vec());
        let mut store = Credentials::new(secrets);
        assert_eq!(store.read("one").err().unwrap().kind(), "incomplete");
    }

    #[test]
    fn a_bare_key_replaces_a_chunked_credential() {
        let mut secrets = MemoryStore::default();
        secrets
            .values
            .insert("one#auth".to_owned(), b"deadbeefdeadbeef:1".to_vec());
        secrets.values.insert(
            "one#auth.deadbeefdeadbeef.0".to_owned(),
            b"{\"type\":\"oauth\",\"refresh\":\"\",\"access\":\"a\",\"expires\":0}".to_vec(),
        );
        let mut store = Credentials::new(secrets);
        let (next, error) = store.modify("one", |_| Ok(Some(api_key("replacement"))));
        assert!(error.is_none());
        assert_eq!(next.unwrap().key, text("replacement"));
        assert_eq!(
            store.secrets().dump(),
            vec![("one".to_owned(), "replacement".to_owned())]
        );
    }
}
