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

/// Extracts a zip, tar.gz or tar.bz2 archive into `dir`, or keeps a bare
/// executable as is.
fn unpack(path: &Path, url: &str, dir: &Path) -> Result<(), String> {
    let name = url.rsplit('/').next().unwrap_or_default().to_lowercase();
    let mut file = fs::File::open(path).map_err(|err| err.to_string())?;
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        return untar(flate2::read::GzDecoder::new(file), dir);
    }
    if name.ends_with(".zip") {
        return unzip(file, dir);
    }
    if name.ends_with(".tar.bz2") {
        return untar(bzip2_rs::DecoderReader::new(file), dir);
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(|err| err.to_string())?;
    extract(dir, &name, 0o755, &data)
}

fn unzip(file: fs::File, dir: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(file).map_err(|err| err.to_string())?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|err| err.to_string())?;
        let name = entry.name().map_err(|err| err.to_string())?.into_owned();
        let mode = entry
            .unix_mode()
            .unwrap_or(if entry.is_dir() { 0o755 } else { 0o644 });
        let mut data = Vec::new();
        if !entry.is_dir() {
            entry
                .read_to_end(&mut data)
                .map_err(|err| err.to_string())?;
        }
        extract(dir, &name, mode, &data)?;
    }
    Ok(())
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

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("polymux-acp-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unpacks_a_tar_bz2_archive() {
        let hex = "425a6839314159265359a8d4c6e90000e97ff1feb843807801ffe23b66fffcffffffc0000408488e000000800840021c0000e1a1934d0d323434c8c8323234320313464d0064c8c431c343269a1a64686991906464686406268c9a00c991886386864d3434c8d0d32320c8c8d0c80c4d193401932310c1528a31098808f5353d4f3489b283d4f2462320f46a1b4c53d353d1a9e93cd538189ca9ee4f9be17a8d0aecfd1f26ed563c494ec781529d4d36abb4a86651278d46a3616af20d7524554921caccab65413cbabbd2b79ac275a551309443128fb944c66142ab953bd4f1a97de174f6b8387e16a4f2a89e83509b8944a2654e4593cc99a9b54d45fc8e86571be36ad7e1477e17d7a3b1370f227bdfb3ef97e94f4d7c332c27a98dbf78269a7e49426bfb79f979ba2d4c2984954c699ef271b22550dc942c4a381b75c0b389c5bf6256f30f91e0fa5812d5cced392dc6b2b7adbda9562597e9e876356e4c0975b25d913031a7b17add2a552ea26360b26162614a552a972f296297d737535dc8f6bfa36dc6e8683dc7b1d0e6731b2c4cf2ae1e9e774a8f93a575cb162f6052fb12a6751381998faa9ce9e64b92a9ea4d73a96ddff7dbb15bff16f263264eb652c7232ba928e251b4e1b130a77276ced5c9d6d29ddbee64dcb74b69f3931a682e654ef4fe13de9bce9646a2564b92a954acc995302614b53c49fc9bcf5afa6b18954b933eea67962664db6030189dc9b099d3d6ee4dc66606b9a0d63486828d0a07fe2ee48a70a12151a98dd2";
        let bytes: Vec<u8> = (0..hex.len() / 2)
            .map(|at| u8::from_str_radix(&hex[at * 2..at * 2 + 2], 16).unwrap())
            .collect();
        let dir = scratch("bz2");
        let archive = dir.join("agent.tar.bz2");
        fs::write(&archive, bytes).unwrap();
        let target = dir.join("out");
        unpack(&archive, "https://example.com/agent.tar.bz2", &target).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("bin/agent")).unwrap(),
            "#!/bin/sh\necho hi\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unpacks_a_zip_archive_and_refuses_one_that_leaves_its_folder() {
        use std::io::Write;
        let dir = scratch("zip");
        for (name, ok) in [("bin/agent", true), ("../escape", false)] {
            let archive = dir.join("agent.zip");
            let mut writer = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
            let options = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
            writer.start_file(name, options).unwrap();
            writer.write_all(b"run\n").unwrap();
            writer.finish().unwrap();
            let target = dir.join("out");
            let result = unpack(&archive, "https://example.com/agent.zip", &target);
            assert_eq!(result.is_ok(), ok, "{name}: {result:?}");
            if ok {
                use std::os::unix::fs::PermissionsExt;
                let meta = fs::metadata(target.join("bin/agent")).unwrap();
                assert_eq!(meta.permissions().mode() & 0o111, 0o111);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
