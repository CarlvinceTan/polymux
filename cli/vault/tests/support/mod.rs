//! CLI process tests, not macOS Keychain verification. The latter requires a disposable macOS user.

use super::{Cli, KEYCHAIN_SERVICE};
use anyhow::{Result, bail, ensure};
use clap::Parser;
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

mod fields_cli;
mod list_cli;
mod passkey_cli;
mod read_cli;

pub(super) fn security(args: &[&str]) -> Result<String> {
    let home = PathBuf::from(env::var_os("HOME").unwrap());
    let database = env::var("VAULT_FILE")?;
    ensure!(Path::new(&database).parent() == Some(home.as_path()));
    let store = Path::new(&database).with_added_extension("credential");
    match args {
        ["add-generic-password", "-U", "-s", KEYCHAIN_SERVICE, "-a", account, "-w", password]
            if *account == database =>
        {
            let mut file = tempfile::NamedTempFile::new_in(home)?;
            file.write_all(password.as_bytes())?;
            file.persist(store)?;
            Ok(String::new())
        }
        ["find-generic-password", "-s", KEYCHAIN_SERVICE, "-a", account, "-w"]
            if *account == database => Ok(fs::read_to_string(store)?),
        _ => bail!("unexpected fixture credential request"),
    }
}

// Keep libtest's progress text out of the CLI's byte-exact stdout assertions.
const START: &str = "\n--- vault fixture ---\n";

pub(super) fn parse() -> Cli {
    let args: Vec<String> = serde_json::from_str(&env::var("FIXTURE_ARGS").unwrap()).unwrap();
    Cli::parse_from(std::iter::once("vault".to_owned()).chain(args))
}

#[test]
#[ignore = "subprocess entry point only"]
fn child() {
    if env::var_os("FIXTURE_ARGS").is_none() {
        return;
    }
    print!("{START}");
    io::stdout().flush().unwrap();
    super::main();
    std::process::exit(0);
}

fn invoke(home: &Path, database: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    run(home, database, args, stdin, None)
}

fn run(home: &Path, database: &Path, args: &[&str], stdin: Option<&str>, password: Option<&str>) -> Output {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["--exact", "support::child", "--ignored", "--nocapture"])
        .env_clear()
        .env("HOME", home)
        .env("VAULT_FILE", database)
        .env("FIXTURE_ARGS", serde_json::to_string(args).unwrap())
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(password) = password {
        command.env("VAULT_PASSWORD", password);
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = stdin {
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    }
    let mut output = child.wait_with_output().unwrap();
    let start = output.stdout.windows(START.len()).position(|w| w == START.as_bytes())
        .expect("CLI fixture did not start");
    output.stdout.drain(..start + START.len());
    output
}

fn vault(home: &Path, database: &Path, args: &[&str]) -> Output {
    invoke(home, database, args, None)
}

#[test]
fn reopens_without_password_environment() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("reopen.kdbx");
    assert!(vault(home.path(), &path, &["create", "--password", "fixture"]).status.success());
    let list = vault(home.path(), &path, &["list"]);
    assert!(list.status.success());
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&list.stdout).unwrap()["entries"], serde_json::json!([]));
    let store = path.with_added_extension("credential");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(&store).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!run(home.path(), &path, &["list"], None, Some("wrong")).status.success());
    fs::remove_file(store).unwrap();
    assert!(!vault(home.path(), &path, &["list"]).status.success());
    assert!(run(home.path(), &path, &["list"], None, Some("fixture")).status.success());
}
