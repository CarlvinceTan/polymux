//! Ports `packages/vault/sync_test.go`: two devices share a folder that something else
//! syncs; each keeps its embedded copy.

use polymux_vault::{Code, Error, FileKeys, Item, Store, SyncError};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    thread::sleep,
    time::Duration,
};

struct Device {
    dir: PathBuf,
}

impl Device {
    fn new(root: &Path, name: &str) -> Self {
        Self {
            dir: root.join(name),
        }
    }

    fn open(&self) -> Store {
        let keys = FileKeys {
            dir: self.dir.join("keys"),
            protection: "owner-only file",
        };
        Store::new(self.dir.join("vault"), Box::new(keys))
    }

    fn password(&self) -> String {
        fs::read_to_string(self.dir.join("keys").join("password")).unwrap_or_default()
    }
}

fn item(id: &str, title: &str) -> Item {
    Item {
        id: id.into(),
        kind: "login".into(),
        title: title.into(),
        url: "https://example.com".into(),
        fields: Some(BTreeMap::from([
            ("username".into(), "owner".into()),
            ("password".into(), "first".into()),
        ])),
        codes: Some(vec![Code {
            id: "one".into(),
            value: "recovery-one".into(),
            used: false,
        }]),
        revision: 0,
        origins: None,
    }
}

fn root(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("polymux-vault-sync-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

// Modification times have one second of precision, so a later edit waits for the next one.
fn tick() {
    sleep(Duration::from_millis(1100));
}

#[test]
fn two_devices_share_a_folder() {
    let base = root("folder");
    let shared = base.join("iCloud");
    fs::create_dir(&shared).unwrap();
    let (da, db) = (Device::new(&base, "a"), Device::new(&base, "b"));
    let (mut a, mut b) = (da.open(), db.open());

    let first = a.save(item("first", "Site")).unwrap();
    let shared_text = shared.to_str().unwrap();
    assert_eq!(
        a.set_sync(shared_text, "short").unwrap_err(),
        SyncError::Weak
    );
    let status = a.set_sync(shared_text, "shared-password").unwrap();
    assert_eq!(status.state, "synced");
    assert_eq!(da.password(), "shared-password");
    assert_eq!(
        b.set_sync(shared_text, "wrong-password").unwrap_err(),
        SyncError::Password
    );
    b.save(item("b-only", "Only on B")).unwrap();
    b.set_sync(shared_text, "shared-password").unwrap();
    assert_eq!(db.password(), "shared-password");
    b.get(&first.id).expect("B got A's entry");
    a.get("b-only").expect("A got B's entry");

    // An edit on B reaches A, and A's stale copy of it is refused.
    tick();
    let mut stale = a.get(&first.id).unwrap();
    let mut edit = b.get(&first.id).unwrap();
    edit.fields = Some(BTreeMap::from([("password".into(), "edited-on-b".into())]));
    b.edit(edit, &[]).unwrap();
    assert_eq!(a.get(&first.id).unwrap().field("password"), "edited-on-b");
    stale.title = "Stale".into();
    assert_eq!(a.save(stale), Err(Error::Conflict));

    // Offline: A keeps working on its embedded copy and catches up later.
    let hidden = base.join("iCloud.away");
    fs::rename(&shared, &hidden).unwrap();
    a.save(item("offline", "Made offline")).unwrap();
    assert_eq!(a.sync().unwrap().state, "unavailable");
    fs::rename(&hidden, &shared).unwrap();
    assert_eq!(a.sync().unwrap().state, "synced");
    b.get("offline").expect("offline entry reached B");

    // Deletes carry over instead of coming back.
    let gone = b.get("b-only").unwrap();
    b.delete("b-only", gone.revision).unwrap();
    assert_eq!(a.get("b-only"), Err(Error::Missing));
    assert_eq!(b.get("b-only"), Err(Error::Missing));

    // A conflict copy left by the sync service is merged and removed.
    let conflict = shared.join("vault 2.kdbx");
    let dc = Device::new(&base, "c");
    fs::create_dir_all(dc.dir.join("keys")).unwrap();
    let mut c = dc.open();
    let conflict_text = conflict.to_str().unwrap();
    assert_eq!(c.set_sync(conflict_text, "").unwrap_err(), SyncError::Weak);
    c.set_sync(conflict_text, "shared-password").unwrap();
    c.save(item("from-conflict", "From a conflict copy"))
        .unwrap();
    drop(c);
    a.get("from-conflict").expect("conflict copy merged");
    assert!(!conflict.exists(), "conflict copy left behind");

    // Turning sync off keeps the vault.
    assert_eq!(a.set_sync("", "").unwrap().state, "off");
    a.get(&first.id).unwrap();
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn an_unwritable_folder_keeps_changes_pending() {
    use std::os::unix::fs::PermissionsExt as _;
    let base = root("unwritable");
    let shared = base.join("iCloud");
    fs::create_dir(&shared).unwrap();
    let (da, dother) = (Device::new(&base, "a"), Device::new(&base, "other"));
    let mut a = da.open();
    a.set_sync(shared.to_str().unwrap(), "shared-password")
        .unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o500)).unwrap();
    // A root user can write anywhere, so there is nothing to observe.
    let writable = fs::write(shared.join("probe"), b"x").is_ok();
    let saved = a.save(item("kept", "Kept")).unwrap();
    assert_eq!(a.list().unwrap().len(), 1);
    let state = a.sync().unwrap().state;
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o700)).unwrap();
    if !writable {
        assert_eq!(state, "pending");
    }
    assert_eq!(a.sync().unwrap().state, "synced");
    let mut other = dother.open();
    other
        .set_sync(shared.to_str().unwrap(), "shared-password")
        .unwrap();
    other
        .get(&saved.id)
        .expect("the pending change reached the folder");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn sync_rejects_bad_locations() {
    let base = root("location");
    let d = Device::new(&base, "a");
    let mut a = d.open();
    assert_eq!(
        a.set_sync("relative/folder", "shared-password")
            .unwrap_err(),
        SyncError::Location
    );
    let missing = base.join("missing");
    assert_eq!(
        a.set_sync(missing.to_str().unwrap(), "shared-password")
            .unwrap_err(),
        SyncError::Unavailable
    );
    let own = base.join("a").join("vault");
    assert_eq!(
        a.set_sync(own.to_str().unwrap(), "shared-password")
            .unwrap_err(),
        SyncError::Location
    );
    assert_eq!(a.sync().unwrap().state, "off");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn merge_file_brings_in_another_vault_and_keeps_this_one_on_a_tie() {
    let base = root("merge");
    let (da, db) = (Device::new(&base, "a"), Device::new(&base, "b"));
    let (mut a, mut b) = (da.open(), db.open());
    a.save(item("shared", "A's title")).unwrap();
    b.save(item("only-b", "Only on B")).unwrap();
    let theirs = base.join("b").join("vault").join("vault.kdbx");
    let copy = base.join("theirs.kdbx");
    fs::copy(&theirs, &copy).unwrap();
    a.merge_file(&copy, db.password().trim()).unwrap();
    a.get("only-b").expect("B's entry joined");
    assert_eq!(a.get("shared").unwrap().title, "A's title");
    assert_eq!(a.merge_file(&copy, "wrong-password"), Err(Error::Invalid));
    let _ = fs::remove_dir_all(&base);
}
