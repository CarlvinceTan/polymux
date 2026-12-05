//! Go's `install.go`: downloads a registry agent's archive for this machine,
//! checks its hash and unpacks it once per version.
use super::registry::{Agent, Binary};
use ring::digest::{Context, SHA256};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// Bounds an agent download.
const MAX_ARCHIVE: u64 = 1 << 30;

/// One archive unpacks at a time, so two turns wanting the same agent agree.
static INSTALL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Installs a registry agent's archive under `dir` and returns its command.
/// Archives the registry publishes without a hash are refused.
pub(super) async fn install(dir: &Path, agent: &Agent, binary: &Binary) -> Result<PathBuf, String> {
    if binary.sha256.is_empty() {
        return Err(format!(
            "acp: {} has no checksum in the registry; install it on the server first",
            agent.name
        ));
    }
    let _guard = INSTALL.lock().await;
    let root = dir.join("agents").join(&agent.id).join(&agent.version);
    let command = within(&root, &binary.cmd)?;
    if command.exists() {
        return Ok(command);
    }
    let parent = root
        .parent()
        .ok_or("no folder for the agent".to_owned())?
        .to_path_buf();
    fs::create_dir_all(&parent).map_err(|err| err.to_string())?;
    let archive = parent.join(format!("download-{}", std::process::id()));
    let result = unpack_archive(&archive, &parent, &root, agent, binary).await;
    let _ = fs::remove_file(&archive);
    result?;
    Ok(command)
}

async fn unpack_archive(
    archive: &Path,
    parent: &Path,
    root: &Path,
    agent: &Agent,
    binary: &Binary,
) -> Result<(), String> {
    download(&binary.archive, &binary.sha256, archive)
        .await
        .map_err(|err| format!("acp: download {}: {err}", agent.name))?;
    let staging = parent.join(format!("unpack-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|err| err.to_string())?;
    let staged = (|| {
        unpack(archive, &binary.archive, &staging)?;
        let staged = within(&staging, &binary.cmd)?;
        if !staged.exists() {
            return Err(format!("{}'s archive has no {}", agent.name, binary.cmd));
        }
        // Archives made without Unix modes lose the executable bit.
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        fs::rename(&staging, root).map_err(|err| err.to_string())
    })();
    if staged.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    staged.map_err(|err| format!("acp: unpack {}: {err}", agent.name))
}

/// Fetches `url` into `path`, checking the archive hash as it streams.
async fn download(url: &str, sum: &str, path: &Path) -> Result<(), String> {
    let mut response = super::http_get(url).await?;
    let mut context = Context::new(&SHA256);
    let mut file = fs::File::create(path).map_err(|err| err.to_string())?;
    let mut total: u64 = 0;
    while let Some(chunk) = response.chunk().await.map_err(|err| err.to_string())? {
        total += chunk.len() as u64;
        if total > MAX_ARCHIVE {
            return Err("archive too large".to_owned());
        }
        context.update(&chunk);
        file.write_all(&chunk).map_err(|err| err.to_string())?;
    }
    file.flush().map_err(|err| err.to_string())?;
    let digest: String = context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if digest != sum.to_lowercase() {
        return Err("checksum mismatch".to_owned());
    }
    Ok(())
}

/// Extracts a tar.gz archive into `dir`, or keeps a bare executable as is. Go
/// also unpacks zip and tar.bz2; this server refuses those.
fn unpack(path: &Path, url: &str, dir: &Path) -> Result<(), String> {
    let name = url.rsplit('/').next().unwrap_or_default().to_lowercase();
    let mut file = fs::File::open(path).map_err(|err| err.to_string())?;
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        return untar(flate2::read::GzDecoder::new(file), dir);
    }
    if name.ends_with(".zip") || name.ends_with(".tar.bz2") {
        return Err(format!("this server cannot open {name}"));
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(|err| err.to_string())?;
    extract(dir, &name, 0o755, &data)
}

fn untar(stream: impl Read, dir: &Path) -> Result<(), String> {
    let mut archive = tar::Archive::new(stream);
    let entries = archive.entries().map_err(|err| err.to_string())?;
    for entry in entries {
        let mut entry = entry.map_err(|err| err.to_string())?;
        let kind = entry.header().entry_type();
        if !kind.is_file() && !kind.is_dir() {
            continue;
        }
        let mode = entry.header().mode().unwrap_or(0o644);
        let name = entry
            .path()
            .map_err(|err| err.to_string())?
            .to_string_lossy()
            .into_owned();
        let mut data = Vec::new();
        if kind.is_file() {
            entry
                .read_to_end(&mut data)
                .map_err(|err| err.to_string())?;
        }
        extract(dir, &name, mode, &data)?;
    }
    Ok(())
}

/// Writes one archive entry, refusing paths that leave `dir`.
fn extract(dir: &Path, name: &str, mode: u32, data: &[u8]) -> Result<(), String> {
    let path = within(dir, name)?;
    if name.ends_with('/') {
        return fs::create_dir_all(&path).map_err(|err| err.to_string());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode((mode & 0o777) | 0o600)
        .open(&path)
        .map_err(|err| err.to_string())?;
    file.write_all(data).map_err(|err| err.to_string())?;
    Ok(())
}

/// Resolves an archive entry inside `dir`, as Go's filepath.Join does: the
/// path is cleaned, and an entry that climbs out of the folder is refused.
fn within(dir: &Path, name: &str) -> Result<PathBuf, String> {
    let mut path = dir.to_path_buf();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                path.pop();
                if !path.starts_with(dir) {
                    return Err(format!("archive path {name:?} leaves its folder"));
                }
            }
            part => path.push(part),
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_paths_outside_its_folder() {
        let dir = std::env::temp_dir().join(format!("polymux-acp-install-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(within(&dir, "../escape").is_err());
        assert!(within(&dir, "bin/agent").is_ok());
        // Nothing may be written through a traversal entry.
        assert!(extract(&dir, "../escape", 0o644, b"x").is_err());
        assert!(!dir.join("..").join("escape").exists());
        // An absolute name stays inside the folder, as Go's filepath.Join keeps it.
        assert_eq!(within(&dir, "/absolute").unwrap(), dir.join("absolute"));
        let _ = fs::remove_dir_all(&dir);
    }
}
