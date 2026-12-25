use crate::{
    Code, Error, Item, Keys, Summary,
    item::{identifier, kind_fields, now},
    origin, otp, strict_origin, summarize, validate,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use keepass::{
    Database, DatabaseKey,
    config::{CompressionConfig, DatabaseVersion, InnerCipherConfig, KdfConfig, OuterCipherConfig},
    db::{CustomDataItem, CustomDataValue, Entry, EntryId, GroupRef, History, Value},
};
use ring::{
    digest, hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::SystemTime,
};
use uuid::Uuid;

mod merge;
mod sync;

pub use sync::{SyncError, SyncStatus};

#[derive(Debug, Serialize)]
pub struct Status {
    pub created: bool,
    pub available: bool,
    pub protection: &'static str,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Config {
    #[serde(default)]
    browser: Browser,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    sync: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Browser {
    #[serde(default)]
    endpoint: String,
}

type Stamp = (u64, Option<SystemTime>);

struct Open {
    db: Database,
    password: String,
    stamp: Option<Stamp>,
}

/// vault.Store over the embedded copy, kept in step with a sync location when one is set.
pub struct Store {
    dir: PathBuf,
    keys: Box<dyn Keys>,
    open: Option<Open>,
    config: Option<Config>,
    sync: sync::SyncState,
}

fn stamp_of(file: &Path) -> Option<Stamp> {
    let info = fs::metadata(file).ok()?;
    info.is_file().then(|| (info.len(), info.modified().ok()))
}

fn write_atomic(file: &Path, data: &[u8]) -> Result<(), Error> {
    let name = file.file_name().and_then(|n| n.to_str()).ok_or(Error::Io)?;
    let temporary = file.with_file_name(format!(".{name}-{}", Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&temporary)
        .and_then(|mut out| out.write_all(data).and_then(|()| out.sync_all()))
        .and_then(|()| fs::rename(&temporary, file));
    let _ = fs::remove_file(&temporary);
    Ok(written?)
}

/// Serializes a vault under its password.
fn encode(db: &Database, password: &str) -> Result<Vec<u8>, Error> {
    let mut data = Vec::new();
    db.save(&mut data, DatabaseKey::new().with_password(password))
        .map_err(|_| Error::Io)?;
    Ok(data)
}

fn new_database() -> Database {
    let mut db = Database::new();
    // Go starts a vault as KDBX 4.0 and keeps whatever version a file declares.
    db.config.version = DatabaseVersion::KDB4(0);
    db.config.outer_cipher_config = OuterCipherConfig::ChaCha20;
    db.config.compression_config = CompressionConfig::GZip;
    db.config.inner_cipher_config = InnerCipherConfig::ChaCha20;
    if let KdfConfig::Argon2 { version, .. } = db.config.kdf_config {
        db.config.kdf_config = KdfConfig::Argon2 {
            iterations: 3,
            memory: 64 << 20,
            parallelism: 2,
            version,
        };
    }
    db.root_mut().name = "Vault".into();
    db.meta.database_name = Some("Vault".into());
    db.meta.generator = Some("Polymux".into());
    db.meta.history_max_items = Some(10);
    db
}

// Each item field lives under the key other KeePass apps use for it.
const FIELDS: &[(&str, &str, &[&str], bool)] = &[
    ("username", "UserName", &["Username", "Login"], false),
    ("password", "Password", &[], true),
    ("totp", "otp", &["otpauth", "TOTP Seed", "TOTP"], true),
    ("notes", "Notes", &[], false),
    (
        "token",
        "Token",
        &["API Token", "API Key", "Access Token"],
        true,
    ),
    (
        "holder",
        "cardholder",
        &["Cardholder Name", "Holder", "Name on Card"],
        false,
    ),
    (
        "number",
        "number",
        &["Card Number", "Credit Card Number"],
        true,
    ),
    (
        "expiry",
        "expiry",
        &["Expiration", "Expiry Date", "Expiration Date"],
        false,
    ),
    ("cvc", "cvc", &["CVV", "Security Code", "Card Code"], true),
    ("pin", "pin", &[], true),
    ("ssid", "SSID", &["Network Name"], false),
    (
        "security",
        "Security",
        &["Encryption", "Wi-Fi Security", "WiFi Security"],
        false,
    ),
    ("rpID", "KPEX_PASSKEY_RELYING_PARTY", &[], false),
    ("credentialID", "KPEX_PASSKEY_CREDENTIAL_ID", &[], false),
    ("userHandle", "KPEX_PASSKEY_USER_HANDLE", &[], false),
    ("privateKey", "KPEX_PASSKEY_PRIVATE_KEY_PEM", &[], true),
    ("signCount", "VAULT_PASSKEY_SIGN_COUNT", &[], false),
];

fn find_key<'a>(entry: &'a Entry, name: &str) -> Option<&'a str> {
    if let Some((key, _)) = entry.fields.get_key_value(name) {
        return Some(key);
    }
    entry
        .fields
        .keys()
        .filter(|key| key.to_lowercase() == name.to_lowercase())
        .min()
        .map(String::as_str)
}

fn value<'a>(entry: &'a Entry, names: &[&str]) -> &'a str {
    names
        .iter()
        .find_map(|name| find_key(entry, name))
        .and_then(|key| entry.get(key))
        .unwrap_or_default()
}

fn set_value(entry: &mut Entry, key: &str, content: &str, protected: bool) {
    let standard = ["Title", "URL", "UserName", "Password", "Notes"].contains(&key);
    if content.is_empty() && !standard {
        entry.fields.shift_remove(key);
    } else if !content.is_empty() || entry.fields.contains_key(key) {
        let value = if protected {
            Value::protected(content.to_owned())
        } else {
            Value::unprotected(content.to_owned())
        };
        entry.fields.insert(key.to_owned(), value);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn entry_id(entry: &Entry) -> String {
    let id = value(entry, &["polymux.id"]);
    if identifier(id) {
        id.to_owned()
    } else {
        hex(entry.id().uuid().as_bytes())
    }
}

fn revision_of(entry: &Entry) -> i64 {
    value(entry, &["polymux.revision"])
        .parse()
        .ok()
        .filter(|revision| *revision >= 1)
        .unwrap_or(1)
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Usage {
    id: String,
    used: bool,
    hash: String,
}

fn code_hash(code: &str) -> String {
    let sum = digest::digest(
        &digest::SHA256,
        format!("polymux-recovery-code:{code}").as_bytes(),
    );
    hex(&sum.as_ref()[..8])
}

fn entry_codes(entry: &Entry) -> Vec<Code> {
    let usage: Vec<Usage> =
        serde_json::from_str(value(entry, &["polymux.codes"])).unwrap_or_default();
    let mut codes: Vec<Code> = Vec::new();
    for line in value(entry, &["recovery.codes", "Recovery Codes"]).split('\n') {
        let line = line.trim();
        if line.is_empty() || codes.iter().any(|code| code.value == line) {
            continue;
        }
        let hash = code_hash(line);
        let found = usage.iter().find(|u| u.hash == hash);
        let mut code = Code {
            id: found.map(|u| u.id.clone()).unwrap_or_default(),
            value: line.to_owned(),
            used: found.is_some_and(|u| u.used),
        };
        if code.id.is_empty() {
            code.id = format!("code_{hash}");
        }
        codes.push(code);
    }
    codes
}

fn entry_kind(entry: &Entry, all: &HashMap<&str, String>, codes: &[Code]) -> String {
    let saved = value(entry, &["polymux.kind"]);
    if kind_fields(saved).is_some() {
        return saved.to_owned();
    }
    let has = |names: &[&str]| names.iter().any(|name| all.contains_key(name));
    let url = !value(entry, &["URL"]).is_empty();
    let kind = if has(&["credentialID"]) && has(&["privateKey"]) && has(&["rpID"]) {
        "passkey"
    } else if has(&["number", "cvc", "pin"]) || has(&["holder"]) && has(&["expiry"]) {
        "card"
    } else if has(&["ssid"]) {
        "wifi"
    } else if has(&["token"]) && !has(&["username", "password"]) {
        "api"
    } else if has(&["totp"]) && !has(&["username", "password"]) && !url && codes.is_empty() {
        "totp"
    } else if !codes.is_empty() && !has(&["username", "password", "totp"]) && !url {
        "recovery"
    } else if !has(&["username", "password", "totp", "token"]) && !url && codes.is_empty() {
        "note"
    } else {
        "login"
    };
    kind.to_owned()
}

/// The item view of an entry. Values it can't represent stay in the entry untouched.
fn entry_item(entry: &Entry) -> Item {
    let mut all: HashMap<&str, String> = HashMap::new();
    for (field, key, aliases, _) in FIELDS {
        let mut names = vec![*key];
        names.extend_from_slice(aliases);
        let found = value(entry, &names);
        if !found.is_empty() {
            all.insert(field, found.to_owned());
        }
    }
    if !all.contains_key("username") {
        let passkey = value(entry, &["KPEX_PASSKEY_USERNAME"]);
        if !passkey.is_empty() {
            all.insert("username", passkey.to_owned());
        }
    }
    if all
        .get("totp")
        .is_some_and(|seed| otp(seed, now()).is_err())
    {
        all.remove("totp");
    }
    let codes = entry_codes(entry);
    let kind = entry_kind(entry, &all, &codes);
    let fields: BTreeMap<String, String> = kind_fields(&kind)
        .unwrap_or_default()
        .iter()
        .filter_map(|field| all.get(field).map(|v| ((*field).to_owned(), v.clone())))
        .collect();
    let mut url = value(entry, &["URL"]).trim().to_owned();
    if !url.is_empty() && !url.contains("://") {
        url = format!("https://{url}");
    }
    if origin(&url).is_err() {
        url.clear();
    }
    if kind == "passkey" && url.is_empty() {
        url = format!("https://{}", fields.get("rpID").map_or("", String::as_str));
    }
    let title = value(entry, &["Title"]).trim();
    let mut origins: Vec<String> = Vec::new();
    for line in value(entry, &["polymux.origins"]).split('\n') {
        if let Ok(exact) = strict_origin(line.trim())
            && !origins.contains(&exact)
        {
            origins.push(exact);
        }
    }
    Item {
        id: entry_id(entry),
        title: if title.is_empty() { "Untitled" } else { title }.to_owned(),
        kind,
        url,
        fields: Some(fields),
        codes: Some(codes),
        revision: revision_of(entry),
        origins: Some(origins),
    }
}

/// Writes only what differs from `before`, the entry's previous view.
fn apply_item(entry: &mut Entry, before: &Item, item: &Item) {
    if item.title != before.title {
        set_value(entry, "Title", &item.title, false);
    }
    if item.url != before.url {
        set_value(entry, "URL", &item.url, false);
    }
    let allowed = kind_fields(&item.kind).unwrap_or_default();
    for (field, key, aliases, protected) in FIELDS {
        let (new, old) = (item.field(field), before.field(field));
        if new != old && (allowed.contains(field) || !old.is_empty()) {
            // An existing alias keeps its name.
            let name = std::iter::once(key)
                .chain(aliases.iter())
                .find_map(|name| find_key(entry, name))
                .unwrap_or(key)
                .to_owned();
            set_value(entry, &name, new, *protected);
        }
    }
    if item.kind == "passkey" && item.field("username") != before.field("username") {
        set_value(
            entry,
            "KPEX_PASSKEY_USERNAME",
            item.field("username"),
            false,
        );
    }
    let codes = item.codes.as_deref().unwrap_or_default();
    if codes != before.codes.as_deref().unwrap_or_default() {
        let values: Vec<&str> = codes.iter().map(|code| code.value.as_str()).collect();
        let usage: Vec<Usage> = codes
            .iter()
            .map(|code| Usage {
                id: code.id.clone(),
                used: code.used,
                hash: code_hash(&code.value),
            })
            .collect();
        set_value(entry, "recovery.codes", &values.join("\n"), true);
        let data = if usage.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&usage).unwrap_or_default()
        };
        set_value(entry, "polymux.codes", &data, false);
    }
    // None keeps the saved list; an empty list clears it.
    if let Some(origins) = &item.origins
        && origins.as_slice() != before.origins.as_deref().unwrap_or_default()
    {
        set_value(entry, "polymux.origins", &origins.join("\n"), false);
    }
    if item.kind != before.kind || !value(entry, &["polymux.kind"]).is_empty() {
        set_value(entry, "polymux.kind", &item.kind, false);
    }
    if item.id != hex(entry.id().uuid().as_bytes()) {
        set_value(entry, "polymux.id", &item.id, false);
    }
    set_value(entry, "polymux.revision", &item.revision.to_string(), false);
}

// Live entries, leaving out the recycle bin: a group's own entries, then its groups.
fn live(db: &Database) -> Vec<EntryId> {
    fn walk(group: GroupRef<'_>, recycle: Option<Uuid>, out: &mut Vec<EntryId>) {
        if recycle.is_some_and(|id| !id.is_nil() && group.id().uuid() == id) {
            return;
        }
        out.extend(group.entry_ids());
        for child in group.groups() {
            walk(child, recycle, out);
        }
    }
    let mut out = Vec::new();
    walk(db.root(), db.meta.recyclebin_uuid, &mut out);
    out
}

fn find(db: &Database, id: &str) -> Option<EntryId> {
    live(db)
        .into_iter()
        .find(|entry| db.entry(*entry).is_some_and(|e| entry_id(&e) == id))
}

fn save_item(db: &mut Database, mut item: Item) -> Result<Item, Error> {
    let existing = find(db, &item.id);
    let at = chrono::Utc::now().naive_utc();
    let empty = Item {
        fields: Some(BTreeMap::new()),
        ..Item::default()
    };
    if item.revision == 0 {
        if existing.is_some() {
            return Err(Error::Conflict);
        }
        // A 32 digit ID becomes the entry's own UUID.
        let uuid = (item.id.len() == 32 && item.id.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| u128::from_str_radix(&item.id, 16).ok())
            .flatten()
            .map(Uuid::from_u128)
            .unwrap_or_else(Uuid::new_v4);
        item.revision = 1;
        let mut root = db.root_mut();
        let mut entry = root
            .add_entry_with_id(EntryId::from_uuid(uuid))
            .map_err(|_| Error::Conflict)?;
        apply_item(&mut entry, &empty, &item);
        entry.times.last_modification = Some(at);
        return Ok(item);
    }
    let id = existing.ok_or(Error::Conflict)?;
    let limit = db.meta.history_max_items.unwrap_or(0);
    let mut entry = db.entry_mut(id).ok_or(Error::Conflict)?;
    let before = entry_item(&entry);
    if before.revision != item.revision {
        return Err(Error::Conflict);
    }
    let mut versions: Vec<Entry> = entry
        .history
        .as_ref()
        .map(|history| history.get_entries().clone())
        .unwrap_or_default();
    let mut snapshot: Entry = (*entry).clone();
    snapshot.history = None;
    versions.push(snapshot);
    if limit >= 0 && versions.len() > limit as usize {
        versions.drain(..versions.len() - limit as usize);
    }
    let mut history = History::default();
    // add_entry prepends, so the oldest goes in last.
    for version in versions.into_iter().rev() {
        history.add_entry(version);
    }
    entry.history = Some(history);
    item.revision += 1;
    apply_item(&mut entry, &before, &item);
    entry.times.last_modification = Some(at);
    Ok(item)
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Imported {
    pub added: i64,
    pub skipped: i64,
}

/// A `vault_request`: send values directly to the saved origin, returning only
/// its status. Redirects are refused and only the item's origin is accepted.
#[derive(Clone, Default, Deserialize)]
pub struct Request {
    pub id: String,
    pub url: String,
    pub method: String,
    pub auth: String,
    pub fields: BTreeMap<String, String>,
    pub values: BTreeMap<String, String>,
    pub form: bool,
}

/// The HTTP status a `vault_request` returned.
#[derive(Debug, Serialize)]
pub struct Receipt {
    pub status: u16,
}

// Keys import fingerprints; it lives in the vault so every device dedupes alike.
fn import_key(db: &mut Database) -> Result<Vec<u8>, Error> {
    const NAME: &str = "polymux.import";
    // The reader takes any base64-looking string as bytes; writing restores it.
    let saved = db
        .meta
        .custom_data
        .get(NAME)
        .and_then(|item| item.value.as_ref())
        .map(|value| match value {
            CustomDataValue::String(text) => text.clone(),
            CustomDataValue::Binary(bytes) => STANDARD.encode(bytes),
        });
    if let Some(text) = saved
        && text.len() == 64
        && text.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return (0..64)
            .step_by(2)
            .map(|n| u8::from_str_radix(&text[n..n + 2], 16).map_err(|_| Error::Invalid))
            .collect();
    }
    let mut key = vec![0u8; 32];
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| Error::Unavailable)?;
    db.meta.custom_data.insert(
        NAME.to_owned(),
        CustomDataItem {
            value: Some(CustomDataValue::String(hex(&key))),
            last_modification_time: None,
        },
    );
    Ok(key)
}

// Over the same bytes Go marshals, so either server recognises an entry.
fn fingerprint(key: &[u8], item: &Item) -> Result<String, Error> {
    let mut item = item.clone();
    item.id = "import".into();
    item.revision = 0;
    let plain = polymux_settings::to_json(&item).ok_or(Error::Invalid)?;
    let mut digest = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, key));
    digest.update(b"polymux-vault-import-v1");
    digest.update(plain.as_bytes());
    Ok(format!("import_{}", hex(digest.sign().as_ref())))
}

impl Store {
    pub fn new(dir: PathBuf, keys: Box<dyn Keys>) -> Self {
        Self {
            dir,
            keys,
            open: None,
            config: None,
            sync: sync::SyncState::default(),
        }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("vault.kdbx")
    }

    fn config(&mut self) -> Result<Config, Error> {
        if let Some(config) = &self.config {
            return Ok(config.clone());
        }
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&self.dir)?;
        let config = match fs::read(self.dir.join("config.json")) {
            Ok(data) => serde_json::from_slice(&data).map_err(|_| Error::Unavailable)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(err) => return Err(err.into()),
        };
        self.config = Some(config);
        self.config()
    }

    // Opens the embedded vault, creating it on first use, and brings in outside changes.
    fn load(&mut self) -> Result<&mut Open, Error> {
        self.open_embedded()?;
        self.pull();
        // Merging in the sync location's changes can fail to save locally.
        self.open.as_mut().ok_or(Error::Unavailable)
    }

    fn open_embedded(&mut self) -> Result<(), Error> {
        let current = stamp_of(&self.file());
        let fresh = self
            .open
            .as_ref()
            .is_some_and(|open| current.is_some() && open.stamp == current);
        if fresh {
            return Ok(());
        }
        if current.is_none() {
            return self.create();
        }
        let password = self.keys.load().map_err(|_| Error::Unavailable)?;
        let password = String::from_utf8(password).map_err(|_| Error::Unavailable)?;
        if password.is_empty() {
            return Err(Error::Unavailable);
        }
        let db = sync::read_database(&self.file(), &password).map_err(|_| Error::Unavailable)?;
        self.open = Some(Open {
            db,
            password,
            stamp: current,
        });
        Ok(())
    }

    // Starts an embedded vault with a random password. With a sync location set and
    // its password still held, it starts from the synced file instead.
    fn create(&mut self) -> Result<(), Error> {
        let location = self.config()?.sync;
        if !location.is_empty()
            && let Ok(password) = self.keys.load()
            && let Ok(password) = String::from_utf8(password)
            && !password.is_empty()
            && let Ok(db) = sync::read_database(Path::new(&location), &password)
        {
            self.open = Some(Open {
                db,
                password,
                stamp: None,
            });
            return self.write();
        }
        let mut key = [0u8; 32];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| Error::Unavailable)?;
        let password = hex(&key);
        self.keys
            .save(password.as_bytes())
            .map_err(|_| Error::Unavailable)?;
        self.open = Some(Open {
            db: new_database(),
            password,
            stamp: None,
        });
        self.write()
    }

    fn write(&mut self) -> Result<(), Error> {
        let file = self.file();
        let open = self.open.as_mut().ok_or(Error::Unavailable)?;
        let written = encode(&open.db, &open.password).and_then(|data| write_atomic(&file, &data));
        match written {
            Ok(()) => open.stamp = stamp_of(&file),
            Err(_) => self.open = None,
        }
        written
    }

    /// Applies a change and saves it, then runs the caller's acknowledgement,
    /// restoring the previous file if that fails.
    fn mutate<T>(
        &mut self,
        change: impl FnOnce(&mut Database) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.mutate_with(change, || Ok(()))
    }

    fn mutate_with<T>(
        &mut self,
        change: impl FnOnce(&mut Database) -> Result<T, Error>,
        complete: impl FnOnce() -> Result<(), Error>,
    ) -> Result<T, Error> {
        let result = match change(&mut self.load()?.db) {
            Ok(result) => result,
            Err(err) => {
                self.open = None;
                return Err(err);
            }
        };
        let previous = fs::read(self.file()).inspect_err(|_| self.open = None)?;
        self.write()?;
        if let Err(err) = complete() {
            self.open = None;
            write_atomic(&self.file(), &previous)?;
            return Err(err);
        }
        self.push();
        Ok(result)
    }

    pub fn status(&mut self) -> Status {
        let created = stamp_of(&self.file()).is_some();
        Status {
            created,
            available: created && self.load().is_ok(),
            protection: self.keys.protection(),
        }
    }

    pub fn list(&mut self) -> Result<Vec<Summary>, Error> {
        let db = &self.load()?.db;
        let mut items: Vec<Summary> = live(db)
            .into_iter()
            .filter_map(|id| db.entry(id).map(|e| summarize(&entry_item(&e))))
            .collect();
        items.sort_by(|a, b| a.title.cmp(&b.title));
        Ok(items)
    }

    pub fn get(&mut self, id: &str) -> Result<Item, Error> {
        let db = &self.load()?.db;
        let entry = find(db, id).and_then(|id| db.entry(id));
        entry.map(|e| entry_item(&e)).ok_or(Error::Missing)
    }

    pub fn save(&mut self, item: Item) -> Result<Item, Error> {
        validate(&item)?;
        self.mutate(|db| save_item(db, item))
    }

    /// Atomic, skipping identical source entries without overwriting later
    /// edits. `complete` runs after the entries are saved.
    pub fn import(
        &mut self,
        items: Vec<Item>,
        complete: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Imported, Error> {
        if items.is_empty() || items.len() > 1000 || items.iter().any(|i| validate(i).is_err()) {
            return Err(Error::Invalid);
        }
        self.mutate_with(
            |db| {
                let key = import_key(db)?;
                let mut result = Imported::default();
                for mut item in items {
                    item.id = fingerprint(&key, &item)?;
                    item.revision = 0;
                    if find(db, &item.id).is_some() {
                        result.skipped += 1;
                        continue;
                    }
                    save_item(db, item)?;
                    result.added += 1;
                }
                Ok(result)
            },
            complete,
        )
    }

    /// Preserves hidden values unless replaced or explicitly removed.
    pub fn edit(&mut self, item: Item, removed: &[String]) -> Result<Item, Error> {
        self.edit_with(item, removed, || Ok(()))
    }

    pub fn edit_with(
        &mut self,
        mut item: Item,
        removed: &[String],
        complete: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Item, Error> {
        if item.revision > 0 {
            let previous = self.get(&item.id)?;
            if previous.revision != item.revision {
                return Err(Error::Conflict);
            }
            let mut fields = previous.fields.unwrap_or_default();
            for (key, value) in item.fields.take().unwrap_or_default() {
                if !value.is_empty() {
                    fields.insert(key, value);
                }
            }
            for key in removed {
                fields.remove(key);
            }
            item.fields = Some(fields);
            if item.codes.is_none() {
                item.codes = previous.codes.clone();
            }
            if item.origins.is_none() {
                item.origins = previous.origins;
            }
            for code in item.codes.iter_mut().flatten() {
                if code.value.is_empty()
                    && let Some(old) = previous.codes.iter().flatten().find(|c| c.id == code.id)
                {
                    code.value = old.value.clone();
                }
            }
        }
        if let Some(codes) = &mut item.codes {
            codes.retain(|code| !code.value.is_empty());
        }
        validate(&item)?;
        self.mutate_with(|db| save_item(db, item), complete)
    }

    pub fn delete(&mut self, id: &str, revision: i64) -> Result<(), Error> {
        self.mutate(|db| {
            let entry = find(db, id)
                .filter(|e| {
                    db.entry(*e)
                        .is_some_and(|e| entry_item(&e).revision == revision)
                })
                .ok_or(Error::Conflict)?;
            db.entry_mut(entry).ok_or(Error::Conflict)?.remove();
            db.deleted_objects
                .insert(entry.uuid(), Some(chrono::Utc::now().naive_utc()));
            Ok(())
        })
    }

    /// Values for a trusted adapter; a recovery code is reserved before dispatch.
    pub fn values(
        &mut self,
        id: &str,
        want: &str,
        fields: &[&str],
    ) -> Result<HashMap<String, String>, ValuesError> {
        let mut item = self.get(id)?;
        if origin(&item.url).ok().as_deref() != Some(want) {
            return Err(ValuesError::Store(Error::Origin));
        }
        let mut values = HashMap::new();
        let mut recovery = None;
        for field in fields {
            let found = match *field {
                "privateKey" | "totpSeed" | "credentialID" | "userHandle" | "rpID"
                | "signCount" => return Err(ValuesError::Dedicated),
                "totp" => otp(item.field("totp"), now())?.0,
                "recovery" => {
                    let unused = item
                        .codes
                        .iter()
                        .flatten()
                        .enumerate()
                        .find(|(_, code)| !code.used);
                    match unused {
                        Some((n, code)) => {
                            recovery = Some(n);
                            code.value.clone()
                        }
                        None => String::new(),
                    }
                }
                name => item.field(name).to_owned(),
            };
            if found.is_empty() {
                return Err(ValuesError::Store(Error::Field));
            }
            values.insert((*field).to_owned(), found);
        }
        if let Some(code) = recovery.and_then(|n| item.codes.as_mut().map(|codes| &mut codes[n])) {
            code.used = true;
            self.mutate(|db| save_item(db, item))?;
        }
        Ok(values)
    }

    /// One field for a local hand-off to a tool that needs the value itself, so
    /// private key material is allowed. A recovery code is reserved like any other use.
    pub fn field(&mut self, id: &str, field: &str) -> Result<String, Error> {
        let mut item = self.get(id)?;
        match field {
            "" => return Err(Error::Choose),
            "totp" => return Ok(otp(item.field("totp"), now())?.0),
            "recovery" => {
                if let Some(code) = item
                    .codes
                    .as_mut()
                    .and_then(|codes| codes.iter_mut().find(|code| !code.used))
                {
                    code.used = true;
                    let value = code.value.clone();
                    self.mutate(|db| save_item(db, item))?;
                    return Ok(value);
                }
                return Err(Error::NoRecovery);
            }
            _ => {}
        }
        let value = item.field(field).to_owned();
        if value.is_empty() {
            return Err(Error::Field);
        }
        Ok(value)
    }

    /// Login values for a paired client at one exact origin.
    pub fn release(
        &mut self,
        id: &str,
        want: &str,
        fields: &[String],
    ) -> Result<HashMap<String, String>, Error> {
        let want = strict_origin(want)?;
        let item = self.get(id)?;
        let bound = origin(&item.url)
            .ok()
            .filter(|_| !item.url.is_empty())
            .ok_or(Error::Unbound)?;
        if want != bound && !item.origins.iter().flatten().any(|o| *o == want) {
            return Err(Error::Origin);
        }
        let mut values = HashMap::new();
        for field in fields {
            let found = match field.as_str() {
                "code" => otp(item.field("totp"), now()).map_err(|_| Error::Field)?.0,
                "username" | "password" => item.field(field).to_owned(),
                _ => return Err(Error::Invalid),
            };
            if found.is_empty() {
                return Err(Error::Field);
            }
            values.insert(field.clone(), found);
        }
        Ok(values)
    }

    /// Port of `packages/vault.Request`: sends values to the saved origin, without
    /// returning a body, cookies or headers. A recovery code is reserved before
    /// dispatch, so a retry never reuses one.
    pub async fn request(&mut self, input: Request) -> Result<Receipt, Error> {
        let want = origin(&input.url)?;
        let method = if input.method.is_empty() {
            "POST".to_owned()
        } else {
            input.method.clone()
        };
        if !matches!(
            method.as_str(),
            "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD"
        ) || input.fields.len() > 32
            || input.values.len() > 32
        {
            return Err(Error::Invalid);
        }
        let mut fields: Vec<String> = Vec::new();
        for (name, field) in &input.fields {
            if name.is_empty()
                || name.len() > 128
                || name.contains(['\r', '\n', '\0'])
                || input.values.contains_key(name)
            {
                return Err(Error::Invalid);
            }
            fields.push(field.clone());
        }
        for (name, value) in &input.values {
            if name.is_empty() || name.len() > 128 || value.len() > 4096 {
                return Err(Error::Invalid);
            }
        }
        match input.auth.as_str() {
            "" => {}
            "bearer" => fields.push("token".into()),
            "basic" => fields.extend(["username".into(), "password".into()]),
            _ => return Err(Error::Invalid),
        }
        if fields.is_empty() {
            return Err(Error::Invalid);
        }
        if matches!(method.as_str(), "GET" | "HEAD")
            && !(input.fields.is_empty() && input.values.is_empty())
        {
            return Err(Error::Invalid);
        }
        // Validate the complete request before consuming a recovery code.
        let target = reqwest::Url::parse(&input.url).map_err(|_| Error::Invalid)?;
        let borrowed: Vec<&str> = fields.iter().map(String::as_str).collect();
        let values = self
            .values(&input.id, &want, &borrowed)
            .map_err(|error| match error {
                ValuesError::Dedicated => Error::Invalid,
                ValuesError::Store(error) => error,
            })?;
        let mut body: BTreeMap<String, String> = BTreeMap::new();
        for (name, value) in &input.values {
            body.insert(name.clone(), value.clone());
        }
        for (name, field) in &input.fields {
            if let Some(value) = values.get(field.as_str()) {
                body.insert(name.clone(), value.clone());
            }
        }
        let (mut data, content_type) = if input.form {
            let encoded = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(body.iter())
                .finish();
            (encoded.into_bytes(), "application/x-www-form-urlencoded")
        } else {
            (
                serde_json::to_vec(&body).map_err(|_| Error::Invalid)?,
                "application/json",
            )
        };
        if body.is_empty() {
            data.clear();
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .connect_timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| Error::Io)?;
        let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| Error::Invalid)?;
        let mut request = client
            .request(method, target)
            .header(reqwest::header::CONTENT_TYPE, content_type);
        if !data.is_empty() {
            request = request.body(data);
        }
        match input.auth.as_str() {
            "bearer" => {
                let token = values.get("token").cloned().unwrap_or_default();
                if token.contains(['\r', '\n', '\0']) {
                    return Err(Error::Invalid);
                }
                request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
            }
            "basic" => {
                let user = values.get("username").cloned().unwrap_or_default();
                let password = values.get("password").cloned().unwrap_or_default();
                request = request.basic_auth(user, Some(password));
            }
            _ => {}
        }
        let response = request.send().await.map_err(|_| Error::Io)?;
        Ok(Receipt {
            status: response.status().as_u16(),
        })
    }

    pub fn browser(&mut self) -> Result<String, Error> {
        self.load()?;
        Ok(self.config()?.browser.endpoint)
    }

    /// Accepts only an explicit loopback debugging endpoint, or an empty one.
    pub fn set_browser(&mut self, endpoint: &str) -> Result<(), Error> {
        if !endpoint.is_empty() && !loopback_endpoint(endpoint) {
            return Err(Error::Invalid);
        }
        self.load()?;
        let mut next = self.config()?;
        next.browser.endpoint = endpoint.to_owned();
        let data = serde_json::to_vec(&next).map_err(|_| Error::Io)?;
        write_atomic(&self.dir.join("config.json"), &data)?;
        self.config = Some(next);
        Ok(())
    }
}

fn loopback_endpoint(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("http://") else {
        return false;
    };
    if raw.contains(['?', '#', '@']) || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let (authority, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
    let Some((host, port)) = authority.rsplit_once(':') else {
        return false;
    };
    let bare = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'));
    let local = host == "localhost"
        || bare.map_or_else(
            || {
                host.parse::<std::net::Ipv4Addr>()
                    .is_ok_and(|ip| ip.is_loopback())
            },
            |ip| {
                ip.parse::<std::net::Ipv6Addr>()
                    .is_ok_and(|ip| std::net::IpAddr::V6(ip).to_canonical().is_loopback())
            },
        );
    local
        && matches!(path, "" | "/")
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port > 0)
}

#[derive(Debug, PartialEq, Eq)]
pub enum ValuesError {
    Store(Error),
    Dedicated,
}

impl From<Error> for ValuesError {
    fn from(err: Error) -> Self {
        Self::Store(err)
    }
}
