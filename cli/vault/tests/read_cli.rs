//! `--raw` prints the value alone, so it can be piped into a form or a command.
//! The default JSON shape is unchanged, and the autofill host still parses it.

use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const PASSWORD: &str = "read-test-password";
const SEED: &str = "JBSWY3DPEHPK3PXP";

/// `vault create` stores the master password in the macOS Keychain, and a temp HOME has no login
/// keychain; give it one. HOME and VAULT_FILE both point into the temp directory, so nothing here
/// can reach the real vault.
fn prepare_keychain(home: &Path) {
    let keychain = home.join("Library/Keychains/login.keychain-db");
    fs::create_dir_all(keychain.parent().unwrap()).unwrap();
    let keychain = keychain.to_str().unwrap();
    for args in [&["create-keychain", "-p", PASSWORD, keychain][..], &["default-keychain", "-s", keychain][..]] {
        let status = Command::new("/usr/bin/security").env("HOME", home).args(args).status().unwrap();
        assert!(status.success(), "security {args:?}");
    }
}

fn vault(home: &Path, database: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vault"))
        .env_clear()
        .env("HOME", home)
        .env("VAULT_FILE", database)
        .env("VAULT_PASSWORD", PASSWORD)
        .args(args)
        .output()
        .unwrap()
}

fn ok(output: Output) -> String {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn scratch() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    prepare_keychain(dir.path());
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
