//! Go's import.go, import_map.go, vendor.go and ParseKDBX. Errors never carry
//! source values.

use crate::{
    Code, Item,
    item::{kind_fields, now},
    origin, otp, validate,
};
use keepass::{Database, DatabaseKey, db::GroupRef};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

pub const IMPORT_LIMIT: usize = 8 << 20;
pub const KDBX_LIMIT: usize = 32 << 20;
pub const KEY_FILE_LIMIT: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    Content,
    Limit,
    VendorEncrypted,
    Kdbx,
    KdbxFormat,
    /// The upload itself is unusable.
    Form,
    Other(String),
}

impl ImportError {
    /// Go's importMessage.
    pub fn message(&self) -> String {
        match self {
            Self::VendorEncrypted => "This Bitwarden export is encrypted. Export an unencrypted JSON file or CSV.".into(),
            Self::Limit => "This import has too many entries or recovery codes. Split it and try again.".into(),
            Self::Content => "An entry could not be stored in the vault. Check its fields, notes, size, and recovery codes.".into(),
            Self::KdbxFormat => "This KDBX uses an unsupported format or cipher. Export it as CSV or JSON.".into(),
            Self::Kdbx => "Couldn’t open the KDBX file. Check its master password, key file, and contents.".into(),
            Self::Form => "Choose a valid import file and enter the KDBX password or key file.".into(),
            Self::Other(text) => {
                let mut chars = text.chars();
                match chars.next() {
                    Some(first) => format!("{}{}.", first.to_uppercase(), chars.as_str()),
                    None => "Choose a valid import file.".into(),
                }
            }
        }
    }
}

fn other(text: impl Into<String>) -> ImportError {
    ImportError::Other(text.into())
}

pub fn is_kdbx(data: &[u8]) -> bool {
    data.starts_with(&[0x03, 0xd9, 0xa2, 0x9a, 0x67, 0xfb, 0x4b, 0xb5])
}

#[derive(Default)]
struct Notes {
    value: String,
    over: bool,
}

impl Notes {
    fn add(&mut self, line: &str) {
        if self.over || line.is_empty() {
            return;
        }
        let extra = usize::from(!self.value.is_empty()) + line.len();
        if self.value.len() + extra > 16 << 10 {
            self.over = true;
            return;
        }
        if !self.value.is_empty() {
            self.value.push('\n');
        }
        self.value.push_str(line);
    }

    fn field(&mut self, label: &str, value: &str) {
        match label.trim() {
            "" => self.add(value),
            label => self.add(&format!("{label}: {value}")),
        }
    }
}

fn import_totp(raw: &str, notes: &mut Notes) -> String {
    let raw = raw.trim();
    if raw.is_empty() || otp(raw, now()).is_ok() {
        return raw.to_owned();
    }
    notes.add(&format!("TOTP: {raw}"));
    String::new()
}

fn push_code(codes: &mut Vec<Code>, value: &str) -> Result<(), ImportError> {
    if value.is_empty() || codes.iter().any(|code| code.value == value) {
        return Ok(());
    }
    if value.len() > 1024 {
        return Err(ImportError::Content);
    }
    if codes.len() >= 100 {
        return Err(ImportError::Limit);
    }
    codes.push(Code {
        id: format!("code_{}", codes.len()),
        value: value.to_owned(),
        used: false,
    });
    Ok(())
}

fn import_codes(raw: &str) -> Result<Vec<Code>, ImportError> {
    let raw = raw.replace("\r\n", "\n").replace('\r', "\n");
    let raw = raw.trim();
    let separator = if raw.contains('\n') {
        '\n'
    } else if raw.contains(',') {
        ','
    } else if raw.contains(';') {
        ';'
    } else {
        '\n'
    };
    let mut codes = Vec::new();
    for part in raw.split(separator) {
        push_code(&mut codes, part.trim())?;
    }
    Ok(codes)
}

fn label(field: &str) -> &str {
    match field {
        "username" => "Username",
        "password" => "Password",
        "totp" => "TOTP",
        "notes" => "Notes",
        "token" => "API key",
        "holder" => "Cardholder",
        "number" => "Card number",
        "expiry" => "Expiry",
        "cvc" => "Security code",
        "pin" => "PIN",
        "ssid" => "Network",
        "security" => "Security",
        "rpID" => "Relying party",
        "credentialID" => "Credential ID",
        "userHandle" => "User handle",
        "privateKey" => "Private key",
        "signCount" => "Sign count",
        _ => "",
    }
}

// Values arrive in a fixed order where Go ranges over a map, so notes are stable.
fn import_item(
    kind: &str,
    title: &str,
    url: &str,
    values: &[(&str, String)],
    codes: Vec<Code>,
    mut notes: Notes,
) -> Result<Item, ImportError> {
    let mut title = title.trim().to_owned();
    if title.is_empty() {
        title = "Untitled".into();
    } else if title.len() > 256 {
        notes.add(&format!("Title: {title}"));
        let mut end = 256;
        while !title.is_char_boundary(end) {
            end -= 1;
        }
        title = title[..end].trim().to_owned();
    }
    let mut url = url.trim().to_owned();
    if !url.is_empty() && origin(&url).is_err() {
        notes.add(&format!("URL: {url}"));
        url.clear();
    }
    let allowed = kind_fields(kind).unwrap_or_default();
    let mut fields = BTreeMap::new();
    for (key, value) in values {
        if value.is_empty() {
            continue;
        }
        if allowed.contains(key) {
            fields.insert((*key).to_owned(), value.clone());
        } else {
            notes.field(label(key), value);
        }
    }
    if !notes.value.is_empty() {
        fields.insert("notes".into(), notes.value);
    }
    if notes.over {
        return Err(ImportError::Content);
    }
    let mut unique = Vec::new();
    for code in codes {
        push_code(&mut unique, &code.value)?;
    }
    let item = Item {
        id: "import".into(),
        kind: kind.into(),
        title,
        url,
        fields: Some(fields),
        codes: Some(unique),
        revision: 0,
        origins: None,
    };
    validate(&item).map_err(|_| ImportError::Content)?;
    Ok(item)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Plain {
    id: Option<String>,
    kind: Option<String>,
    title: Option<String>,
    url: Option<String>,
    fields: Option<BTreeMap<String, Option<String>>>,
    codes: Option<Vec<PlainCode>>,
    revision: Option<i64>,
    origins: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PlainCode {
    id: Option<String>,
    value: Option<String>,
    used: Option<bool>,
}

fn json_items(data: &[u8]) -> Result<Vec<Item>, ImportError> {
    let values: Vec<Value> =
        serde_json::from_slice(data).map_err(|_| other("invalid JSON import"))?;
    if values.len() > 1000 {
        return Err(other("import at most 1000 entries at a time"));
    }
    values
        .into_iter()
        .map(|value| {
            let plain: Option<Plain> = serde_json::from_value(value).map_err(|_| {
                other("use a JSON array of vault items with title, kind, url, fields, and codes")
            })?;
            let plain = plain.unwrap_or_default();
            let _ = (plain.id, plain.revision);
            Ok(Item {
                id: String::new(),
                kind: plain.kind.unwrap_or_default(),
                title: plain.title.unwrap_or_default(),
                url: plain.url.unwrap_or_default(),
                fields: plain.fields.map(|fields| {
                    fields
                        .into_iter()
                        .map(|(key, value)| (key, value.unwrap_or_default()))
                        .collect()
                }),
                codes: plain.codes.map(|codes| {
                    codes
                        .into_iter()
                        .map(|code| Code {
                            id: code.id.unwrap_or_default(),
                            value: code.value.unwrap_or_default(),
                            used: code.used.unwrap_or_default(),
                        })
                        .collect()
                }),
                revision: 0,
                origins: plain.origins,
            })
        })
        .collect()
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Export {
    folders: Option<Vec<Folder>>,
    items: Option<Vec<Entry>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Folder {
    id: Option<String>,
    name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Entry {
    #[serde(rename = "type")]
    kind: Option<i64>,
    name: Option<String>,
    notes: Option<String>,
    folder_id: Option<String>,
    login: Option<Login>,
    card: Option<Card>,
    identity: Option<BTreeMap<String, Value>>,
    fields: Option<Vec<Custom>>,
    attachments: Option<Vec<Attachment>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Login {
    username: Option<String>,
    password: Option<String>,
    totp: Option<String>,
    uris: Option<Vec<Uri>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Uri {
    uri: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Card {
    cardholder_name: Option<String>,
    brand: Option<String>,
    number: Option<String>,
    exp_month: Option<String>,
    exp_year: Option<String>,
    code: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Custom {
    name: Option<String>,
    value: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Attachment {
    file_name: Option<String>,
}

fn bitwarden_item(entry: Entry, folders: &HashMap<String, String>) -> Result<Item, ImportError> {
    let mut notes = Notes::default();
    if let Some(folder) = entry.folder_id.and_then(|id| folders.get(&id))
        && !folder.is_empty()
    {
        notes.add(&format!("Folder: {folder}"));
    }
    notes.add(&entry.notes.unwrap_or_default());
    let mut values: Vec<(&str, String)> = Vec::new();
    let mut codes = Vec::new();
    let mut kind = "note";
    let mut url = String::new();
    match entry.kind {
        Some(1) => {
            kind = "login";
            if let Some(login) = entry.login {
                values.push(("username", login.username.unwrap_or_default()));
                values.push(("password", login.password.unwrap_or_default()));
                let totp = import_totp(&login.totp.unwrap_or_default(), &mut notes);
                values.push(("totp", totp));
                let mut uris = login.uris.unwrap_or_default().into_iter();
                if let Some(first) = uris.next() {
                    url = first.uri.unwrap_or_default().trim().to_owned();
                    for uri in uris {
                        notes.add(&format!("URL: {}", uri.uri.unwrap_or_default().trim()));
                    }
                }
            }
        }
        Some(3) => {
            kind = "card";
            if let Some(card) = entry.card {
                values.push(("holder", card.cardholder_name.unwrap_or_default()));
                values.push(("number", card.number.unwrap_or_default()));
                values.push(("cvc", card.code.unwrap_or_default()));
                let mut expiry = card.exp_month.unwrap_or_default();
                let year = card.exp_year.unwrap_or_default();
                if !year.is_empty() {
                    expiry = format!("{expiry}/{year}").trim_matches('/').to_owned();
                }
                values.push(("expiry", expiry));
                let brand = card.brand.unwrap_or_default();
                notes.field("Brand", &brand);
            }
        }
        _ => {}
    }
    for (key, value) in entry.identity.unwrap_or_default() {
        let text = match value {
            Value::Null => continue,
            Value::String(text) => text,
            other => other.to_string(),
        };
        if !text.trim().is_empty() {
            notes.field(&key, &text);
        }
    }
    for field in entry.fields.unwrap_or_default() {
        let name = field.name.unwrap_or_default();
        let value = field.value.unwrap_or_default();
        let name = name.trim();
        if name.is_empty() || value.trim().is_empty() {
            continue;
        }
        let lower = name.to_lowercase();
        if lower.contains("recovery") && lower.contains("code") {
            codes.extend(import_codes(&value)?);
            continue;
        }
        notes.field(name, &value);
    }
    for attachment in entry.attachments.unwrap_or_default() {
        let name = attachment.file_name.unwrap_or_default();
        if !name.trim().is_empty() {
            notes.add(&format!("Attachment: {}", name.trim()));
        }
    }
    let title = entry.name.unwrap_or_default();
    import_item(kind, &title, &url, &values, codes, notes)
}

fn vendor_items(data: &[u8]) -> Result<Vec<Item>, ImportError> {
    let unknown =
        || other("use CSV, a JSON array of vault items, or an unencrypted Bitwarden JSON export");
    let probe: Value = serde_json::from_slice(data).map_err(|_| unknown())?;
    match probe.get("encrypted") {
        Some(Value::Bool(true)) => return Err(ImportError::VendorEncrypted),
        Some(Value::Bool(false) | Value::Null) | None => {}
        Some(_) => return Err(unknown()),
    }
    if probe.get("items").is_none_or(Value::is_null) {
        return Err(unknown());
    }
    let export: Export =
        serde_json::from_value(probe).map_err(|_| other("invalid Bitwarden JSON"))?;
    let folders = export
        .folders
        .unwrap_or_default()
        .into_iter()
        .map(|folder| {
            (
                folder.id.unwrap_or_default(),
                folder.name.unwrap_or_default().trim().to_owned(),
            )
        })
        .collect();
    let mut items = Vec::new();
    for entry in export.items.unwrap_or_default() {
        items.push(bitwarden_item(entry, &folders)?);
        if items.len() > 1000 {
            return Err(ImportError::Limit);
        }
    }
    Ok(items)
}

// encoding/csv with its default strictness: blank lines are skipped, a quote
// may only open or double inside a quoted field.
struct Csv<'a> {
    rest: &'a str,
}

impl Iterator for Csv<'_> {
    type Item = Result<Vec<String>, ()>;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(rest) = self
            .rest
            .strip_prefix('\n')
            .or_else(|| self.rest.strip_prefix("\r\n"))
        {
            self.rest = rest;
        }
        if self.rest.is_empty() {
            return None;
        }
        let mut record = Vec::new();
        loop {
            if let Some(mut rest) = self.rest.strip_prefix('"') {
                let mut field = String::new();
                loop {
                    let Some(at) = rest.find('"') else {
                        self.rest = "";
                        return Some(Err(()));
                    };
                    field.push_str(&rest[..at]);
                    rest = &rest[at + 1..];
                    match rest.strip_prefix('"') {
                        Some(after) => {
                            field.push('"');
                            rest = after;
                        }
                        None => break,
                    }
                }
                record.push(field.replace("\r\n", "\n"));
                if let Some(after) = rest.strip_prefix(',') {
                    self.rest = after;
                    continue;
                }
                let after = rest
                    .strip_prefix('\n')
                    .or_else(|| rest.strip_prefix("\r\n"));
                if after.is_none() && !rest.is_empty() && rest != "\r" {
                    self.rest = "";
                    return Some(Err(()));
                }
                self.rest = after.unwrap_or_default();
                return Some(Ok(record));
            }
            let end = self.rest.find([',', '\n']).unwrap_or(self.rest.len());
            let mut field = &self.rest[..end];
            let comma = self.rest[end..].starts_with(',');
            if !comma {
                field = field.strip_suffix('\r').unwrap_or(field);
            }
            if field.contains('"') {
                self.rest = "";
                return Some(Err(()));
            }
            record.push(field.to_owned());
            self.rest = self.rest.get(end + 1..).unwrap_or_default();
            if !comma {
                return Some(Ok(record));
            }
        }
    }
}

const COLUMNS: &[(&str, &[&str])] = &[
    ("title", &["title", "name", "account"]),
    ("kind", &["kind", "type"]),
    (
        "url",
        &["url", "website", "web_site", "login_uri", "login_url"],
    ),
    (
        "username",
        &[
            "username",
            "user_name",
            "login_username",
            "login_name",
            "email",
        ],
    ),
    ("password", &["password", "login_password"]),
    ("totp", &["totp", "login_totp", "otp", "otpauth"]),
    ("notes", &["notes", "note", "comments", "extra"]),
    ("token", &["token", "api_key"]),
    ("holder", &["holder", "cardholder"]),
    ("number", &["number", "card_number"]),
    ("expiry", &["expiry", "expiration"]),
    ("cvc", &["cvc", "cvv"]),
    ("pin", &["pin"]),
    ("ssid", &["ssid"]),
    ("security", &["security"]),
];

fn csv_items(text: &str, columns: &BTreeMap<String, String>) -> Result<Vec<Item>, ImportError> {
    let mut reader = Csv { rest: text };
    let header = reader
        .next()
        .and_then(Result::ok)
        .filter(|header| header.len() <= 128)
        .ok_or_else(|| other("invalid CSV header"))?;
    let mut indexes = HashMap::new();
    for (n, name) in header.iter().enumerate() {
        let name = name.trim().to_lowercase().replace([' ', '-'], "_");
        if indexes.insert(name, n).is_some() {
            return Err(other("duplicate CSV columns"));
        }
    }
    let mut mapping: Vec<(&str, usize)> = Vec::new();
    for (field, aliases) in COLUMNS {
        if let Some(specified) = columns.get(*field) {
            let name = specified.trim().to_lowercase().replace([' ', '-'], "_");
            let n = indexes
                .get(&name)
                .ok_or_else(|| other("a mapped CSV column is missing"))?;
            mapping.push((*field, *n));
        } else if let Some(n) = aliases.iter().find_map(|alias| indexes.get(*alias)) {
            mapping.push((*field, *n));
        }
    }
    if columns
        .keys()
        .any(|field| !COLUMNS.iter().any(|(known, _)| known == field))
    {
        return Err(other("unsupported import field mapping"));
    }
    if !mapping.iter().any(|(field, _)| *field == "title") {
        return Err(other(
            "CSV needs a title/name column or an explicit title mapping",
        ));
    }
    let mut items = Vec::new();
    for (row, record) in (2..).zip(reader) {
        let record = record
            .ok()
            .filter(|record| record.len() == header.len())
            .ok_or_else(|| other(format!("invalid CSV row {row}")))?;
        if items.len() >= 1000 {
            return Err(other("import at most 1000 entries at a time"));
        }
        let get = |name: &str| {
            mapping
                .iter()
                .find(|(field, _)| *field == name)
                .map_or("", |(_, n)| record[*n].as_str())
        };
        let mut kind = get("kind").trim().to_lowercase();
        if kind_fields(&kind).is_none() {
            kind = "login".into();
        }
        let mut url = get("url");
        // LastPass exports secure notes with this placeholder website.
        if url.trim().eq_ignore_ascii_case("http://sn") {
            kind = "note".into();
            url = "";
        }
        let mut notes = Notes::default();
        notes.add(get("notes"));
        let totp = import_totp(get("totp"), &mut notes);
        let values: Vec<(&str, String)> = mapping
            .iter()
            .filter(|(field, _)| !["title", "url", "kind", "notes"].contains(field))
            .map(|(field, n)| {
                let value = if *field == "totp" {
                    totp.clone()
                } else {
                    record[*n].clone()
                };
                (*field, value)
            })
            .collect();
        let item =
            import_item(&kind, get("title"), url, &values, Vec::new(), notes).map_err(|_| {
                other(format!(
                    "invalid vault entry at CSV row {row}; check its fields and notes size"
                ))
            })?;
        items.push(item);
    }
    Ok(items)
}

/// A CSV file, a JSON array of items or an unencrypted Bitwarden export.
pub fn parse_import(data: &[u8]) -> Result<Vec<Item>, ImportError> {
    parse_import_columns(data, &BTreeMap::new())
}

/// Like [`parse_import`], with the CSV header names the caller mapped to fields.
pub fn parse_import_columns(
    data: &[u8],
    columns: &BTreeMap<String, String>,
) -> Result<Vec<Item>, ImportError> {
    let data = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data);
    let text = std::str::from_utf8(data).ok().map(str::trim);
    let Some(text) = text.filter(|text| !text.is_empty() && text.len() <= IMPORT_LIMIT) else {
        return Err(other("import requires a CSV or JSON file up to 8 MiB"));
    };
    if text.starts_with("PK\x03\x04") {
        return Err(other(
            "1Password .1pux archives are not supported; export CSV or JSON",
        ));
    }
    let mut items = match text.as_bytes()[0] {
        b'[' => json_items(text.as_bytes())?,
        b'{' => vendor_items(text.as_bytes())?,
        _ => csv_items(text, columns)?,
    };
    if items.is_empty() || items.len() > 1000 {
        return Err(other("import between 1 and 1000 entries"));
    }
    for (row, item) in items.iter_mut().enumerate() {
        item.id = "import".into();
        item.revision = 0;
        if item.kind.is_empty() {
            item.kind = "login".into();
        }
        item.fields.get_or_insert_default();
        for (n, code) in item.codes.get_or_insert_default().iter_mut().enumerate() {
            if code.id.is_empty() {
                code.id = format!("code_{n}");
            }
        }
        validate(item).map_err(|_| {
            other(format!(
                "invalid vault entry at row {}; check its type, website and fields",
                row + 1
            ))
        })?;
    }
    Ok(items)
}

// What the typed database forgets: the order of an entry's strings and
// attachments, and its tags as written. Keyed by the entry's UUID.
#[derive(Default)]
struct Shape {
    keys: Vec<String>,
    binaries: Vec<String>,
    tags: String,
}

fn shapes(xml: &[u8]) -> Option<HashMap<u128, Shape>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let document = roxmltree::Document::parse(std::str::from_utf8(xml).ok()?).ok()?;
    let mut out = HashMap::new();
    for entry in document.descendants().filter(|node| {
        node.has_tag_name("Entry")
            && node
                .parent_element()
                .is_some_and(|parent| parent.has_tag_name("Group"))
    }) {
        let text = |name: &str| {
            entry
                .children()
                .find(|child| child.has_tag_name(name))
                .and_then(|child| child.text())
                .unwrap_or_default()
        };
        let uuid = STANDARD.decode(text("UUID").trim()).ok()?;
        let named = |tag: &'static str| {
            entry
                .children()
                .filter(move |child| child.has_tag_name(tag))
                .filter_map(|child| child.children().find(|node| node.has_tag_name("Key")))
                .map(|key| key.text().unwrap_or_default().to_owned())
                .collect()
        };
        out.insert(
            u128::from_be_bytes(uuid.try_into().ok()?),
            Shape {
                keys: named("String"),
                binaries: named("Binary"),
                tags: text("Tags").to_owned(),
            },
        );
    }
    Some(out)
}

/// Decrypts a KeePass database in memory and maps standard and custom fields.
/// Attachments and history are not imported.
pub fn parse_kdbx(data: &[u8], password: &str, key_file: &[u8]) -> Result<Vec<Item>, ImportError> {
    if data.is_empty()
        || data.len() > KDBX_LIMIT
        || !is_kdbx(data)
        || (password.is_empty() && key_file.is_empty())
        || key_file.len() > KEY_FILE_LIMIT
    {
        return Err(ImportError::Kdbx);
    }
    let key = || {
        let mut key = DatabaseKey::new();
        if !password.is_empty() {
            key = key.with_password(password);
        }
        if !key_file.is_empty() {
            key = key
                .with_keyfile(&mut &key_file[..])
                .map_err(|_| ImportError::Kdbx)?;
        }
        Ok(key)
    };
    // A malformed file must not take the server down.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let db = Database::parse(data, key()?).map_err(|err| {
            let text = format!("{err:?}");
            if text.contains("CipherID") || text.contains("InvalidCipher") {
                ImportError::KdbxFormat
            } else {
                ImportError::Kdbx
            }
        })?;
        let xml = Database::get_xml(&mut &data[..], key()?).map_err(|_| ImportError::Kdbx)?;
        let shapes = shapes(&xml).ok_or(ImportError::Kdbx)?;
        let mut items = Vec::new();
        walk(&db, db.root(), &shapes, "", 0, &mut items)?;
        if items.is_empty() {
            return Err(ImportError::Kdbx);
        }
        Ok(items)
    }))
    .unwrap_or(Err(ImportError::Kdbx))
}

fn walk(
    db: &Database,
    group: GroupRef<'_>,
    shapes: &HashMap<u128, Shape>,
    parent: &str,
    depth: usize,
    items: &mut Vec<Item>,
) -> Result<(), ImportError> {
    if depth > 64 {
        return Err(ImportError::Content);
    }
    if db
        .meta
        .recyclebin_uuid
        .is_some_and(|id| !id.is_nil() && group.id().uuid() == id)
    {
        return Ok(());
    }
    let name = group.name.trim();
    let location = match (parent.is_empty(), name.is_empty()) {
        (_, true) => parent.to_owned(),
        (true, false) => name.to_owned(),
        (false, false) => format!("{parent}/{name}"),
    };
    let empty = Shape::default();
    for id in group.entry_ids() {
        let Some(entry) = db.entry(id) else { continue };
        let shape = shapes.get(&id.uuid().as_u128()).unwrap_or(&empty);
        let values: Vec<(String, String)> = shape
            .keys
            .iter()
            .map(|key| (key.clone(), entry.get(key).unwrap_or_default().to_owned()))
            .collect();
        if let Some(item) = kdbx_item(&values, shape, &location)? {
            items.push(item);
            if items.len() > 1000 {
                return Err(ImportError::Limit);
            }
        }
    }
    for child in group.groups() {
        walk(db, child, shapes, &location, depth + 1, items)?;
    }
    Ok(())
}

fn kdbx_item(
    values: &[(String, String)],
    shape: &Shape,
    group: &str,
) -> Result<Option<Item>, ImportError> {
    let mut used = HashSet::new();
    let mut take = |names: &[&str]| {
        for name in names {
            for (n, (key, value)) in values.iter().enumerate() {
                if !used.contains(&n) && key.trim().to_lowercase() == name.to_lowercase() {
                    used.insert(n);
                    return value.clone();
                }
            }
        }
        String::new()
    };
    let title = take(&["Title"]);
    let username = take(&["UserName", "Username", "Login Name", "Login"]);
    let password = take(&["Password"]);
    let url = take(&["URL", "Website", "Web Site"]);
    let notes_raw = take(&["Notes", "Note", "Comments"]);
    let totp_raw = take(&["otpauth", "OTP Auth", "TOTP Seed", "TOTP", "OTP", "otp"]);
    let recovery = take(&[
        "recovery.codes",
        "Recovery Codes",
        "Recovery Code",
        "recovery codes",
        "Recovery",
    ]);
    let mut trimmed = |names: &[&str]| take(names).trim().to_owned();
    let holder = trimmed(&["Cardholder", "Cardholder Name", "Holder", "Name on Card"]);
    let number = trimmed(&["Card Number", "Number", "Credit Card Number"]);
    let expiry = trimmed(&["Expiry", "Expiration", "Expiry Date", "Expiration Date"]);
    let cvc = trimmed(&[
        "CVC",
        "CVV",
        "Security Code",
        "Card Code",
        "Verification Number",
    ]);
    let pin = trimmed(&["PIN"]);
    let ssid = trimmed(&["SSID", "Network Name", "Network"]);
    let security = trimmed(&["Security", "Encryption", "Wi-Fi Security", "WiFi Security"]);
    let token = trimmed(&["API Key", "API Token", "Token", "Access Token"]);
    let credential_id = trimmed(&["KPEX_PASSKEY_CREDENTIAL_ID"]);
    let private_key = take(&["KPEX_PASSKEY_PRIVATE_KEY_PEM"]);
    let mut trimmed = |names: &[&str]| take(names).trim().to_owned();
    let rp = trimmed(&["KPEX_PASSKEY_RELYING_PARTY"]);
    let passkey_user = trimmed(&["KPEX_PASSKEY_USERNAME"]);
    let user_handle = trimmed(&["KPEX_PASSKEY_USER_HANDLE"]);
    let sign_count = trimmed(&["VAULT_PASSKEY_SIGN_COUNT"]);

    let is_card = !number.is_empty()
        || !cvc.is_empty()
        || !pin.is_empty()
        || (!holder.is_empty() && !expiry.is_empty());
    let is_wifi = !ssid.is_empty();
    let passkey_present = [&credential_id, &rp, &user_handle, &private_key, &sign_count]
        .iter()
        .any(|value| !value.is_empty());
    let mut notes = Notes::default();
    let passkey_notes = |notes: &mut Notes| {
        for (name, value) in [
            ("Passkey credential ID", &credential_id),
            ("Passkey relying party", &rp),
            ("Passkey user handle", &user_handle),
            ("Passkey private key", &private_key),
            ("Passkey sign count", &sign_count),
        ] {
            notes.field(name, value);
        }
    };
    notes.add(&notes_raw);
    if !group.is_empty() {
        notes.add(&format!("Group: {group}"));
    }
    let mut title = title.trim().to_owned();
    let raw_title = title.clone();
    if title.len() > 256 {
        notes.add(&format!("Title: {title}"));
        let mut end = 256;
        while !title.is_char_boundary(end) {
            end -= 1;
        }
        title = title[..end].trim().to_owned();
    } else if title.is_empty() {
        title = "Untitled".into();
    }
    let totp = import_totp(&totp_raw, &mut notes);
    let codes = import_codes(&recovery)?;

    let mut fields: Vec<(&str, String)> = vec![
        ("username", username.clone()),
        ("password", password.clone()),
        ("totp", totp.clone()),
        ("token", token.clone()),
        ("holder", holder),
        ("number", number),
        ("expiry", expiry),
        ("cvc", cvc),
        ("pin", pin),
        ("ssid", ssid),
        ("security", security),
    ];
    let mut kind = "login";
    let mut active = url.clone();
    let blank = |list: &[&String]| list.iter().all(|value| value.is_empty());
    if !credential_id.is_empty() && !private_key.is_empty() && !rp.is_empty() {
        let passkey: Vec<(&str, &String)> = vec![
            ("username", &passkey_user),
            ("rpID", &rp),
            ("credentialID", &credential_id),
            ("userHandle", &user_handle),
            ("privateKey", &private_key),
            ("signCount", &sign_count),
        ];
        let candidate = Item {
            id: "import".into(),
            kind: "passkey".into(),
            title: title.clone(),
            url: format!("https://{rp}"),
            fields: Some(
                passkey
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), (*value).clone()))
                    .collect(),
            ),
            codes: Some(codes.clone()),
            revision: 0,
            origins: None,
        };
        if validate(&candidate).is_ok() {
            kind = "passkey";
            let mut mapped: Vec<(&str, String)> = passkey
                .iter()
                .map(|(key, value)| (*key, (*value).clone()))
                .collect();
            if passkey_user.is_empty() {
                mapped[0].1 = username.clone();
            }
            let shown = mapped[0].1.clone();
            mapped.extend(fields.into_iter().filter(|(key, _)| *key != "username"));
            fields = mapped;
            active = candidate.url;
            if !username.is_empty() && username != shown {
                notes.field("Username", &username);
            }
            if !url.is_empty() && url != active {
                notes.field("URL", &url);
            }
        } else {
            passkey_notes(&mut notes);
        }
    } else if is_card {
        kind = "card";
    } else if is_wifi {
        kind = "wifi";
    } else if !token.is_empty() && blank(&[&username, &password]) {
        kind = "api";
    } else if !totp.is_empty() && blank(&[&username, &password, &url]) && codes.is_empty() {
        kind = "totp";
    } else if !codes.is_empty() && blank(&[&username, &password, &url, &totp]) {
        kind = "recovery";
    } else if blank(&[&username, &password, &url, &totp, &token]) && codes.is_empty() {
        kind = "note";
    } else if passkey_present {
        passkey_notes(&mut notes);
    }
    for (n, (key, value)) in values.iter().enumerate() {
        if !used.contains(&n) && !key.is_empty() && !value.is_empty() {
            notes.field(key, value);
        }
    }
    if !shape.tags.trim().is_empty() {
        notes.add(&format!("Tags: {}", shape.tags.trim()));
    }
    for name in &shape.binaries {
        if !name.trim().is_empty() {
            notes.add(&format!("Attachment: {}", name.trim()));
        }
    }
    let item = import_item(kind, &title, &active, &fields, codes, notes)?;
    if raw_title.is_empty() && values.is_empty() && shape.binaries.is_empty() {
        return Ok(None);
    }
    Ok(Some(item))
}
