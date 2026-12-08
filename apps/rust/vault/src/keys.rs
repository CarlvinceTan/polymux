use crate::Error;
use ring::digest;
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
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
        if !info.is_file() || info.permissions().mode() & 0o077 != 0 {
            return Err(Error::Unavailable);
        }
        fs::read(file).map_err(|_| Error::Unavailable)
    }

    fn save(&self, key: &[u8]) -> Result<(), Error> {
        if key.is_empty() || key.len() > 1024 {
            return Err(Error::Unavailable);
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        let temporary = self.dir.join(format!(".password-{}", uuid::Uuid::new_v4()));
        let written = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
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

/// Go's login Keychain item, one per vault folder.
pub struct MacKeys {
    pub dir: PathBuf,
}

impl MacKeys {
    fn account(&self) -> String {
        let dir = std::path::absolute(&self.dir).unwrap_or_else(|_| self.dir.clone());
        // filepath.Abs also cleans the path.
        let clean: PathBuf = Path::components(&dir).collect();
        let sum = digest::digest(&digest::SHA256, clean.as_os_str().as_encoded_bytes());
        let hex: String = sum.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        format!("{hex}/password")
    }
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
        let data = security(
            "",
            &["find-generic-password", "-s", SERVICE, "-a", &account, "-w"],
        )?;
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
        let input = format!(
            "add-generic-password -U -s {SERVICE} -a {} -w {hex}\n",
            self.account()
        );
        security(&input, &["-i"]).map(drop)
    }

    fn protection(&self) -> &'static str {
        "keychain"
    }
}
