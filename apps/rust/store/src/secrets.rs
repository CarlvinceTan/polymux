use crate::{Store, clock};
use rand::SecureRandom;
use ring::{aead, rand};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::Arc,
};
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Credential {
    #[serde(deserialize_with = "null_default")]
    pub name: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub kind: String,
    #[serde(deserialize_with = "null_default")]
    pub origin: String,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_default"
    )]
    pub origins: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    pub header: String,
    #[serde(deserialize_with = "null_default")]
    pub scheme: String,
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "null_default")]
    pub expires_at: i64,
    #[serde(skip_serializing_if = "is_false", deserialize_with = "null_default")]
    pub ephemeral: bool,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub value: String,
}

fn null_default<'de, D: serde::Deserializer<'de>, T: Default + Deserialize<'de>>(
    input: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(input)?.unwrap_or_default())
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Credential {
    pub fn allows(&self, origin: &str) -> bool {
        self.origin == origin || self.origins.iter().any(|bound| bound == origin)
    }

    pub fn is_ssh(&self) -> bool {
        self.kind == "ssh"
    }

    fn expired(&self, now: i64) -> bool {
        self.expires_at > 0 && now >= self.expires_at
    }

    fn valid(&self, owner: &str) -> bool {
        !owner.is_empty()
            && valid_credential_name(&self.name)
            && (1..=16_384).contains(&self.value.len())
    }
}

pub fn valid_credential_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

#[derive(Debug)]
pub enum CredentialError {
    Missing,
    MissingKey,
    InvalidKey,
    Invalid,
    InvalidSealed,
    Identity,
    Crypto,
    Decrypt,
    WrongStore,
    Import(Vec<CredentialError>),
    Io(std::io::Error),
    Database(rusqlite::Error),
}

impl From<std::io::Error> for CredentialError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for CredentialError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("credential is unavailable"),
            Self::MissingKey => f.write_str("credential encryption key is missing"),
            Self::InvalidKey => f.write_str("invalid credential encryption key"),
            Self::Invalid => f.write_str("invalid credential"),
            Self::InvalidSealed => f.write_str("invalid encrypted credential"),
            Self::Identity => f.write_str("credential identity mismatch"),
            Self::Crypto => f.write_str("cannot seal credential"),
            Self::Decrypt => f.write_str("cannot decrypt credential"),
            Self::WrongStore => f.write_str("credential store belongs to another database"),
            Self::Import(errors) => {
                for (i, error) in errors.iter().enumerate() {
                    if i > 0 {
                        writeln!(f)?;
                    }
                    error.fmt(f)?;
                }
                Ok(())
            }
            Self::Io(error) => error.fmt(f),
            Self::Database(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for CredentialError {}

/// The server's sealing key and ephemeral credentials, independent of a connection borrow.
pub struct CredentialStore {
    database: Arc<()>,
    key: aead::LessSafeKey,
    memory: HashMap<String, HashMap<String, Credential>>,
}

/// Decrypted durable credentials awaiting re-sealing in a destination store.
pub struct CredentialImports(Vec<(String, Credential)>);

impl CredentialStore {
    pub fn open(store: &Store, dir: &Path) -> Result<Self, CredentialError> {
        let db = &store.0;
        db.execute(
            "CREATE TABLE IF NOT EXISTS credentials (owner TEXT NOT NULL, name TEXT NOT NULL, data BLOB NOT NULL, PRIMARY KEY(owner,name))",
            [],
        )?;
        let mut parent = fs::DirBuilder::new();
        parent.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            parent.mode(0o700);
        }
        parent.create(dir)?;
        let key_path = dir.join("key");
        let key = match fs::read(&key_path) {
            Ok(key) => Zeroizing::new(key),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let count: i64 =
                    db.query_row("SELECT count(*) FROM credentials", [], |row| row.get(0))?;
                if count != 0 {
                    return Err(CredentialError::MissingKey);
                }
                let mut key = Zeroizing::new(vec![0u8; 32]);
                rand::SystemRandom::new()
                    .fill(&mut key)
                    .map_err(|_| CredentialError::Crypto)?;
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.open(&key_path)?;
                let write = file.write_all(&key);
                let close = close_key(file);
                write.and(close)?;
                key
            }
            Err(error) => return Err(error.into()),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600))?;
        }
        let key = aead::UnboundKey::new(&aead::AES_256_GCM, &key)
            .map_err(|_| CredentialError::InvalidKey)?;
        Ok(Self {
            database: Arc::clone(&store.1),
            key: aead::LessSafeKey::new(key),
            memory: HashMap::new(),
        })
    }

    pub fn read_imports(store: &Store, dir: &Path) -> Result<CredentialImports, CredentialError> {
        let source = Self::open(store, dir)?;
        let owners = {
            let mut query = store.0.prepare("SELECT DISTINCT owner FROM credentials")?;
            query
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut rows = Vec::new();
        for owner in owners {
            rows.extend(
                source
                    .all(store, &owner)
                    .into_iter()
                    .map(|record| (owner.clone(), record)),
            );
        }
        Ok(CredentialImports(rows))
    }

    pub fn apply_imports(
        &mut self,
        store: &Store,
        imports: CredentialImports,
    ) -> Result<(), CredentialError> {
        self.check(store)?;
        let mut errors = Vec::new();
        for (owner, credential) in imports.0 {
            if self.get(store, &owner, &credential.name).is_ok() {
                continue;
            }
            if let Err(error) = self.save(store, &owner, credential) {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(CredentialError::Import(errors))
        }
    }

    fn check(&self, store: &Store) -> Result<(), CredentialError> {
        if Arc::ptr_eq(&self.database, &store.1) {
            Ok(())
        } else {
            Err(CredentialError::WrongStore)
        }
    }

    pub fn seal(&self, owner: &str, credential: &Credential) -> Result<Vec<u8>, CredentialError> {
        if !credential.valid(owner) {
            return Err(CredentialError::Invalid);
        }
        let mut plain = Zeroizing::new(
            polymux_settings::to_json(credential)
                .ok_or(CredentialError::Invalid)?
                .into_bytes(),
        );
        let mut nonce = [0u8; aead::NONCE_LEN];
        rand::SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| CredentialError::Crypto)?;
        let tag = self
            .key
            .seal_in_place_separate_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(aad(owner, &credential.name)),
                &mut plain,
            )
            .map_err(|_| CredentialError::Crypto)?;
        let mut sealed = nonce.to_vec();
        sealed.extend_from_slice(&plain);
        sealed.extend_from_slice(tag.as_ref());
        Ok(sealed)
    }

    fn open_row(
        &self,
        owner: &str,
        name: &str,
        data: &[u8],
    ) -> Result<Credential, CredentialError> {
        let (nonce, ciphertext) = data
            .split_at_checked(aead::NONCE_LEN)
            .ok_or(CredentialError::InvalidSealed)?;
        let nonce = aead::Nonce::try_assume_unique_for_key(nonce)
            .map_err(|_| CredentialError::InvalidSealed)?;
        let mut contents = Zeroizing::new(ciphertext.to_vec());
        let plain = self
            .key
            .open_in_place(nonce, aead::Aad::from(aad(owner, name)), &mut contents)
            .map_err(|_| CredentialError::Decrypt)?;
        let credential: Credential =
            serde_json::from_slice(plain).map_err(|_| CredentialError::InvalidSealed)?;
        if credential.name != name {
            return Err(CredentialError::Identity);
        }
        Ok(credential)
    }

    pub fn save(
        &mut self,
        store: &Store,
        owner: &str,
        credential: Credential,
    ) -> Result<(), CredentialError> {
        self.check(store)?;
        if credential.ephemeral {
            if !credential.valid(owner) {
                return Err(CredentialError::Invalid);
            }
            let name = credential.name.clone();
            self.memory
                .entry(owner.to_owned())
                .or_default()
                .insert(name.clone(), credential);
            // Match Go's memory replacement even when removing its disk row fails.
            let _ = store.0.execute(
                "DELETE FROM credentials WHERE owner=? AND name=?",
                params![owner, name],
            );
            return Ok(());
        }
        let data = self.seal(owner, &credential)?;
        store.0.execute(
            "INSERT INTO credentials(owner,name,data) VALUES(?,?,?) ON CONFLICT(owner,name) DO UPDATE SET data=excluded.data",
            params![owner, credential.name, data],
        )?;
        if let Some(items) = self.memory.get_mut(owner) {
            items.remove(&credential.name);
        }
        Ok(())
    }

    pub fn get(
        &mut self,
        store: &Store,
        owner: &str,
        name: &str,
    ) -> Result<Credential, CredentialError> {
        self.check(store)?;
        if let Some(items) = self.memory.get_mut(owner)
            && let Some(credential) = items.get(name)
        {
            if !credential.expired(clock::millis()) {
                return Ok(credential.clone());
            }
            items.remove(name);
        }
        let data: Vec<u8> = store
            .0
            .query_row(
                "SELECT data FROM credentials WHERE owner=? AND name=?",
                params![owner, name],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(CredentialError::Missing)?;
        let credential = self.open_row(owner, name, &data)?;
        if credential.expired(clock::millis()) {
            let _ = self.delete(store, owner, name);
            return Err(CredentialError::Missing);
        }
        Ok(credential)
    }

    pub fn delete(
        &mut self,
        store: &Store,
        owner: &str,
        name: &str,
    ) -> Result<(), CredentialError> {
        self.check(store)?;
        if name.is_empty() {
            self.memory.remove(owner);
            store
                .0
                .execute("DELETE FROM credentials WHERE owner=?", [owner])?;
        } else {
            if let Some(items) = self.memory.get_mut(owner) {
                items.remove(name);
            }
            store.0.execute(
                "DELETE FROM credentials WHERE owner=? AND name=?",
                params![owner, name],
            )?;
        }
        Ok(())
    }

    pub fn list(&self, store: &Store, owner: &str) -> Vec<Credential> {
        self.list_values(store, owner, false)
    }

    pub fn all(&self, store: &Store, owner: &str) -> Vec<Credential> {
        self.list_values(store, owner, true)
    }

    pub fn values(&self, store: &Store, owner: &str, kind: &str) -> Vec<Credential> {
        self.all(store, owner)
            .into_iter()
            .filter(|credential| credential.kind == kind)
            .collect()
    }

    fn list_values(&self, store: &Store, owner: &str, values: bool) -> Vec<Credential> {
        if self.check(store).is_err() {
            return Vec::new();
        }
        let now = clock::millis();
        let mut items = Vec::new();
        if let Ok(mut query) = store
            .0
            .prepare("SELECT name,data FROM credentials WHERE owner=? ORDER BY name")
            && let Ok(rows) = query.query_map([owner], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
        {
            for (name, data) in rows.filter_map(Result::ok) {
                if let Ok(credential) = self.open_row(owner, &name, &data)
                    && !credential.expired(now)
                {
                    items.push(credential);
                }
            }
        }
        if let Some(memory) = self.memory.get(owner) {
            items.extend(
                memory
                    .values()
                    .filter(|credential| !credential.expired(now))
                    .cloned(),
            );
        }
        if !values {
            for item in &mut items {
                item.value.zeroize();
            }
        }
        items
    }
}

#[cfg(unix)]
fn close_key(file: fs::File) -> std::io::Result<()> {
    use std::os::fd::IntoRawFd;
    // Transfer ownership so Rust does not close the descriptor a second time.
    if unsafe { libc::close(file.into_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn close_key(file: fs::File) -> std::io::Result<()> {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    // The transferred handle is owned by this call, not by File's destructor.
    if unsafe { CloseHandle(file.into_raw_handle() as _) } != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(unix, windows)))]
fn close_key(file: fs::File) -> std::io::Result<()> {
    file.sync_all()
}

fn aad(owner: &str, name: &str) -> Vec<u8> {
    let mut aad = owner.as_bytes().to_vec();
    aad.push(0);
    aad.extend_from_slice(name.as_bytes());
    aad
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_bounds_match_go() {
        for (name, valid) in [
            ("", false),
            ("a_9-b", true),
            ("A", false),
            ("a\n", false),
            ("aé", false),
            ("1a", false),
        ] {
            assert_eq!(valid_credential_name(name), valid);
        }
        assert!(valid_credential_name(&"a".repeat(64)));
        assert!(!valid_credential_name(&"a".repeat(65)));
        let mut record = Credential {
            name: "a".to_owned(),
            value: "é".repeat(8_192),
            expires_at: 100,
            ..Default::default()
        };
        assert!(record.valid("owner"));
        assert!(!record.valid(""));
        assert!(!record.expired(99));
        assert!(record.expired(100));
        record.value.push('x');
        assert!(!record.valid("owner"));
        record.expires_at = -1;
        assert!(!record.expired(i64::MAX));
    }
}
