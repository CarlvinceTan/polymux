//! `vault list` and `put` output never carry an entry's notes (recovery codes live there) or
//! field values; only `list --include-notes` / `--include-fields` add them, for in-process scripts.
//! The fixture is synthetic.

use serde_json::Value;
use std::process::Output;
use super::vault;

const PASSWORD: &str = "list-test-password";
const NOTES_SENTINEL: &str = "SENTINEL-NOTES-backup-codes-7731";
const FIELD_SENTINEL: &str = "SENTINEL-FIELD-4492";

fn text(output: Output) -> String {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn list_and_put_never_print_notes_or_field_values_unless_asked() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let database = home.join("list.kdbx");
    text(vault(home, &database, &["create", "--password", PASSWORD]));
    let field = format!("memo={FIELD_SENTINEL}");
    let put = text(vault(
        home,
        &database,
        &["put", "Example", "--username", "person@example.com", "--url", "https://example.com", "--password", "pw-1",
          "--notes", NOTES_SENTINEL, "--field", &field],
    ));
    assert!(!put.contains(NOTES_SENTINEL) && !put.contains(FIELD_SENTINEL), "put echoed notes or a field value");
    // Updating an entry that already has notes must not echo them either.
    let again = text(vault(home, &database, &["put", "Example", "--username", "person@example.com"]));
    assert!(!again.contains(NOTES_SENTINEL), "put echoed existing notes");

    let default = text(vault(home, &database, &["list"]));
    assert!(!default.contains(NOTES_SENTINEL), "list printed notes");
    assert!(!default.contains(FIELD_SENTINEL), "list printed a field value");
    let json: Value = serde_json::from_str(&default).unwrap();
    let entry = &json["entries"][0];
    assert_eq!(entry["title"], "Example");
    assert_eq!(entry["username"], "person@example.com");
    assert_eq!(entry["url"], "https://example.com");
    assert!(entry.get("notes").is_none() && entry.get("fields").is_none());

    let with_notes = text(vault(home, &database, &["list", "--include-notes"]));
    assert!(with_notes.contains(NOTES_SENTINEL) && !with_notes.contains(FIELD_SENTINEL));
    let with_fields = text(vault(home, &database, &["list", "--include-fields"]));
    assert!(with_fields.contains(FIELD_SENTINEL) && !with_fields.contains(NOTES_SENTINEL));

    // The explicit read still works.
    assert_eq!(text(vault(home, &database, &["get", "Example", "--field", "notes", "--raw"])).trim(), NOTES_SENTINEL);
}
