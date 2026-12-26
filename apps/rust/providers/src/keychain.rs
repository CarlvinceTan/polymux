//! The secret store: a macOS Keychain item per provider key, scoped to this
//! server's data directory, with an owner-only file where there is no Keychain.

use crate::credentials::SecretStore;
use crate::sha256::{hex, sha256, unhex};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::thread::sleep;
use std::time::Duration;

/// The Keychain service every provider key is stored under.
pub const SERVICE: &str = "com.polymux.provider";

const FAILED: &str = "provider keychain operation failed";
#[cfg(not(windows))]
const NO_CREDENTIALS: &str = "Credential Manager exists only on Windows";
const TIMEOUT: Duration = Duration::from_secs(10);

/// Where secrets go: the Keychain on macOS, Credential Manager on Windows, an
/// owner-only file elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Security,
    File,
    /// Windows Credential Manager, with DPAPI-sealed spill files for large secrets.
    Credential,
}

pub struct Keychain {
    dir: PathBuf,
    backend: Backend,
    /// The command that talks to the Keychain; `/usr/bin/security` except in tests.
    command: PathBuf,
}

/// Set to `file` to keep every secret in owner-only files and never call the macOS
/// `security` tool, so tests and disposable servers cannot reach the login Keychain.
/// Go reads the same variable.
pub const BACKEND_ENV: &str = "POLYMUX_KEYCHAIN_BACKEND";

/// A stand-in for `security`, honoured only with the file backend: a call to it
/// means a Keychain call slipped past the switch.
pub const SECURITY_ENV: &str = "POLYMUX_SECURITY_BIN";

/// Whether secrets stay out of the Keychain: asked for by the environment, and
/// always inside this crate's own unit tests.
pub fn file_backend() -> bool {
    cfg!(test) || std::env::var_os(BACKEND_ENV).is_some_and(|value| value == "file")
}

/// Warns once per process that Windows secrets are in plain files, which only an
/// explicit POLYMUX_KEYCHAIN_BACKEND=file chooses over Credential Manager.
pub fn warn_file_store() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    if cfg!(windows) && !cfg!(test) {
        WARNED.call_once(|| {
            eprintln!(
                "level=WARN msg=\"experimental: secrets are stored in plain files guarded only by Windows profile permissions\""
            );
        });
    }
}

/// The tool that reads and writes Keychain items.
pub fn security_bin() -> PathBuf {
    match std::env::var_os(SECURITY_ENV) {
        Some(bin) if !bin.is_empty() && file_backend() => bin.into(),
        _ => PathBuf::from("/usr/bin/security"),
    }
}

impl Keychain {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let backend = if cfg!(target_os = "macos") && !file_backend() {
            Backend::Security
        } else if cfg!(windows) && !file_backend() {
            Backend::Credential
        } else {
            warn_file_store();
            Backend::File
        };
        Self::with_backend(dir, backend)
    }

    /// A keychain that uses one backend whatever the host offers, for tests.
    pub fn with_backend(dir: impl Into<PathBuf>, backend: Backend) -> Self {
        Keychain {
            dir: dir.into(),
            backend,
            command: security_bin(),
        }
    }

    /// A `Security` keychain that runs `command` in place of `/usr/bin/security`, so
    /// the Keychain logic can be tested without touching the real one.
    pub fn with_command(dir: impl Into<PathBuf>, command: impl Into<PathBuf>) -> Self {
        Keychain {
            command: command.into(),
            ..Self::with_backend(dir, Backend::Security)
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Scopes a provider's Keychain item to this server's data directory, so a
    /// second instance cannot read this one's secrets.
    pub fn account(&self, id: &str) -> String {
        let dir = if self.dir.is_absolute() {
            clean(&self.dir)
        } else {
            std::env::current_dir()
                .map(|cwd| clean(&cwd.join(&self.dir)))
                .unwrap_or_else(|_| self.dir.clone())
        };
        format!("{}/{}", hex(&sha256(dir.to_string_lossy().as_bytes())), id)
    }

    /// The file a secret is stored in on the file backend.
    pub fn file(&self, id: &str) -> PathBuf {
        let name = hex(&sha256(format!("{SERVICE}/{id}").as_bytes()));
        clean(&self.dir.join(name))
    }

    /// Reads only this profile's credential, without importing an unscoped item.
    pub fn get_scoped(&self, id: &str) -> Result<Vec<u8>, String> {
        if self.backend == Backend::Security {
            let account = self.account(id);
            let value = self.security(
                "",
                &["find-generic-password", "-s", SERVICE, "-a", &account, "-w"],
            )?;
            return unhex(&value).ok_or_else(|| FAILED.to_owned());
        }
        if self.backend == Backend::Credential {
            return self.credential_read(id);
        }
        std::fs::read(self.file(id)).map_err(|_| FAILED.to_owned())
    }

    /// The Credential Manager target: the Keychain's service and scoped account.
    pub fn target(&self, id: &str) -> String {
        format!("{SERVICE}/{}", self.account(id))
    }

    /// Where a secret too large for one credential is kept, sealed with DPAPI.
    #[cfg(windows)]
    fn spill(&self, id: &str) -> PathBuf {
        self.file(id).with_extension("dpapi")
    }

    #[cfg(windows)]
    fn credential_read(&self, id: &str) -> Result<Vec<u8>, String> {
        match polymux_wincred::read(&self.target(id), &self.spill(id)) {
            Ok(Some(value)) => Ok(value),
            _ => Err(FAILED.to_owned()),
        }
    }

    /// This profile's Credential Manager secret, or `None` when there is none.
    #[cfg(windows)]
    pub fn credential_lookup(&self, id: &str) -> Result<Option<Vec<u8>>, String> {
        polymux_wincred::read(&self.target(id), &self.spill(id)).map_err(|_| FAILED.to_owned())
    }

    #[cfg(windows)]
    fn credential_write(&self, id: &str, value: &[u8]) -> Result<(), String> {
        polymux_wincred::write(&self.target(id), value, &self.spill(id))
            .map_err(|_| FAILED.to_owned())
    }

    #[cfg(windows)]
    fn credential_delete(&self, id: &str) -> Result<(), String> {
        match polymux_wincred::delete(&self.target(id), &self.spill(id)) {
            Ok(true) => Ok(()),
            _ => Err(FAILED.to_owned()),
        }
    }

    #[cfg(not(windows))]
    fn credential_read(&self, _id: &str) -> Result<Vec<u8>, String> {
        Err(NO_CREDENTIALS.to_owned())
    }

    #[cfg(not(windows))]
    fn credential_write(&self, _id: &str, _value: &[u8]) -> Result<(), String> {
        Err(NO_CREDENTIALS.to_owned())
    }

    #[cfg(not(windows))]
    fn credential_delete(&self, _id: &str) -> Result<(), String> {
        Err(NO_CREDENTIALS.to_owned())
    }

    fn security(&self, input: &str, args: &[&str]) -> Result<String, String> {
        let mut child = Command::new(&self.command)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| FAILED.to_owned())?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        let stdout = child.stdout.take();
        let (sender, receiver) = channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut stdout) = stdout {
                let _ = stdout.read_to_end(&mut bytes);
            }
            let _ = sender.send(bytes);
        });
        // Go bounds the call by a context; the same bound here keeps a stuck
        // Keychain from holding the server.
        let deadline = std::time::Instant::now() + TIMEOUT;
        while child.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline {
            sleep(Duration::from_millis(5));
        }
        let status = match child.try_wait().ok().flatten() {
            Some(status) => status,
            None => {
                let _ = child.kill();
                return Err(FAILED.to_owned());
            }
        };
        let output = receiver
            .recv_timeout(TIMEOUT)
            .map_err(|_| FAILED.to_owned())?;
        if !status.success() {
            return Err(FAILED.to_owned());
        }
        Ok(String::from_utf8_lossy(&output).trim().to_owned())
    }
}

fn clean(dir: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in dir.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                _ => out.push(part),
            },
            _ => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

impl SecretStore for Keychain {
    fn set(&mut self, id: &str, value: &[u8]) -> Result<(), String> {
        if self.backend == Backend::Security {
            // Hex keeps secrets and account IDs out of the command parser and argv.
            if id.contains(['"', '\\', '\r', '\n']) {
                return Err("invalid keychain account".to_owned());
            }
            let account = self.account(id);
            let script = format!(
                "add-generic-password -U -s {SERVICE} -a \"{account}\" -w \"{}\"\n",
                hex(value)
            );
            return self.security(&script, &["-i"]).map(|_| ());
        }
        if self.backend == Backend::Credential {
            return self.credential_write(id, value);
        }
        make_owner_dir(&self.dir)?;
        write_owner_only(&self.file(id), value)
    }

    fn get(&mut self, id: &str) -> Result<Vec<u8>, String> {
        if self.backend == Backend::Security {
            let account = self.account(id);
            return match self.security(
                "",
                &["find-generic-password", "-s", SERVICE, "-a", &account, "-w"],
            ) {
                Ok(value) => unhex(&value).ok_or_else(|| FAILED.to_owned()),
                // A secret saved before items were scoped by data directory.
                Err(_) => self.migrate(id),
            };
        }
        if self.backend == Backend::Credential {
            return self.credential_read(id);
        }
        std::fs::read(self.file(id)).map_err(|_| FAILED.to_owned())
    }

    fn delete(&mut self, id: &str) -> Result<(), String> {
        if self.backend == Backend::Security {
            let account = self.account(id);
            let error = self
                .security(
                    "",
                    &["delete-generic-password", "-s", SERVICE, "-a", &account],
                )
                .err()
                .map_or(Ok(()), Err);
            // Also remove a legacy unscoped item so a deleted key can't come back
            // through migrate.
            let _ = self.security("", &["delete-generic-password", "-s", SERVICE, "-a", id]);
            return error;
        }
        if self.backend == Backend::Credential {
            return self.credential_delete(id);
        }
        std::fs::remove_file(self.file(id)).map_err(|_| FAILED.to_owned())
    }
}

impl Keychain {
    /// Moves a secret saved before items were scoped by data directory.
    fn migrate(&self, id: &str) -> Result<Vec<u8>, String> {
        let value = self.security(
            "",
            &["find-generic-password", "-s", SERVICE, "-a", id, "-w"],
        )?;
        let data = unhex(&value).ok_or_else(|| FAILED.to_owned())?;
        let mut scoped = Keychain {
            dir: self.dir.clone(),
            backend: self.backend,
            command: self.command.clone(),
        };
        scoped.set(id, &data)?;
        let _ = self.security("", &["delete-generic-password", "-s", SERVICE, "-a", id]);
        Ok(data)
    }
}

/// Creates the secret folder so only its owner can enter it, as `os.MkdirAll`
/// with `0700` does.
fn make_owner_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|_| FAILED.to_owned())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path).map_err(|_| FAILED.to_owned())
    }
}

/// Writes a file only its owner can read, as the documented fallback does.
fn write_owner_only(path: &Path, value: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|_| FAILED.to_owned())?;
        file.write_all(value).map_err(|_| FAILED.to_owned())
    }
    #[cfg(not(unix))]
    {
        let mut file = std::fs::File::create(path).map_err(|_| FAILED.to_owned())?;
        file.write_all(value).map_err(|_| FAILED.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("polymux-keychain-{}-{name}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        dir
    }

    #[test]
    fn items_are_scoped_to_the_data_directory() {
        // The same ID in two data directories is two secrets.
        let a = Keychain::new(temp("a"));
        let b = Keychain::new(temp("b"));
        assert_ne!(a.account("p1"), b.account("p1"));
        assert!(a.account("p1").ends_with("/p1"));
        assert_ne!(a.file("p1"), b.file("p1"));
        assert_eq!(
            a.file("p1").file_name().unwrap().to_string_lossy(),
            hex(&sha256(b"com.polymux.provider/p1"))
        );
    }

    #[test]
    fn unit_tests_never_use_the_keychain() {
        // `new` picks the file backend under test, so no test calls `security`.
        assert!(file_backend());
        assert_eq!(Keychain::new(temp("backend")).backend, Backend::File);
    }

    // Each run gets its own folder, so its targets are unique and deleted below.
    #[cfg(windows)]
    #[test]
    fn credential_manager_round_trips_a_key_and_deletes_it() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = temp(&format!("credential-{nanos}"));
        let mut store = Keychain::with_backend(&dir, Backend::Credential);
        let big = "k".repeat(4000);
        let result = (|| {
            assert!(store.get("p1").is_err());
            store.set("p1", b"secret")?;
            assert_eq!(store.get("p1")?, b"secret");
            assert_eq!(store.get_scoped("p1")?, b"secret");
            // Nothing lands in the folder for a key that fits one credential.
            assert!(!store.file("p1").exists() && !store.spill("p1").exists());
            store.set("p2", big.as_bytes())?;
            assert_eq!(store.get("p2")?, big.as_bytes());
            assert!(store.spill("p2").exists());
            store.delete("p1")?;
            store.delete("p2")?;
            assert!(store.get("p1").is_err() && store.get("p2").is_err());
            assert!(!store.spill("p2").exists());
            Ok::<(), String>(())
        })();
        let _ = store.delete("p1");
        let _ = store.delete("p2");
        std::fs::remove_dir_all(&dir).ok();
        result.unwrap();
    }

    #[test]
    fn the_file_fallback_is_owner_only() {
        let dir = temp("fallback");
        let mut store = Keychain::with_backend(&dir, Backend::File);
        SecretStore::set(&mut store, "p1", b"test-key").unwrap();
        let file = dir.join(hex(&sha256(b"com.polymux.provider/p1")));
        assert_eq!(SecretStore::get(&mut store, "p1").unwrap(), b"test-key");
        assert_eq!(store.get_scoped("p1").unwrap(), b"test-key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        SecretStore::delete(&mut store, "p1").unwrap();
        assert!(SecretStore::get(&mut store, "p1").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A stand-in for `/usr/bin/security` that keeps items in a folder, with a
    /// `fail-add` marker that makes every add fail.
    #[cfg(unix)]
    fn fake_security(root: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(root.join("items")).unwrap();
        let script = root.join("security");
        std::fs::write(
            &script.with_extension("src"),
            format!(
                r#"#!/bin/bash
items="{items}"
name() {{ printf '%s' "$1" | tr '/' '_'; }}
if [ "$1" = "-i" ]; then
  read -r line
  [ -e "{root}/fail-add" ] && exit 1
  eval "set -- $line"
  # add-generic-password -U -s SERVICE -a ACCOUNT -w VALUE
  printf '%s' "$8" > "$items/$(name "$6")"
  exit 0
fi
cmd="$1"; shift
account=""
while [ $# -gt 0 ]; do
  [ "$1" = "-a" ] && account="$2"
  shift
done
file="$items/$(name "$account")"
case "$cmd" in
  find-generic-password) [ -e "$file" ] || exit 44; cat "$file"; echo ;;
  delete-generic-password) [ -e "$file" ] || exit 44; rm "$file" ;;
  *) exit 2 ;;
esac
"#,
                items = root.join("items").display(),
                root = root.display()
            ),
        )
        .unwrap();
        // cp writes the program, so this process never holds it open for writing: a child
        // another test forks meanwhile would inherit that descriptor, and Linux refuses to
        // run a file open for writing (ETXTBSY).
        let copied = std::process::Command::new("/bin/cp")
            .arg(script.with_extension("src"))
            .arg(&script)
            .status();
        assert!(copied.is_ok_and(|status| status.success()), "cp script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    fn item(root: &Path, account: &str) -> PathBuf {
        root.join("items").join(account.replace('/', "_"))
    }

    #[cfg(unix)]
    #[test]
    fn a_legacy_item_moves_to_the_scoped_account_on_first_read() {
        let root = temp("legacy");
        let mut store = Keychain::with_command(root.join("data"), fake_security(&root));
        // An item saved before keys were scoped by data directory.
        std::fs::write(item(&root, "p1"), hex(b"old-key")).unwrap();
        assert_eq!(SecretStore::get(&mut store, "p1").unwrap(), b"old-key");
        assert!(
            !item(&root, "p1").exists(),
            "the legacy item must be deleted"
        );
        let scoped = item(&root, &store.account("p1"));
        assert_eq!(std::fs::read_to_string(&scoped).unwrap(), hex(b"old-key"));
        // The next read comes from the scoped item and does not touch a legacy one.
        assert_eq!(store.get_scoped("p1").unwrap(), b"old-key");
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_read_with_no_item_at_all_fails_without_creating_one() {
        let root = temp("missing");
        let mut store = Keychain::with_command(root.join("data"), fake_security(&root));
        assert!(SecretStore::get(&mut store, "p1").is_err());
        assert!(std::fs::read_dir(root.join("items"))
            .unwrap()
            .next()
            .is_none());
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_legacy_item_that_is_not_hex_is_refused_and_kept() {
        let root = temp("badhex");
        let mut store = Keychain::with_command(root.join("data"), fake_security(&root));
        std::fs::write(item(&root, "p1"), "not hex").unwrap();
        assert!(SecretStore::get(&mut store, "p1").is_err());
        assert!(item(&root, "p1").exists());
        assert!(!item(&root, &store.account("p1")).exists());
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_move_keeps_the_legacy_item() {
        let root = temp("failedmove");
        let mut store = Keychain::with_command(root.join("data"), fake_security(&root));
        std::fs::write(item(&root, "p1"), hex(b"old-key")).unwrap();
        std::fs::write(root.join("fail-add"), "").unwrap();
        assert!(SecretStore::get(&mut store, "p1").is_err());
        assert!(item(&root, "p1").exists(), "the only copy must survive");
        std::fs::remove_file(root.join("fail-add")).unwrap();
        assert_eq!(SecretStore::get(&mut store, "p1").unwrap(), b"old-key");
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_scoped_item_wins_over_a_legacy_one_and_delete_removes_both() {
        let root = temp("delete");
        let mut store = Keychain::with_command(root.join("data"), fake_security(&root));
        SecretStore::set(&mut store, "p1", b"new-key").unwrap();
        std::fs::write(item(&root, "p1"), hex(b"old-key")).unwrap();
        assert_eq!(SecretStore::get(&mut store, "p1").unwrap(), b"new-key");
        assert!(item(&root, "p1").exists(), "a hit does not migrate");
        SecretStore::delete(&mut store, "p1").unwrap();
        assert!(
            !item(&root, "p1").exists(),
            "a deleted key must not return through migrate"
        );
        assert!(SecretStore::get(&mut store, "p1").is_err());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_account_id_that_would_break_the_parser_is_refused() {
        let dir = temp("quoted");
        let mut store = Keychain::with_backend(&dir, Backend::Security);
        assert_eq!(
            SecretStore::set(&mut store, "bad\"id", b"x").err().unwrap(),
            "invalid keychain account"
        );
    }
}
