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
const TIMEOUT: Duration = Duration::from_secs(10);

/// Where secrets go: the Keychain on macOS, an owner-only file elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Security,
    File,
}

pub struct Keychain {
    dir: PathBuf,
    backend: Backend,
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
        } else {
            Backend::File
        };
        Keychain {
            dir: dir.into(),
            backend,
        }
    }

    /// A keychain that uses one backend whatever the host offers, for tests.
    pub fn with_backend(dir: impl Into<PathBuf>, backend: Backend) -> Self {
        Keychain {
            dir: dir.into(),
            backend,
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
        std::fs::read(self.file(id)).map_err(|_| FAILED.to_owned())
    }

    fn security(&self, input: &str, args: &[&str]) -> Result<String, String> {
        let mut child = Command::new(security_bin())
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
