//! What differs between Unix and Windows, behind one set of names. Unix calls
//! go straight to the system as before; Windows equivalents live in `windows.rs`.
//!
//! Windows has no Unix modes: files and folders stay private through the user
//! profile's default permissions, so the `mode` setters do nothing there.

use std::{
    ffi::CStr,
    fs::File,
    io,
    path::{Path, PathBuf},
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(unix)]
pub(crate) use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

/// `openat` flags. On Windows the same names select the matching `NtCreateFile` options.
#[cfg(unix)]
pub(crate) use libc::{
    ELOOP, ENOTDIR, ENOTEMPTY, O_CLOEXEC, O_CREAT, O_DIRECTORY, O_EXCL, O_NOFOLLOW, O_NONBLOCK,
    O_RDONLY, O_RDWR, O_WRONLY,
};

/// Opens `path` with extra `O_*` flags; on Windows `O_NOFOLLOW` refuses any reparse
/// point and `O_DIRECTORY` anything but a folder.
#[cfg(unix)]
pub(crate) fn open(
    options: &mut std::fs::OpenOptions,
    path: impl AsRef<Path>,
    flags: i32,
) -> io::Result<File> {
    options.custom_flags(flags).open(path)
}

/// `openat` relative to a pinned directory.
#[cfg(unix)]
pub(crate) fn open_at(dir: &File, name: &CStr, flags: i32, mode: u32) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: dir and name live through openat, which transfers its successful fd.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, mode as libc::c_uint) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
pub(crate) fn mkdir_at(dir: &File, name: &CStr, mode: u32) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: dir is pinned and name is a single NUL-terminated component.
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode as libc::mode_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Renames within one pinned directory, replacing `to`.
#[cfg(unix)]
pub(crate) fn rename_at(dir: &File, from: &CStr, to: &CStr) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = dir.as_raw_fd();
    // SAFETY: both names and the pinned directory fd remain live through renameat.
    if unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Adds a second name within one pinned directory; it never replaces a file.
#[cfg(unix)]
pub(crate) fn link_at(dir: &File, from: &CStr, to: &CStr) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = dir.as_raw_fd();
    // SAFETY: both names and the directory fd live through linkat.
    if unsafe { libc::linkat(fd, from.as_ptr(), fd, to.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn unlink_at(dir: &File, name: &CStr) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the pinned fd and NUL-terminated name remain valid through unlinkat.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Flushes a directory's entries to disk.
#[cfg(unix)]
pub(crate) fn sync_dir(path: impl AsRef<Path>) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// The (device, inode) pair that names a file, read from an open handle.
#[cfg(unix)]
pub(crate) fn file_id(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    Ok((info.dev(), info.ino()))
}

/// The (device, inode) pair of what a path resolves to, following links.
#[cfg(unix)]
pub(crate) fn target_id(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let info = path.metadata()?;
    Ok((info.dev(), info.ino()))
}

/// Flushes an open directory's entries to disk.
#[cfg(unix)]
pub(crate) fn sync_folder(dir: &File) -> io::Result<()> {
    dir.sync_all()
}

/// The (device, inode) pair of a path itself, never what a link points to.
#[cfg(unix)]
pub(crate) fn path_id(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let info = path.symlink_metadata()?;
    Ok((info.dev(), info.ino()))
}

/// How many names an open file has.
#[cfg(unix)]
pub(crate) fn links(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink())
}

/// How many names a path has, without following a link.
#[cfg(unix)]
pub(crate) fn path_links(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(path.symlink_metadata()?.nlink())
}

/// Whether this process's user owns the open file.
#[cfg(unix)]
pub(crate) fn owned(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    Ok(file.metadata()?.uid() == unsafe { libc::geteuid() })
}

/// Whether this process's user or root owns the open file.
#[cfg(unix)]
pub(crate) fn owned_or_root(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let uid = file.metadata()?.uid();
    // SAFETY: geteuid has no preconditions.
    Ok(uid == 0 || uid == unsafe { libc::geteuid() })
}

/// The permission bits of a file; Windows reports none, so mode checks pass there.
#[cfg(unix)]
pub(crate) fn mode(info: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    info.permissions().mode()
}

/// Sets a path's permission bits; Windows keeps the profile's permissions.
#[cfg(unix)]
pub(crate) fn set_mode(path: impl AsRef<Path>, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Sets an open file's permission bits.
#[cfg(unix)]
pub(crate) fn set_file_mode(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// Whether a file can run: an execute bit on Unix, any regular file on Windows.
#[cfg(unix)]
pub(crate) fn executable(info: &std::fs::Metadata, bits: u32) -> bool {
    mode(info) & bits != 0
}

/// `fs::canonicalize`, minus Windows' `\\?\` prefix, so results compare with
/// paths built by joining.
#[cfg(unix)]
pub(crate) fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    path.as_ref().canonicalize()
}

/// Where Polymux keeps its own folders: `~/.polymux`, or `%LOCALAPPDATA%\Polymux`.
#[cfg(unix)]
pub(crate) fn polymux_dir() -> Result<PathBuf, &'static str> {
    Ok(home()?.join(".polymux"))
}

/// The user's home folder: `$HOME`, or `%USERPROFILE%` on Windows.
#[cfg(unix)]
pub(crate) fn home() -> Result<PathBuf, &'static str> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or("$HOME is not defined")
}

/// Go's os.Hostname.
#[cfg(unix)]
pub(crate) fn hostname() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is writable for its stated length.
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
        return None;
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf8_lossy(&buffer[..end]).into_owned())
}

/// Bytes free to this user on the volume holding `dir`.
#[cfg(unix)]
pub(crate) fn free_space(dir: &Path) -> Option<i64> {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: path is NUL-terminated and stat is writable.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some((stat.f_bavail as i64).saturating_mul(stat.f_frsize as i64))
}

/// Ends one process at once.
#[cfg(unix)]
pub(crate) fn kill(pid: u32) {
    // SAFETY: kill has no memory preconditions.
    unsafe { libc::kill(pid as libc::c_int, libc::SIGKILL) };
}

/// Asks one process to stop; Windows has no such request and ends it.
#[cfg(unix)]
pub(crate) fn terminate(pid: u32) {
    // SAFETY: kill has no memory preconditions.
    unsafe { libc::kill(pid as libc::c_int, libc::SIGTERM) };
}

/// Ends a process group, or on Windows the job a child was adopted into.
#[cfg(unix)]
pub(crate) fn kill_group(pid: u32) {
    // SAFETY: kill has no memory preconditions.
    unsafe { libc::kill(-(pid as libc::c_int), libc::SIGKILL) };
}

/// Asks a process group to stop; on Windows this ends the job.
#[cfg(unix)]
pub(crate) fn terminate_group(pid: u32) {
    // SAFETY: kill has no memory preconditions.
    unsafe { libc::kill(-(pid as libc::c_int), libc::SIGTERM) };
}

/// Keeps a child's process group reachable by `kill_group`; on Windows it owns the
/// job, which ends every process left in it when dropped.
#[cfg(unix)]
pub(crate) struct Group;

/// Puts a spawned child in a group of its own. Unix commands start their group in
/// `pre_exec`, so this only marks it; Windows starts them suspended and assigns a job.
#[cfg(unix)]
pub(crate) fn adopt(_pid: Option<u32>) -> io::Result<Group> {
    Ok(Group)
}

/// Resolves on the first request to stop: SIGINT or SIGTERM, or on Windows
/// Ctrl+C or the console closing.
#[cfg(unix)]
pub(crate) fn stop_requests() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

/// Kernel name, release and machine, as `uname` reports them.
#[cfg(unix)]
pub(crate) fn uname() -> Option<(String, String, String)> {
    let mut name: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: name is writable.
    if unsafe { libc::uname(&mut name) } != 0 {
        return None;
    }
    let text = |field: &[libc::c_char]| {
        let bytes: Vec<u8> = field
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Some((
        text(&name.sysname),
        text(&name.release),
        text(&name.machine),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_relative_calls_refuse_links_and_keep_names() {
        let dir = std::env::temp_dir().join(format!("polymux-sys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = open(
            std::fs::OpenOptions::new().read(true),
            &dir,
            O_DIRECTORY | O_NOFOLLOW,
        )
        .unwrap();
        mkdir_at(&root, c"sub", 0o700).unwrap();
        assert_eq!(
            mkdir_at(&root, c"sub", 0o700).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let sub = open_at(
            &root,
            c"sub",
            O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
            0,
        )
        .unwrap();
        let mut file = open_at(
            &sub,
            c"a",
            O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
            0o600,
        )
        .unwrap();
        std::io::Write::write_all(&mut file, b"one").unwrap();
        drop(file);
        assert_eq!(
            open_at(&sub, c"a", O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0o600)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        link_at(&sub, c"a", c"b").unwrap();
        let a = open_at(&sub, c"a", O_RDONLY | O_NOFOLLOW, 0).unwrap();
        let b = open_at(&sub, c"b", O_RDONLY | O_NOFOLLOW, 0).unwrap();
        assert_eq!(file_id(&a).unwrap(), file_id(&b).unwrap());
        assert_eq!(links(&a).unwrap(), 2);
        assert!(owned(&a).unwrap());
        drop((a, b));
        assert_eq!(
            link_at(&sub, c"a", c"b").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        unlink_at(&sub, c"b").unwrap();
        rename_at(&sub, c"a", c"c").unwrap();
        assert_eq!(std::fs::read(dir.join("sub").join("c")).unwrap(), b"one");
        assert_eq!(
            path_id(&dir.join("sub").join("c")).unwrap(),
            file_id(&open_at(&sub, c"c", O_RDONLY | O_NOFOLLOW, 0).unwrap()).unwrap()
        );
        assert_eq!(
            open_at(&sub, c"a", O_RDONLY | O_NOFOLLOW, 0)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        let not_dir = open_at(&sub, c"c", O_RDONLY | O_DIRECTORY | O_NOFOLLOW, 0).unwrap_err();
        assert_eq!(not_dir.raw_os_error(), Some(ENOTDIR));
        // A link is refused, whether it is the last component or the folder opened.
        #[cfg(unix)]
        let linked =
            std::os::unix::fs::symlink(dir.join("sub").join("c"), dir.join("sub").join("l"));
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(
            dir.join("sub").join("c"),
            dir.join("sub").join("l"),
        );
        // Windows only lets developer mode or an administrator make links.
        if linked.is_ok() {
            let refused = open_at(&sub, c"l", O_RDONLY | O_NOFOLLOW, 0).unwrap_err();
            assert_eq!(refused.raw_os_error(), Some(ELOOP));
            let refused = open(
                std::fs::OpenOptions::new().read(true),
                &dir.join("sub").join("l"),
                O_NOFOLLOW,
            )
            .unwrap_err();
            assert_eq!(refused.raw_os_error(), Some(ELOOP));
        }
        assert_eq!(
            canonicalize(&dir).unwrap(),
            canonicalize(&dir.join("sub").join("..")).unwrap()
        );
        assert!(
            !canonicalize(&dir)
                .unwrap()
                .to_string_lossy()
                .starts_with(r"\\?\")
        );
        drop((sub, root));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_group_ends_with_its_children() {
        #[cfg(unix)]
        let mut command = {
            let mut command = tokio::process::Command::new("/bin/sh");
            command.args(["-c", "sleep 30"]);
            unsafe {
                command.pre_exec(|| {
                    if libc::setpgid(0, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            command
        };
        #[cfg(windows)]
        let mut command = {
            let mut command = tokio::process::Command::new("cmd.exe");
            command.args(["/C", "ping -n 30 127.0.0.1 > NUL"]);
            command.creation_flags(SUSPENDED);
            command
        };
        let mut child = command.kill_on_drop(true).spawn().unwrap();
        let group = adopt(child.id()).unwrap();
        let pid = child.id().unwrap();
        kill_group(pid);
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
            .await
            .expect("the group ended")
            .unwrap();
        assert!(!status.success());
        drop(group);
    }
}
