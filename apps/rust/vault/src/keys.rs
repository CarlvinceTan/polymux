use crate::Error;
use ring::digest;
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

/// Holds the vault password.
pub trait Keys: Send {
    fn load(&self) -> Result<Vec<u8>, Error>;
    fn save(&self, key: &[u8]) -> Result<(), Error>;
    fn protection(&self) -> &'static str;
}

/// Go's owner-only password file, used off macOS and by disposable tests.
pub struct FileKeys {
    pub dir: PathBuf,
    pub protection: &'static str,
}

impl Keys for FileKeys {
    fn load(&self) -> Result<Vec<u8>, Error> {
        let file = self.dir.join("password");
        let info = fs::symlink_metadata(&file).map_err(|_| Error::Unavailable)?;
        if !info.is_file() {
            return Err(Error::Unavailable);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if info.permissions().mode() & 0o077 != 0 {
                return Err(Error::Unavailable);
            }
        }
        fs::read(file).map_err(|_| Error::Unavailable)
    }

    fn save(&self, key: &[u8]) -> Result<(), Error> {
        if key.is_empty() || key.len() > 1024 {
            return Err(Error::Unavailable);
        }
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            builder.mode(0o700);
            options.mode(0o600);
        }
        builder.create(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        }
        let temporary = self.dir.join(format!(".password-{}", uuid::Uuid::new_v4()));
        let written = options
            .open(&temporary)
            .and_then(|mut file| file.write_all(key).and_then(|()| file.sync_all()))
            .and_then(|()| fs::rename(&temporary, self.dir.join("password")));
        let _ = fs::remove_file(&temporary);
        Ok(written?)
    }

    fn protection(&self) -> &'static str {
        self.protection
    }
}

/// The Windows Credential Manager item, one per vault folder, named like the Keychain's.
pub struct WinKeys {
    pub dir: PathBuf,
}

impl WinKeys {
    pub fn target(&self) -> String {
        format!("{SERVICE}/{}", account(&self.dir))
    }
}

#[cfg(windows)]
impl Keys for WinKeys {
    fn load(&self) -> Result<Vec<u8>, Error> {
        match polymux_wincred::read(&self.target(), &self.dir.join("password.dpapi")) {
            Ok(Some(key)) if !key.is_empty() => Ok(key),
            _ => Err(Error::Unavailable),
        }
    }

    fn save(&self, key: &[u8]) -> Result<(), Error> {
        if key.is_empty() || key.len() > 1024 {
            return Err(Error::Unavailable);
        }
        polymux_wincred::write(&self.target(), key, &self.dir.join("password.dpapi"))
            .map_err(|_| Error::Unavailable)
    }

    fn protection(&self) -> &'static str {
        "credential manager"
    }
}

/// Credential Manager exists only on Windows; elsewhere the store refuses every call.
#[cfg(not(windows))]
impl Keys for WinKeys {
    fn load(&self) -> Result<Vec<u8>, Error> {
        Err(Error::Unavailable)
    }

    fn save(&self, _key: &[u8]) -> Result<(), Error> {
        Err(Error::Unavailable)
    }

    fn protection(&self) -> &'static str {
        "credential manager"
    }
}

/// Go's login Keychain item, one per vault folder.
pub struct MacKeys {
    pub dir: PathBuf,
    /// A keychain file to use instead of the login keychain; tests point it at a
    /// throwaway one so the real Keychain is never read or written.
    pub keychain: Option<PathBuf>,
}

impl MacKeys {
    fn account(&self) -> String {
        account(&self.dir)
    }
}

/// The vault folder's item account: a hash of its absolute path, so two profiles
/// never share a password.
fn account(dir: &std::path::Path) -> String {
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    // filepath.Abs also cleans the path: "." and ".." are resolved lexically.
    let mut clean = PathBuf::new();
    for part in dir.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                clean.pop();
            }
            part => clean.push(part),
        }
    }
    let sum = digest::digest(&digest::SHA256, clean.as_os_str().as_encoded_bytes());
    let hex: String = sum.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("{hex}/password")
}

const SERVICE: &str = "com.polymux.vault";

/// Whether POLYMUX_KEYCHAIN_BACKEND=file keeps the password out of the Keychain
/// (Go reads the same variable).
pub fn file_backend() -> bool {
    cfg!(test) || std::env::var_os("POLYMUX_KEYCHAIN_BACKEND").is_some_and(|value| value == "file")
}

/// The Keychain tool; POLYMUX_SECURITY_BIN replaces it only with the file backend.
fn security_bin() -> PathBuf {
    match std::env::var_os("POLYMUX_SECURITY_BIN") {
        Some(bin) if !bin.is_empty() && file_backend() => bin.into(),
        _ => PathBuf::from("/usr/bin/security"),
    }
}

fn security(input: &str, args: &[&str]) -> Result<Vec<u8>, Error> {
    let mut child = Command::new(security_bin())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Error::Unavailable)?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input.as_bytes())
            .map_err(|_| Error::Unavailable)?;
    }
    for _ in 0..1000 {
        if child.try_wait().map_err(|_| Error::Unavailable)?.is_some() {
            let output = child.wait_with_output().map_err(|_| Error::Unavailable)?;
            return if output.status.success() {
                Ok(output.stdout)
            } else {
                Err(Error::Unavailable)
            };
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(Error::Unavailable)
}

impl Keys for MacKeys {
    fn load(&self) -> Result<Vec<u8>, Error> {
        let account = self.account();
        let mut args = vec!["find-generic-password", "-s", SERVICE, "-a", &account, "-w"];
        let keychain = self.keychain.as_deref().map(|path| path.to_string_lossy());
        if let Some(keychain) = &keychain {
            args.push(keychain);
        }
        let data = security("", &args)?;
        let text = String::from_utf8(data).map_err(|_| Error::Unavailable)?;
        let text = text.trim().as_bytes();
        if text.len() % 2 != 0 {
            return Err(Error::Unavailable);
        }
        text.chunks(2)
            .map(|pair| {
                std::str::from_utf8(pair)
                    .ok()
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                    .ok_or(Error::Unavailable)
            })
            .collect()
    }

    fn save(&self, key: &[u8]) -> Result<(), Error> {
        if key.is_empty() || key.len() > 1024 {
            return Err(Error::Unavailable);
        }
        // The interactive protocol keeps the key out of argv and process listings.
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        let keychain = self
            .keychain
            .as_deref()
            .map(|path| format!(" {}", path.display()))
            .unwrap_or_default();
        let input = format!(
            "add-generic-password -U -s {SERVICE} -a {} -w {hex}{keychain}\n",
            self.account()
        );
        security(&input, &["-i"]).map(drop)
    }

    fn protection(&self) -> &'static str {
        "keychain"
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// A keychain file of its own, deleted afterwards; the login keychain is never named.
    struct Throwaway(PathBuf);

    impl Throwaway {
        fn new() -> Self {
            let file = std::env::temp_dir().join(format!(
                "polymux-vault-{}.keychain-db",
                uuid::Uuid::new_v4()
            ));
            let run = |args: &[&str]| {
                let ok = Command::new("/usr/bin/security")
                    .args(args)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success());
                assert!(ok, "security {args:?}");
            };
            let path = file.to_string_lossy().into_owned();
            run(&["create-keychain", "-p", "test", &path]);
            // No auto-lock, so a slow test never meets an unlock prompt.
            run(&["set-keychain-settings", &path]);
            run(&["unlock-keychain", "-p", "test", &path]);
            Self(file)
        }
    }

    impl Drop for Throwaway {
        fn drop(&mut self) {
            let _ = Command::new("/usr/bin/security")
                .args(["delete-keychain"])
                .arg(&self.0)
                .stderr(Stdio::null())
                .status();
            let _ = fs::remove_file(&self.0);
        }
    }

    #[test]
    fn keychain_round_trips_the_password_per_vault_folder() {
        let keychain = Throwaway::new();
        let make = |dir: &str| MacKeys {
            dir: PathBuf::from(dir),
            keychain: Some(keychain.0.clone()),
        };
        let (one, two) = (
            make("/tmp/polymux-vault-one"),
            make("/tmp/polymux-vault-two"),
        );
        assert!(one.load().is_err(), "nothing is saved yet");
        one.save(b"0123456789abcdef").expect("save");
        assert_eq!(one.load().expect("load"), b"0123456789abcdef");
        assert!(two.load().is_err(), "another folder has its own item");
        // -U replaces the item instead of failing on the existing one.
        one.save(b"fedcba9876543210").expect("replace");
        assert_eq!(one.load().expect("reload"), b"fedcba9876543210");
        assert_eq!(one.protection(), "keychain");
        assert!(one.save(b"").is_err() && one.save(&[1; 1025]).is_err());
    }

    #[test]
    fn account_is_the_digest_of_the_absolute_folder() {
        let keys = MacKeys {
            dir: PathBuf::from("/a/b/../c/"),
            keychain: None,
        };
        // The same value Go's TestVaultKeychainAccountCleansTheFolder pins.
        assert_eq!(
            keys.account(),
            "61f97427d95425dfafd2e5b80dbaf785eb07c5d1f8c31ad3d1ecb613ceec46f2/password"
        );
    }

    // A fresh folder gives a target no install uses; it is deleted before asserting.
    #[cfg(windows)]
    #[test]
    fn credential_manager_keeps_the_vault_password() {
        let dir = std::env::temp_dir().join(format!("polymux-vault-{}", uuid::Uuid::new_v4()));
        let keys = WinKeys { dir: dir.clone() };
        let before = keys.load();
        let saved = keys.save(b"password").and_then(|()| keys.load());
        let spill = dir.join("password.dpapi");
        let removed = polymux_wincred::delete(&keys.target(), &spill).unwrap();
        let after = keys.load();
        std::fs::remove_dir_all(&dir).ok();
        assert!(before.is_err());
        assert_eq!(saved.unwrap(), b"password");
        assert!(removed);
        assert!(after.is_err());
        assert_eq!(keys.protection(), "credential manager");
    }
}
