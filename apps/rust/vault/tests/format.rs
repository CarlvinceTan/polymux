//! A merged or saved vault matches what Go writes: history versions keep their own
//! attachments, a vault starts as KDBX 4.0 and rises to 4.1 only for 4.1 content, and an
//! entry keeps its fields in order (TestRustServeVaultFormat compares this with Go itself).

use chrono::NaiveDate;
use keepass::{Database, DatabaseKey, db::Value};
use polymux_vault::{FileKeys, Item, Store};
use std::{collections::BTreeMap, fs, path::PathBuf};

const SHARED: &str = "shared-password";
const KEPT: &str = "11111111111111111111111111111111";
const FRESH: &str = "22222222222222222222222222222222";

fn root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "polymux-vault-format-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn store(dir: &std::path::Path) -> Store {
    let keys = FileKeys {
        dir: dir.join("keys"),
        protection: "owner-only file",
    };
    Store::new(dir.join("vault"), Box::new(keys))
}

fn item(id: &str) -> Item {
    Item {
        id: id.into(),
        kind: "login".into(),
        title: "Local".into(),
        url: "https://example.com".into(),
        fields: Some(BTreeMap::from([("password".into(), "local".into())])),
        codes: Some(vec![]),
        revision: 0,
        origins: None,
    }
}

fn year(year: i32) -> chrono::NaiveDateTime {
    NaiveDate::from_ymd_opt(year, 3, 4)
        .unwrap()
        .and_hms_opt(5, 6, 7)
        .unwrap()
}

fn data(bytes: &str) -> Value<Vec<u8>> {
    Value::unprotected(bytes.as_bytes().to_vec())
}

fn open(path: &std::path::Path, password: &str) -> Database {
    Database::parse(
        &fs::read(path).unwrap(),
        DatabaseKey::new().with_password(password),
    )
    .unwrap()
}

/// A vault with one entry whose history holds two versions, each with attachments.
fn external(path: &std::path::Path) {
    let mut db = Database::new();
    db.config.version = keepass::config::DatabaseVersion::KDB4(0);
    let id = keepass::db::EntryId::from_uuid(uuid::Uuid::parse_str(KEPT).unwrap());
    {
        let mut root = db.root_mut();
        let mut entry = root.add_entry_with_id(id).unwrap();
        for (key, value) in [
            ("Title", "Title"),
            ("zeta", "last"),
            ("alpha", "first"),
            ("Password", "external"),
        ] {
            entry.set_unprotected(key, value);
        }
        entry.set_unprotected("polymux.revision", "2");
        entry.times.last_modification = Some(year(2034));
        entry.add_attachment("edited.txt", data("edited live"));
        entry.add_attachment("a.txt", data("first"));
    }
    let versions: Vec<_> = [(2031, "oldest"), (2032, "prior")]
        .into_iter()
        .map(|(when, name)| {
            let mut version = db.entry(id).unwrap().clone();
            version.times.last_modification = Some(year(when));
            let files = vec![
                (format!("{name}.txt"), data(&format!("{name} file"))),
                ("shared.txt".to_owned(), data(name)),
            ];
            (version, files)
        })
        .collect();
    db.replace_history(id, versions);
    let mut out = Vec::new();
    db.save(&mut out, DatabaseKey::new().with_password(SHARED))
        .unwrap();
    fs::write(path, out).unwrap();
}

fn files(db: &Database, entry: &keepass::db::Entry) -> Vec<(String, String)> {
    db.attachment_data(entry)
        .into_iter()
        .map(|(name, value)| (name, String::from_utf8(value.get().clone()).unwrap()))
        .collect()
}

#[test]
fn a_merge_carries_history_attachments_fields_and_version() {
    let base = root("merge");
    let mut vault = store(&base);
    vault.save(item(KEPT)).unwrap();
    let theirs = base.join("theirs.kdbx");
    external(&theirs);
    vault.merge_file(&theirs, SHARED).unwrap();

    let held = base.join("vault").join("vault.kdbx");
    let password = fs::read_to_string(base.join("keys").join("password")).unwrap();
    let bytes = fs::read(&held).unwrap();
    // The header says 4.0: minor version bytes 8..10, major 10..12.
    assert_eq!(&bytes[8..12], &[0, 0, 4, 0], "a new vault is KDBX 4.0");
    let db = open(&held, password.trim());
    let entry = db
        .entry(keepass::db::EntryId::from_uuid(
            uuid::Uuid::parse_str(KEPT).unwrap(),
        ))
        .unwrap();
    // Fields keep the order the file lists them in.
    let keys: Vec<&str> = entry.fields.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        ["Title", "zeta", "alpha", "Password", "polymux.revision"]
    );
    assert_eq!(
        files(&db, &entry),
        [
            ("edited.txt".into(), "edited live".into()),
            ("a.txt".into(), "first".into())
        ]
    );
    // The local version joins the two the file carried, oldest first, none sharing bytes.
    let versions = entry.history.as_ref().unwrap().get_entries();
    assert_eq!(versions.len(), 3);
    assert_ne!(
        versions[0].times.last_modification,
        Some(year(2031)),
        "the local copy is oldest"
    );
    assert_eq!(versions[1].times.last_modification, Some(year(2031)));
    assert_eq!(
        files(&db, &versions[1]),
        [
            ("oldest.txt".into(), "oldest file".into()),
            ("shared.txt".into(), "oldest".into())
        ]
    );
    assert_eq!(
        files(&db, &versions[2]),
        [
            ("prior.txt".into(), "prior file".into()),
            ("shared.txt".into(), "prior".into())
        ]
    );
    assert!(files(&db, &versions[0]).is_empty());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn an_entry_new_to_the_vault_keeps_its_history_attachments() {
    let base = root("new");
    let mut vault = store(&base);
    vault.save(item(FRESH)).unwrap();
    let theirs = base.join("theirs.kdbx");
    external(&theirs);
    vault.merge_file(&theirs, SHARED).unwrap();
    let held = base.join("vault").join("vault.kdbx");
    let password = fs::read_to_string(base.join("keys").join("password")).unwrap();
    let db = open(&held, password.trim());
    let entry = db
        .entry(keepass::db::EntryId::from_uuid(
            uuid::Uuid::parse_str(KEPT).unwrap(),
        ))
        .unwrap();
    let versions = entry.history.as_ref().unwrap().get_entries();
    assert_eq!(versions.len(), 2);
    assert_eq!(
        files(&db, &versions[0])[0],
        ("oldest.txt".into(), "oldest file".into())
    );
    assert_eq!(
        files(&db, &versions[1])[0],
        ("prior.txt".into(), "prior file".into())
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn content_only_kdbx_41_holds_raises_the_version() {
    let mut db = Database::new();
    db.config.version = keepass::config::DatabaseVersion::KDB4(0);
    let mut out = Vec::new();
    db.save(&mut out, DatabaseKey::new().with_password(SHARED))
        .unwrap();
    assert_eq!(&out[8..12], &[0, 0, 4, 0]);
    let mut root = db.root_mut();
    root.tags = vec!["alpha".into()];
    drop(root);
    let mut out = Vec::new();
    db.save(&mut out, DatabaseKey::new().with_password(SHARED))
        .unwrap();
    assert_eq!(&out[8..12], &[1, 0, 4, 0], "group tags need 4.1");
    assert_eq!(
        open_bytes(&out).config.version,
        keepass::config::DatabaseVersion::KDB4(1)
    );
}

fn open_bytes(bytes: &[u8]) -> Database {
    Database::parse(bytes, DatabaseKey::new().with_password(SHARED)).unwrap()
}
