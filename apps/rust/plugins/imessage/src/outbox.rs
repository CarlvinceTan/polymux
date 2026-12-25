//! The sends waiting to go out, kept in `queue.json` so a restart neither loses nor repeats them.
//!
//! Each send has an id: the bot message's id for a reply, the chat.db row's GUID for the plugin's own notes. An id
//! already sent or queued is ignored, so Polymux retrying `/send` or a row read again sends nothing twice. The send
//! in flight is written down before it starts; if the plugin stops during it, the send counts as made rather than
//! risk a repeat. A send that fails `TRIES` times is logged and dropped.

use crate::send::{Item, Target};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

pub const TRIES: u32 = 3;
/// How many sent ids and handled rows are remembered.
const MEMORY: usize = 5000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub target: Target,
    pub item: Item,
    /// The chat.db row this answers, held unhandled until the send is done.
    #[serde(default)]
    pub row: Option<i64>,
    #[serde(default)]
    pub attempts: u32,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    pending: VecDeque<Entry>,
    sent: VecDeque<String>,
    /// Rows already passed to Polymux, by GUID, so a row read again isn't passed twice.
    handled: VecDeque<String>,
    inflight: Option<String>,
}

pub struct Outbox {
    path: PathBuf,
    saved: Saved,
}

fn remember(list: &mut VecDeque<String>, id: String) {
    list.push_back(id);
    while list.len() > MEMORY {
        list.pop_front();
    }
}

impl Outbox {
    /// Loads the queue. A send that was in flight when the plugin stopped is taken as made.
    pub fn open(path: &Path) -> Self {
        let saved = std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        let mut outbox = Self { path: path.to_path_buf(), saved };
        if let Some(id) = outbox.saved.inflight.clone() {
            polymux_plugin_kit::log("WARN", "a send was interrupted and isn't repeated", &[("id", &id)]);
            outbox.finish(&id);
        }
        outbox
    }

    fn save(&self) {
        let temporary = self.path.with_extension("json.tmp");
        let written = std::fs::write(&temporary, serde_json::to_vec(&self.saved).unwrap())
            .and_then(|()| std::fs::rename(&temporary, &self.path));
        if let Err(error) = written {
            polymux_plugin_kit::log("WARN", "queue.json can't be written", &[("error", &error.to_string())]);
        }
    }

    /// Queues a send unless its id was already sent or queued. True when it was queued.
    pub fn push(&mut self, entry: Entry) -> bool {
        if self.saved.sent.contains(&entry.id) || self.saved.pending.iter().any(|queued| queued.id == entry.id) {
            return false;
        }
        self.saved.pending.push_back(entry);
        self.save();
        true
    }

    pub fn next(&self) -> Option<Entry> {
        self.saved.pending.front().cloned()
    }

    /// Writes down the send about to start.
    pub fn start(&mut self, id: &str) {
        self.saved.inflight = Some(id.to_owned());
        self.save();
    }

    /// The send is done, or given up on: it leaves the queue and is never made again.
    pub fn finish(&mut self, id: &str) {
        self.saved.pending.retain(|entry| entry.id != id);
        self.saved.inflight = None;
        remember(&mut self.saved.sent, id.to_owned());
        self.save();
    }

    /// Counts a failed try. True when the send has failed `TRIES` times and is dropped.
    pub fn failed(&mut self, id: &str) -> bool {
        self.saved.inflight = None;
        let Some(entry) = self.saved.pending.iter_mut().find(|entry| entry.id == id) else { return true };
        entry.attempts += 1;
        if entry.attempts >= TRIES {
            self.finish(id);
            return true;
        }
        self.save();
        false
    }

    /// The oldest row still waiting on a send.
    pub fn held(&self) -> Option<i64> {
        self.saved.pending.iter().filter_map(|entry| entry.row).min()
    }

    pub fn handled(&self, guid: &str) -> bool {
        self.saved.handled.iter().any(|seen| seen == guid)
    }

    pub fn mark_handled(&mut self, guid: &str) {
        if !self.handled(guid) {
            remember(&mut self.saved.handled, guid.to_owned());
            self.save();
        }
    }
}

/// The row up to which everything is handled: read, and every send it caused made.
pub fn cursor(read: i64, held: Option<i64>) -> i64 {
    held.map_or(read, |row| read.min(row - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, row: Option<i64>) -> Entry {
        Entry { id: id.into(), target: Target::Handle("+15550001111".into()), item: Item::Text(id.into()), row, attempts: 0 }
    }

    #[test]
    fn a_queue_survives_a_restart_and_never_repeats_a_send() {
        let path = std::env::temp_dir().join(format!("polymux-imessage-queue-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut outbox = Outbox::open(&path);
        assert!(outbox.push(entry("a", Some(7))));
        assert!(outbox.push(entry("b", Some(9))));
        assert!(!outbox.push(entry("a", Some(7))), "an id already queued");
        assert_eq!(cursor(12, outbox.held()), 6, "row 7 waits on its send");
        outbox.start("a");
        outbox.finish("a");
        assert!(!outbox.push(entry("a", Some(7))), "an id already sent");
        assert_eq!(cursor(12, outbox.held()), 8);
        outbox.start("b");
        // Stopped mid-send: the next start takes b as made rather than send it twice.
        let mut outbox = Outbox::open(&path);
        assert_eq!(outbox.next(), None);
        assert!(!outbox.push(entry("b", None)));
        assert_eq!(cursor(12, outbox.held()), 12);
        outbox.push(entry("c", None));
        assert!(!outbox.failed("c") && !outbox.failed("c"));
        assert!(outbox.failed("c"), "dropped after {TRIES} tries");
        assert_eq!(outbox.next(), None);
        outbox.mark_handled("row-guid");
        assert!(Outbox::open(&path).handled("row-guid"));
        let _ = std::fs::remove_file(&path);
    }
}
