//! `--raw` prints the value alone, so it can be piped into a form or a command.
//! The default JSON shape is unchanged, and the autofill host still parses it.

use serde_json::{Value, json};
use std::process::Output;
use super::vault;

const PASSWORD: &str = "read-test-password";
const SEED: &str = "JBSWY3DPEHPK3PXP";

fn ok(output: Output) -> String {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn scratch() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("read.kdbx");
    ok(vault(dir.path(), &database, &["create", "--password", PASSWORD]));
    ok(vault(
        dir.path(),
        &database,
        &[
            "put",
            "Example",
            "--username",
            "person@example.com",
            "--password",
            "stored-secret",
            "--totp-seed",
            SEED,
        ],
    ));
    (dir, database)
}

#[test]
fn raw_prints_the_value_alone() {
    let (dir, database) = scratch();
    let home = dir.path();

    // A shell capture of each of these is exactly what a form needs.
    let cases: Vec<(Vec<&str>, String)> = vec![
        (
            vec!["get", "Example", "--field", "username"],
            "person@example.com\n".into(),
        ),
        (
            vec!["get", "Example", "--field", "password"],
            "stored-secret\n".into(),
        ),
        // The default field is password, so `get --raw` alone is a usable value too.
        (vec!["get", "Example", "--raw"], "stored-secret\n".into()),
        (
            vec!["get", "Example", "--field", "totp-seed"],
            format!("{SEED}\n"),
        ),
    ];
    for (mut args, expected) in cases {
        if !args.contains(&"--raw") {
            args.push("--raw");
        }
        assert_eq!(ok(vault(home, &database, &args)), expected, "{args:?}");
    }

    let code = ok(vault(home, &database, &["totp", "Example", "--raw"]));
    assert_eq!(code.trim().len(), 6, "{code:?}");
    assert!(code.trim().chars().all(|c| c.is_ascii_digit()), "{code:?}");
}

#[test]
fn json_output_is_unchanged_without_raw() {
    let (dir, database) = scratch();
    let home = dir.path();

    let username: Value = serde_json::from_str(&ok(vault(
        home,
        &database,
        &["get", "Example", "--field", "username"],
    )))
    .unwrap();
    assert_eq!(username, json!({"title": "Example", "username": "person@example.com"}));

    let password: Value =
        serde_json::from_str(&ok(vault(home, &database, &["get", "Example", "--field", "password"]))).unwrap();
    assert_eq!(
        password,
        json!({"title": "Example", "username": "person@example.com", "password": "stored-secret"})
    );

    let totp: Value = serde_json::from_str(&ok(vault(home, &database, &["totp", "Example"]))).unwrap();
    assert_eq!(totp["title"], "Example");
    assert!(totp["code"].is_string());
    assert!(totp["secondsUntilExpiry"].is_u64());
}
