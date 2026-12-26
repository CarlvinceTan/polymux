//! Named pipes whose DACL admits only this user, refusing remote clients. Each
//! name carries a random part and its first instance must be new, so no other
//! process can claim the name first.

use crate::sys::OwnerOnly;
use std::{io, sync::Arc};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

pub(super) struct Place {
    prefix: String,
    security: Arc<OwnerOnly>,
}

impl Place {
    pub(super) fn new() -> io::Result<Self> {
        let user: String = std::env::var("USERNAME")
            .unwrap_or_default()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Ok(Self {
            prefix: format!(r"\\.\pipe\polymux-ssh-{user}-{}", super::token()?),
            security: Arc::new(OwnerOnly::new()?),
        })
    }

    pub(super) fn bind(&self, index: usize) -> io::Result<(String, Listener)> {
        let name = format!("{}-{index}", self.prefix);
        let next = create(&name, &self.security, true)?;
        let listener = Listener {
            name: name.clone(),
            security: Arc::clone(&self.security),
            next,
        };
        Ok((name, listener))
    }

    /// A pipe disappears once its listener stops, so there is nothing to delete.
    pub(super) fn remove(&self) {}
}

pub(super) struct Listener {
    name: String,
    security: Arc<OwnerOnly>,
    next: NamedPipeServer,
}

impl Listener {
    /// Hands over the connected instance after opening the next one.
    pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        self.next.connect().await?;
        let next = create(&self.name, &self.security, false)?;
        Ok(std::mem::replace(&mut self.next, next))
    }
}

fn create(name: &str, security: &OwnerOnly, first: bool) -> io::Result<NamedPipeServer> {
    let mut attributes = security.attributes();
    // SAFETY: the attributes and the descriptor they point to outlive the call.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, (&raw mut attributes).cast())
    }
}

/// A blocking connection to the host agent, such as Windows OpenSSH's pipe.
pub(super) fn dial(parent: &str) -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(parent)
        .ok()
}

#[cfg(test)]
pub(super) type Stream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Opens the pipe, waiting out the moment between one client and the next instance.
#[cfg(test)]
pub(super) async fn connect(path: &str) -> io::Result<Stream> {
    const PIPE_BUSY: i32 = 231;
    let mut tries = 0;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
            Err(error) if error.raw_os_error() == Some(PIPE_BUSY) && tries < 100 => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
pub(super) fn assert_private(stream: &Stream, _path: &str) {
    let dacl = crate::sys::dacl(stream).expect("pipe DACL");
    let sid = crate::sys::user_sid().expect("user SID");
    assert!(
        dacl.starts_with("D:P(A;") && dacl.matches('(').count() == 1,
        "the pipe admits more than one entry: {dacl}"
    );
    let trustee = dacl
        .trim_end_matches(')')
        .rsplit(';')
        .next()
        .unwrap_or_default();
    assert!(
        crate::sys::same_sid(trustee, &sid),
        "the pipe is not this user's ({sid}): {dacl}"
    );
}

#[cfg(test)]
pub(super) async fn gone(path: &str) -> bool {
    for _ in 0..100 {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
            _ => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
        }
    }
    false
}
