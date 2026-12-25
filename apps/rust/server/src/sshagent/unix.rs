//! Unix sockets in a private temporary folder.

use std::{fs, io, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};
use tokio::net::{UnixListener, UnixStream};

pub(super) struct Place {
    dir: PathBuf,
}

impl Place {
    /// A unix socket path is short, so sockets live in a temporary directory
    /// rather than under the server's data directory.
    pub(super) fn new() -> io::Result<Self> {
        let name = format!("polymux-ssh-{}", super::token()?);
        let mut base = std::env::temp_dir();
        if base.to_string_lossy().len() > 60 {
            base = PathBuf::from("/tmp");
        }
        let dir = base.join(name);
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self { dir })
    }

    pub(super) fn bind(&self, index: usize) -> io::Result<(String, Listener)> {
        let path = self.dir.join(format!("{index}.sock"));
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(listener)?;
        Ok((path.to_string_lossy().into_owned(), Listener(listener)))
    }

    pub(super) fn remove(&self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub(super) struct Listener(UnixListener);

impl Listener {
    pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
        Ok(self.0.accept().await?.0)
    }
}

/// A blocking connection to the host agent.
pub(super) fn dial(parent: &str) -> Option<std::os::unix::net::UnixStream> {
    let socket = std::os::unix::net::UnixStream::connect(parent).ok()?;
    socket.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .ok()?;
    Some(socket)
}

#[cfg(test)]
pub(super) type Stream = UnixStream;

#[cfg(test)]
pub(super) async fn connect(path: &str) -> io::Result<Stream> {
    UnixStream::connect(path).await
}

#[cfg(test)]
pub(super) fn assert_private(_stream: &Stream, path: &str) {
    let mode = fs::metadata(path).expect("socket").permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the socket is not private");
}

#[cfg(test)]
pub(super) async fn gone(path: &str) -> bool {
    !std::path::Path::new(path).exists()
}
