//! Shared harness for server-level models: the server launcher, the llm stand-in helpers and
//! id naming. Every slice reuses these; a slice adds its own test module next to `chats`.

pub mod llm;
pub mod server;

use std::collections::BTreeMap;
use std::sync::Mutex;

/// Server ids are random, so tests name things by the order they made them ("b0", "b1", …).
/// Replies, snapshots and choices use those names only, which keeps replays identical.
#[derive(Default)]
pub struct Names {
    by_id: Mutex<BTreeMap<String, String>>,
    by_name: Mutex<BTreeMap<String, String>>,
}

impl Names {
    pub fn add(&self, name: &str, id: &str) {
        self.by_id
            .lock()
            .unwrap()
            .insert(id.to_owned(), name.to_owned());
        self.by_name
            .lock()
            .unwrap()
            .insert(name.to_owned(), id.to_owned());
    }

    pub fn id(&self, name: &str) -> Option<String> {
        self.by_name.lock().unwrap().get(name).cloned()
    }

    pub fn all(&self) -> BTreeMap<String, String> {
        self.by_name.lock().unwrap().clone()
    }

    /// The test's name for a server id; an id the test never made shows as "?<id>".
    pub fn name(&self, id: &str) -> String {
        self.by_id
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_else(|| format!("?{id}"))
    }
}
