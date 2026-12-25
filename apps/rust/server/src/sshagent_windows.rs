//! The SSH key agent serves keys on a Unix socket. Its Windows named pipe is not
//! built yet, so `start` fails and bots run without an agent rather than an unsafe one.

use std::{collections::HashMap, io, sync::Arc};

pub(crate) struct AgentKey;

impl AgentKey {
    pub(crate) fn named(self, _comment: &str) -> Self {
        self
    }
}

pub(crate) type Keys = Arc<dyn Fn(&str) -> Vec<AgentKey> + Send + Sync>;

pub(crate) fn parse_private_key(_text: &str) -> Option<AgentKey> {
    None
}

pub(crate) struct Agent;

impl Agent {
    pub(crate) fn start(_keys: Keys) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the SSH key agent is not available on Windows yet",
        ))
    }

    pub(crate) fn env(&self, _owner: &str) -> Option<HashMap<String, String>> {
        None
    }
}
