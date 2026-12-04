use polymux_vault::{Code, Error, FileKeys, Item, Store};
use std::collections::BTreeMap;

fn item(id: &str) -> Item {
    Item {
        id: id.into(),
        kind: "login".into(),
        title: "Site".into(),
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

#[test]
fn entries_survive_reopen_and_edits() {
    let dir = std::env::temp_dir().join(format!("polymux-vault-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let open = || {
        let keys = FileKeys {
            dir: dir.join("keys"),
            protection: "owner-only file",
        };
        Store::new(dir.join("vault"), Box::new(keys))
    };
    let mut store = open();
    assert!(!store.status().created);
    let id = "0123456789abcdef0123456789abcdef";
    assert_eq!(store.save(item(id)).unwrap().revision, 1);
    assert_eq!(store.save(item(id)), Err(Error::Conflict));
    let mut change = item(id);
    change.revision = 1;
    change.fields = Some(BTreeMap::from([("password".into(), "second".into())]));
    change.codes = None;
    assert_eq!(store.edit(change, &[]).unwrap().revision, 2);

    let mut store = open();
    let saved = store.get(id).unwrap();
    assert_eq!(
        (saved.field("username"), saved.field("password")),
        ("owner", "second")
    );
    let values = store
        .values(id, "https://example.com", &["recovery"])
        .unwrap();
    assert_eq!(values["recovery"], "recovery-one");
    assert!(
        store
            .values(id, "https://example.com", &["recovery"])
            .is_err()
    );
    assert!(open().get(id).unwrap().codes.unwrap()[0].used);
    assert_eq!(store.delete(id, 1), Err(Error::Conflict));
    store.delete(id, 3).unwrap();
    assert_eq!(open().get(id), Err(Error::Missing));
    std::fs::remove_dir_all(&dir).unwrap();
}
