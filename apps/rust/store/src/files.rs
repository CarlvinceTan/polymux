use std::{fs, io, path::Path};

const MERGE_FOLDERS: &[&str] = &[
    "agents",
    "attachments",
    "drafts",
    "groups",
    "media-jobs",
    "memory",
    "provider-keys",
    "skills",
    "worktrees",
];

pub fn merge_folders() -> &'static [&'static str] {
    MERGE_FOLDERS
}

/// Moves entries from a prepared, trusted incoming data directory.
/// A failure retains the moves already completed.
pub fn adopt_merge_folders(source: &Path, destination: &Path) -> io::Result<()> {
    for name in MERGE_FOLDERS {
        let incoming = source.join(name);
        let target = destination.join(name);
        let entries = match fs::read_dir(&incoming) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut entries = entries
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort_unstable();
        // Go's MkdirAll reports ENOTDIR for an existing non-directory.
        if fs::metadata(&target).is_ok_and(|entry| !entry.is_dir()) {
            #[cfg(unix)]
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
            #[cfg(not(unix))]
            return Err(io::ErrorKind::NotADirectory.into());
        }
        private_dir(&target)?;
        for entry in entries {
            let path = target.join(&entry);
            if fs::symlink_metadata(&path).is_ok() {
                continue;
            }
            fs::rename(incoming.join(entry), path)?;
        }
    }
    Ok(())
}

pub(crate) fn private_dir(directory: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)
}
