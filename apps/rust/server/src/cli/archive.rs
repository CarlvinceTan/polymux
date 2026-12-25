// Ports apps/server/internal/archive: a gzip'd tar of a data folder, and the safe restore.
use super::{fail, path_error};
use crate::sys::{DirBuilderExt, OpenOptionsExt};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

type Result<T> = super::Result<T>;

/// The path Go's EvalSymlinks names when it fails: the part that exists, with its
/// symlinks resolved (macOS's /var is /private/var), then the unresolved rest.
pub(super) fn resolved_prefix(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut head = path;
    loop {
        if let Ok(real) = crate::sys::canonicalize(head) {
            return rest.iter().rev().fold(real, |base, name| base.join(name));
        }
        match (head.parent(), head.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                head = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Packs `root` into `out`, in the lexical order Go's WalkDir uses.
pub(super) fn write(out: &mut dyn Write, root: &Path) -> Result<()> {
    let root = crate::sys::canonicalize(root).map_err(|err| {
        fail(format!(
            "data directory is unavailable: {}",
            path_error("lstat", &resolved_prefix(root), &err)
        ))
    })?;
    let mut archive = tar::Builder::new(GzEncoder::new(out, Compression::default()));
    walk(&mut archive, &root, &root)?;
    archive.into_inner()?.finish()?;
    Ok(())
}

fn walk(
    archive: &mut tar::Builder<GzEncoder<&mut dyn Write>>,
    root: &Path,
    dir: &Path,
) -> Result<()> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        names.push(entry?.file_name());
    }
    names.sort();
    for name in names {
        let path = dir.join(&name);
        let relative = path.strip_prefix(root).expect("entry is under the root");
        let info = fs::symlink_metadata(&path)?;
        let kind = info.file_type();
        let mut header = tar::Header::new_gnu();
        describe(&mut header, &info);
        header.set_size(0);
        if kind.is_dir() {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_cksum();
            archive.append_data(&mut header, relative, io::empty())?;
            walk(archive, root, &path)?;
            continue;
        }
        // Windows links need privileges a normal user lacks, so a backup made there
        // could not be restored there; refuse it rather than copy the target.
        #[cfg(windows)]
        if kind.is_symlink() {
            return Err(fail(format!(
                "{} is a link, which export does not support on Windows",
                relative.display()
            )));
        }
        if kind.is_symlink() {
            // A link out of the folder would make the whole backup unrestorable.
            if !link_inside(root, relative) {
                eprintln!(
                    "Skipping {}: it links outside the data directory.",
                    relative.display()
                );
                continue;
            }
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_link_name(fs::read_link(&path)?)?;
            header.set_cksum();
            archive.append_data(&mut header, relative, io::empty())?;
            continue;
        }
        if !kind.is_file() {
            // Sockets, pipes and devices belong to a running process.
            continue;
        }
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(info.len());
        header.set_cksum();
        archive.append_data(&mut header, relative, File::open(&path)?)?;
    }
    Ok(())
}

/// Restores a stream from `write` into `root`, refusing anything that would leave it.
pub(super) fn read(input: impl Read, root: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(GzDecoder::new(input));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)?;
    let mut links = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let header = entry.header().clone();
        let name = String::from_utf8_lossy(&header.path_bytes()).into_owned();
        let clean = safe_path(&name)?;
        let kind = header.entry_type();
        if kind.is_dir() {
            create_dir(&root.join(&clean))?;
        } else if kind.is_symlink() {
            create_dir(parent(&root.join(&clean)))?;
            let target = header
                .link_name()?
                .ok_or_else(|| fail(format!("unsupported archive entry {name:?}")))?
                .into_owned();
            links.push((clean, target));
        } else if kind.is_file() {
            create_dir(parent(&root.join(&clean)))?;
            let path = root.join(&clean);
            clear_file(&path)?;
            // Files stay private to the owner; only the execute bit carries over.
            let perm = 0o600 | header.mode().unwrap_or(0o600) & 0o100;
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(perm)
                .open(&path)?;
            io::copy(&mut entry, &mut file)?;
            file.flush()?;
        } else {
            return Err(fail(format!("unsupported archive entry {name:?}")));
        }
    }
    restore_links(root, &links)
}

/// Owner, group, mode and time, as Go's tar.FileInfoHeader fills them.
#[cfg(unix)]
fn describe(header: &mut tar::Header, info: &fs::Metadata) {
    use std::os::unix::fs::MetadataExt;
    header.set_mode(info.mode() & 0o7777);
    header.set_mtime(info.mtime().max(0) as u64);
    header.set_uid(info.uid() as u64);
    header.set_gid(info.gid() as u64);
    header
        .set_username(&cut(user_name(info.uid())))
        .expect("a truncated user name fits the header");
    header
        .set_groupname(&cut(group_name(info.gid())))
        .expect("a truncated group name fits the header");
}

/// Windows has no uid or gid; Go reports 0777 folders and 0666 files, 0444 if read-only.
#[cfg(windows)]
fn describe(header: &mut tar::Header, info: &fs::Metadata) {
    let mode = if info.is_dir() {
        0o777
    } else if info.permissions().readonly() {
        0o444
    } else {
        0o666
    };
    header.set_mode(mode);
    let mtime = info
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_secs());
    header.set_mtime(mtime);
    header.set_uid(0);
    header.set_gid(0);
}

/// Runs after every other entry, so no entry can write through a link.
#[cfg(windows)]
fn restore_links(_root: &Path, links: &[(PathBuf, PathBuf)]) -> Result<()> {
    match links.first() {
        Some((name, _)) => Err(fail(format!(
            "archive link {name:?} is not supported on Windows"
        ))),
        None => Ok(()),
    }
}

/// Runs after every other entry, so no entry can write through a link.
#[cfg(unix)]
fn restore_links(root: &Path, links: &[(PathBuf, PathBuf)]) -> Result<()> {
    let mut placed = 0;
    for (name, target) in links {
        let path = root.join(name);
        if let Err(err) = clear_file(&path).and_then(|()| std::os::unix::fs::symlink(target, &path))
        {
            drop_links(root, &links[..placed]);
            return Err(err.into());
        }
        placed += 1;
    }
    // Checked once all exist: a link can leave the root through another link.
    if let Some((name, _)) = links.iter().find(|(name, _)| !link_inside(root, name)) {
        let err = fail(format!("unsafe archive link {name:?}"));
        drop_links(root, links);
        return Err(err);
    }
    Ok(())
}

#[cfg(unix)]
fn drop_links(root: &Path, links: &[(PathBuf, PathBuf)]) {
    for (name, _) in links {
        let _ = clear_file(&root.join(name));
    }
}

/// Reports whether the link at `name` stays in `root`, including through other links.
fn link_inside(root: &Path, name: &Path) -> bool {
    let Ok(target) = fs::read_link(root.join(name)) else {
        return false;
    };
    let joined = name.parent().unwrap_or(Path::new("")).join(&target);
    if target.is_absolute() || !is_local(&joined) {
        return false;
    }
    match fs::metadata(root.join(name)) {
        Ok(_) => true,
        Err(err) => err.kind() == io::ErrorKind::NotFound,
    }
}

/// Rejects a member name that is absolute or climbs out of the folder.
fn safe_path(name: &str) -> Result<PathBuf> {
    let clean = PathBuf::from(name);
    if clean == Path::new(".") || !is_local(&clean) {
        return Err(fail(format!("unsafe archive path {name:?}")));
    }
    Ok(clean)
}

/// Go's filepath.IsLocal: a relative path that never leaves its base.
fn is_local(path: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }
    let mut depth = 0i32;
    for part in path.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    depth > 0
}

/// Trims a name to the 32 bytes a tar header holds.
#[cfg(unix)]
fn cut(name: String) -> String {
    if name.len() <= 32 {
        return name;
    }
    let mut end = 32;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

/// The user name for an ID, as Go's tar header carries it.
#[cfg(unix)]
fn user_name(id: u32) -> String {
    let mut buffer = vec![0u8; 1024];
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let code = unsafe {
        libc::getpwuid_r(
            id,
            entry.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        )
    };
    if code != 0 || found.is_null() {
        return String::new();
    }
    let name = unsafe { entry.assume_init() }.pw_name;
    if name.is_null() {
        return String::new();
    }
    unsafe { std::ffi::CStr::from_ptr(name) }
        .to_str()
        .map_or_else(|_| String::new(), str::to_owned)
}

/// The group name for an ID.
#[cfg(unix)]
fn group_name(id: u32) -> String {
    let mut buffer = vec![0u8; 1024];
    let mut entry = std::mem::MaybeUninit::<libc::group>::uninit();
    let mut found = std::ptr::null_mut();
    let code = unsafe {
        libc::getgrgid_r(
            id,
            entry.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        )
    };
    if code != 0 || found.is_null() {
        return String::new();
    }
    let name = unsafe { entry.assume_init() }.gr_name;
    if name.is_null() {
        return String::new();
    }
    unsafe { std::ffi::CStr::from_ptr(name) }
        .to_str()
        .map_or_else(|_| String::new(), str::to_owned)
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("/"))
}

fn create_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn clear_file(path: &Path) -> io::Result<()> {
    let info = match fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if info.is_dir() {
        return Err(io::Error::other(format!(
            "archive entry {:?} replaces a directory",
            path.display()
        )));
    }
    fs::remove_file(path)
}
