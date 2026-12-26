//! Secrets in the Windows Credential Manager, one generic credential per target.
//!
//! A credential holds at most 2560 bytes. A larger secret is sealed with DPAPI for the
//! current user and written to a spill file; the credential then holds the random
//! entropy the seal was made with, so a spill file swapped in from elsewhere won't open.
#![cfg(windows)]

use std::{
    ffi::OsStr,
    fs, io,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_NOT_FOUND, FILETIME, LocalFree},
    Security::{
        Credentials::{
            CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
            CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
        },
        Cryptography::{
            BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, CRYPT_INTEGER_BLOB,
            CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    },
};

/// The secret itself follows.
const INLINE: u8 = 0;
/// DPAPI entropy follows; the sealed secret is in the spill file.
const SPILLED: u8 = 1;
const ENTROPY: usize = 32;

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain([0]).collect()
}

/// Saves `value` under `target`, replacing what was there.
pub fn write(target: &str, value: &[u8], spill: &Path) -> io::Result<()> {
    let blob = if value.len() < CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
        let mut blob = Vec::with_capacity(value.len() + 1);
        blob.push(INLINE);
        blob.extend_from_slice(value);
        blob
    } else {
        let mut entropy = [0u8; ENTROPY];
        random(&mut entropy)?;
        let sealed = protect(value, &entropy)?;
        if let Some(parent) = spill.parent() {
            fs::create_dir_all(parent)?;
        }
        let staged = spill.with_extension("staged");
        fs::write(&staged, &sealed)?;
        fs::rename(&staged, spill)?;
        let mut blob = vec![SPILLED];
        blob.extend_from_slice(&entropy);
        blob
    };
    store(target, &blob)?;
    if blob[0] == INLINE {
        remove(spill)?;
    }
    Ok(())
}

/// The secret under `target`, or `None` when there is none.
pub fn read(target: &str, spill: &Path) -> io::Result<Option<Vec<u8>>> {
    let Some(blob) = load(target)? else {
        return Ok(None);
    };
    match blob.split_first() {
        Some((&INLINE, value)) => Ok(Some(value.to_vec())),
        Some((&SPILLED, entropy)) if entropy.len() == ENTROPY => {
            Ok(Some(unprotect(&fs::read(spill)?, entropy)?))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unreadable credential",
        )),
    }
}

/// Removes the secret under `target`; false when there was none.
pub fn delete(target: &str, spill: &Path) -> io::Result<bool> {
    let target = wide(target);
    // SAFETY: the target is NUL-terminated.
    let found = unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0;
    if !found {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
            return Err(error);
        }
    }
    remove(spill)?;
    Ok(found)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn store(target: &str, blob: &[u8]) -> io::Result<()> {
    let mut target = wide(target);
    let mut user = wide("Polymux");
    let credential = CREDENTIALW {
        Flags: 0,
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        Comment: null_mut(),
        LastWritten: FILETIME::default(),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_ptr().cast_mut(),
        // This user on this machine only: a roaming profile never carries it elsewhere.
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: null_mut(),
        TargetAlias: null_mut(),
        UserName: user.as_mut_ptr(),
    };
    // SAFETY: every pointer refers to a live local for the duration of the call.
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn load(target: &str) -> io::Result<Option<Vec<u8>>> {
    let target = wide(target);
    let mut credential: *mut CREDENTIALW = null_mut();
    // SAFETY: the target is NUL-terminated; on success CredReadW allocates `credential`.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            return Ok(None);
        }
        return Err(error);
    }
    // SAFETY: CredReadW succeeded, so the credential and its blob are valid until CredFree.
    let blob = unsafe {
        let blob = std::slice::from_raw_parts(
            (*credential).CredentialBlob,
            (*credential).CredentialBlobSize as usize,
        )
        .to_vec();
        CredFree(credential.cast());
        blob
    };
    Ok(Some(blob))
}

fn random(buffer: &mut [u8]) -> io::Result<()> {
    // SAFETY: the buffer is writable for its stated length.
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(io::Error::other("system randomness unavailable"));
    }
    Ok(())
}

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    }
}

/// Takes ownership of a buffer DPAPI allocated with LocalAlloc.
fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    // SAFETY: DPAPI returned `cbData` bytes at `pbData`, freed here once copied.
    unsafe {
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData.cast());
        bytes
    }
}

fn protect(value: &[u8], entropy: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: the inputs live through the call; DPAPI allocates `out`.
    let sealed = unsafe {
        CryptProtectData(
            &blob(value),
            null(),
            &blob(entropy),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if sealed == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(take(out))
}

fn unprotect(sealed: &[u8], entropy: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: the inputs live through the call; DPAPI allocates `out`.
    let opened = unsafe {
        CryptUnprotectData(
            &blob(sealed),
            null_mut(),
            &blob(entropy),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if opened == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(take(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A target no real install uses, removed when the test ends.
    struct Scratch {
        target: String,
        spill: std::path::PathBuf,
    }

    impl Scratch {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let id = format!("{}-{nanos}-{name}", std::process::id());
            Scratch {
                target: format!("polymux-test/{id}"),
                spill: std::env::temp_dir()
                    .join(format!("polymux-wincred-{id}"))
                    .join("secret.dpapi"),
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = delete(&self.target, &self.spill);
            let _ = fs::remove_dir_all(self.spill.parent().unwrap());
        }
    }

    #[test]
    fn a_small_secret_round_trips_and_is_deleted() {
        let scratch = Scratch::new("small");
        assert_eq!(read(&scratch.target, &scratch.spill).unwrap(), None);
        write(&scratch.target, b"first", &scratch.spill).unwrap();
        write(&scratch.target, b"second", &scratch.spill).unwrap();
        assert_eq!(
            read(&scratch.target, &scratch.spill).unwrap().as_deref(),
            Some(&b"second"[..])
        );
        assert!(!scratch.spill.exists());
        assert!(delete(&scratch.target, &scratch.spill).unwrap());
        assert_eq!(read(&scratch.target, &scratch.spill).unwrap(), None);
        assert!(!delete(&scratch.target, &scratch.spill).unwrap());
    }

    #[test]
    fn a_large_secret_spills_sealed_and_a_swapped_file_does_not_open() {
        let scratch = Scratch::new("large");
        let other = Scratch::new("other");
        let value: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        write(&scratch.target, &value, &scratch.spill).unwrap();
        assert!(scratch.spill.exists());
        assert!(
            !fs::read(&scratch.spill)
                .unwrap()
                .windows(64)
                .any(|chunk| value.windows(64).next() == Some(chunk))
        );
        assert_eq!(
            read(&scratch.target, &scratch.spill).unwrap(),
            Some(value.clone())
        );
        // A spill sealed for another credential carries the wrong entropy.
        write(&other.target, &value, &other.spill).unwrap();
        fs::copy(&other.spill, &scratch.spill).unwrap();
        assert!(read(&scratch.target, &scratch.spill).is_err());
        // Going back under the limit drops the spill file.
        write(&scratch.target, b"short", &scratch.spill).unwrap();
        assert!(!scratch.spill.exists());
        assert!(delete(&scratch.target, &scratch.spill).unwrap());
    }
}
