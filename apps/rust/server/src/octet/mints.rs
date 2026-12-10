//! The number Go gives each PiG conversation, which PiG counts in the prompt's conversation marker.
//!
//! PiG's durable store hands every record it creates, whatever its kind, the next number of one counter: a conversation,
//! its documents, each turn's submission and task, each transcript entry. A conversation's number is that counter when
//! it was made, so how many digits it has depends on everything the store held before. The store here keeps no such
//! counter, so this ledger keeps one beside the data: it counts what Go's store would have created for each turn
//! (measured against the Go server, see `TestRustServeConversationID`) and remembers the number each conversation got.
//!
//! What Go creates, in records:
//! - a new conversation: 6 (the conversation and its five documents);
//! - a turn that finds the conversation configured differently from its last turn (instructions, tools, model,
//!   thinking level), the first turn included: 1 entry;
//! - a turn: 3 at its start (submission, task, the user's entry) and 1 at its end (the closing entry);
//! - each step of the turn that calls tools: 2, and 2 more for each call it makes.
//!
//! A restart changes nothing: Go reads the highest number back from its store and goes on from there, as this ledger does.
use ring::digest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

/// The conversation record and its five documents.
const CONVERSATION: u64 = 6;
/// The submission, the task and the user's entry.
const START: u64 = 3;
/// The closing entry.
const END: u64 = 1;
/// A step that calls tools: its assistant entry and its task.
const STEP: u64 = 2;
/// A tool call: its task and its result entry.
const CALL: u64 = 2;

const FILE: &str = ".pig-mints.json";

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
    /// The number the next record would get.
    next: u64,
    conversations: BTreeMap<String, Conversation>,
}

#[derive(Default, Serialize, Deserialize)]
struct Conversation {
    id: u64,
    /// What the conversation was last configured with; empty for one Go made, whose configuration is not known.
    config: Option<String>,
    /// The run whose start was counted, and the transcript's length then.
    run: Option<String>,
    mark: u64,
    /// The run whose end was counted.
    ended: Option<String>,
    /// What the instructions and tools were when the conversation was last configured, to tell what a change is.
    #[serde(default)]
    shown: Option<Shown>,
    /// The entry the run's start added to the history, which PiG's window estimate counts after the last reply.
    #[serde(default)]
    change: Option<Change>,
}

/// The instructions and tools of a configuration, each as a short digest, in the order the tools are declared.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
pub(crate) struct Shown {
    pub instructions: String,
    pub tools: Vec<(String, String)>,
}

/// What a configuration change puts in the history, as PiG's durable store plans it: the new instructions when they
/// differ, and the tools declared again or removed (a changed tool is removed and declared again).
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
pub(crate) struct Change {
    pub instructions: bool,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

impl Shown {
    /// PiG's `planTools`: tools that stay as they are are kept in place and new ones follow, and when that would not
    /// leave the desired order every offered tool is removed and every desired one declared again.
    fn change_to(&self, now: &Shown) -> Option<Change> {
        let kept: Vec<&(String, String)> = self
            .tools
            .iter()
            .filter(|tool| now.tools.contains(tool))
            .collect();
        let added: Vec<&(String, String)> = now
            .tools
            .iter()
            .filter(|tool| !kept.contains(tool))
            .collect();
        let replayed = kept.iter().chain(added.iter());
        let reordered = replayed
            .zip(&now.tools)
            .any(|(kept, wanted)| kept.0 != wanted.0);
        let (added, removed): (Vec<String>, Vec<String>) = if reordered {
            (
                now.tools.iter().map(|tool| tool.0.clone()).collect(),
                self.tools.iter().map(|tool| tool.0.clone()).collect(),
            )
        } else {
            (
                added.iter().map(|tool| tool.0.clone()).collect(),
                self.tools
                    .iter()
                    .filter(|tool| !kept.contains(tool))
                    .map(|tool| tool.0.clone())
                    .collect(),
            )
        };
        let instructions = self.instructions != now.instructions;
        (instructions || !added.is_empty() || !removed.is_empty()).then_some(Change {
            instructions,
            added,
            removed,
        })
    }
}

impl Ledger {
    fn load(data: &Path) -> Self {
        if let Some(ledger) = fs::read(data.join(FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Ledger>(&bytes).ok())
            .filter(|ledger| ledger.next >= 2)
        {
            return ledger;
        }
        // A data directory Go made carries its counter in the durable store.
        let next = rusqlite::Connection::open_with_flags(
            data.join("durable.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()
        .and_then(|db| {
            db.query_row("SELECT max(id) FROM record_ids", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .ok()
            .flatten()
        })
        .map_or(2, |highest| highest.max(1) as u64 + 1);
        Self {
            next,
            conversations: BTreeMap::new(),
        }
    }

    fn save(&self, data: &Path) {
        let Ok(bytes) = serde_json::to_vec(self) else {
            return;
        };
        let temporary = data.join(format!("{FILE}.tmp"));
        if fs::write(&temporary, bytes).is_ok() {
            let _ = fs::rename(&temporary, data.join(FILE));
        }
    }
}

fn with<T>(data: &Path, change: impl FnOnce(&mut Ledger) -> T) -> T {
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut ledger = Ledger::load(data);
    let out = change(&mut ledger);
    ledger.save(data);
    out
}

/// The digest of what a turn configures its conversation with.
pub(crate) fn configuration(parts: &[&str]) -> String {
    let mut context = digest::Context::new(&digest::SHA256);
    for part in parts {
        context.update(&(part.len() as u64).to_le_bytes());
        context.update(part.as_bytes());
    }
    context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A turn starts: its conversation takes a number if it has none (a new one, or one the ledger does not know), the
/// configuration change and the turn's own records are counted once for the run, and the number is returned.
/// The second value is what the turn changed in a conversation that had a configuration already: the entry that records
/// it is newer than every earlier reply, so PiG's window estimate counts it after the last reply's usage.
pub(crate) fn begin(
    data: &Path,
    key: &str,
    run: &str,
    create: bool,
    config: &str,
    shown: &Shown,
    transcript: u64,
) -> (u64, Option<Change>) {
    with(data, |ledger| {
        let known = ledger
            .conversations
            .get(key)
            .is_some_and(|c| !create || c.run.as_deref() == Some(run));
        if !known {
            let id = ledger.next;
            ledger.next += CONVERSATION;
            ledger.conversations.insert(
                key.to_owned(),
                Conversation {
                    id,
                    ..Conversation::default()
                },
            );
        }
        let conversation = ledger.conversations.get_mut(key).expect("inserted above");
        if conversation.run.as_deref() != Some(run) {
            let (changed, replaced) = match &conversation.config {
                Some(last) if last == config => (0, false),
                Some(last) if last.is_empty() => (0, false),
                Some(_) => (1, true),
                None => (1, false),
            };
            conversation.change = match (&conversation.shown, replaced) {
                (Some(before), true) => before.change_to(shown),
                _ => None,
            };
            conversation.shown = Some(shown.clone());
            conversation.config = Some(config.to_owned());
            conversation.run = Some(run.to_owned());
            conversation.mark = transcript;
            ledger.next += changed + START;
        }
        let conversation = &ledger.conversations[key];
        (conversation.id, conversation.change.clone())
    })
}

/// A turn ends: the steps and calls it added to the transcript are counted, once for the run.
pub(crate) fn end(data: &Path, key: &str, run: &str, transcript: &Path) {
    with(data, |ledger| {
        let Some(conversation) = ledger.conversations.get_mut(key) else {
            return;
        };
        if conversation.run.as_deref() != Some(run) || conversation.ended.as_deref() == Some(run) {
            return;
        }
        conversation.ended = Some(run.to_owned());
        let (steps, calls) = tool_steps(transcript, conversation.mark);
        ledger.next += END + STEP * steps + CALL * calls;
    });
}

/// A conversation Go made and the Rust server took over keeps its number, and counts its first turn's configuration
/// as already made.
pub(crate) fn adopt(data: &Path, key: &str, id: u64) {
    with(data, |ledger| {
        ledger.next = ledger.next.max(id + 1);
        ledger.conversations.insert(
            key.to_owned(),
            Conversation {
                id,
                config: Some(String::new()),
                ..Conversation::default()
            },
        );
    });
}

/// A short-lived conversation (group routing) that Go makes, asks once and forgets.
pub(crate) fn ephemeral(data: &Path) {
    with(data, |ledger| ledger.next += CONVERSATION + 1 + START + END);
}

/// The steps of the transcript after `from` that called tools, and the calls they made.
fn tool_steps(transcript: &Path, from: u64) -> (u64, u64) {
    let Ok(mut file) = fs::File::open(transcript) else {
        return (0, 0);
    };
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(from)).is_err() || file.read_to_end(&mut bytes).is_err() {
        return (0, 0);
    }
    let (mut steps, mut calls) = (0, 0);
    for line in bytes.split(|byte| *byte == b'\n') {
        if !line.windows(10).any(|window| window == b"\"ToolCall\"") {
            continue;
        }
        let Ok(entry) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        let made = entry["value"]["Assistant"]["content"]
            .as_array()
            .map_or(0, |blocks| {
                blocks
                    .iter()
                    .filter(|block| block.get("ToolCall").is_some())
                    .count()
            });
        if made > 0 {
            steps += 1;
            calls += made as u64;
        }
    }
    (steps, calls)
}

/// The length of the transcript now, for `begin`.
pub(crate) fn length(transcript: &Path) -> u64 {
    fs::metadata(transcript).map_or(0, |info| info.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(name: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("polymux-mints-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn shown(instructions: &str, tools: &[(&str, &str)]) -> Shown {
        Shown {
            instructions: instructions.into(),
            tools: tools
                .iter()
                .map(|(name, digest)| (name.to_string(), digest.to_string()))
                .collect(),
        }
    }

    fn change(instructions: bool, added: &[&str], removed: &[&str]) -> Option<Change> {
        Some(Change {
            instructions,
            added: added.iter().map(|name| name.to_string()).collect(),
            removed: removed.iter().map(|name| name.to_string()).collect(),
        })
    }

    #[test]
    fn a_change_of_configuration_is_planned_as_pig_plans_it() {
        let before = shown("a", &[("read", "1"), ("bash", "2"), ("ls", "3")]);
        assert_eq!(before.change_to(&before), None);
        // Instructions alone.
        assert_eq!(
            before.change_to(&shown(
                "b",
                &before
                    .tools
                    .iter()
                    .map(|(n, d)| (n.as_str(), d.as_str()))
                    .collect::<Vec<_>>()
            )),
            change(true, &[], &[])
        );
        // Tools that go are removed, in the order they were offered.
        assert_eq!(
            before.change_to(&shown("a", &[("read", "1")])),
            change(false, &[], &["bash", "ls"])
        );
        // New tools follow the kept ones.
        assert_eq!(
            before.change_to(&shown(
                "a",
                &[("read", "1"), ("bash", "2"), ("ls", "3"), ("find", "4")]
            )),
            change(false, &["find"], &[])
        );
        // A changed tool is removed and declared again, which moves it to the end: the order is not the desired one,
        // so every tool is removed and declared again.
        assert_eq!(
            before.change_to(&shown("a", &[("read", "1"), ("bash", "9"), ("ls", "3")])),
            change(false, &["read", "bash", "ls"], &["read", "bash", "ls"])
        );
        // The changed tool last is already in order.
        assert_eq!(
            before.change_to(&shown("a", &[("read", "1"), ("bash", "2"), ("ls", "9")])),
            change(false, &["ls"], &["ls"])
        );
    }

    fn transcript(path: &Path, steps: &[usize]) {
        let mut text = String::from("{\"type\":\"head\"}\n");
        for calls in steps {
            let blocks: Vec<String> = (0..*calls)
                .map(|n| format!("{{\"ToolCall\":{{\"id\":\"c{n}\",\"name\":\"bash\"}}}}"))
                .collect();
            text.push_str(&format!(
                "{{\"type\":\"entry\",\"value\":{{\"type\":\"message\",\"Assistant\":{{\"content\":[{}]}}}}}}\n",
                blocks.join(",")
            ));
        }
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_conversation_takes_the_counter_and_each_turn_advances_it_as_go_does() {
        let data = directory("flow");
        let file = data.join("a.jsonl");
        // The first turn of a new conversation: the conversation (6), its configuration (1), the turn (4) = 11.
        assert_eq!(
            begin(&data, "a", "run1", true, "x", &Shown::default(), 0).0,
            2
        );
        end(&data, "a", "run1", &file);
        // A second conversation starts at 2 + 11.
        assert_eq!(
            begin(&data, "b", "run2", true, "x", &Shown::default(), 0).0,
            13
        );
        // The same run again (a retry) counts nothing more.
        assert_eq!(
            begin(&data, "b", "run2", true, "x", &Shown::default(), 0).0,
            13
        );
        end(&data, "b", "run2", &file);
        end(&data, "b", "run2", &file);
        // A later turn, same configuration, one step with two calls: 4 + 2 + 4 = 10.
        transcript(&file, &[]);
        assert_eq!(
            begin(
                &data,
                "a",
                "run3",
                false,
                "x",
                &Shown::default(),
                length(&file)
            )
            .0,
            2
        );
        transcript(&file, &[2]);
        end(&data, "a", "run3", &file);
        // Next: 24 after 13 + 11, then the turn of a, then a changed configuration costs one more.
        assert_eq!(
            begin(&data, "c", "run4", true, "x", &Shown::default(), 0).0,
            24 + 10
        );
        let ledger = Ledger::load(&data);
        assert_eq!(ledger.next, 24 + 10 + 6 + 1 + 3);
        // (b's run7 below changes b's configuration too.)
        // A changed configuration is flagged for the turn and for every attempt of it, and not for the next turn.
        let edited = Some(Change {
            instructions: true,
            added: vec![],
            removed: vec![],
        });
        assert_eq!(
            begin(&data, "a", "run5", false, "y", &shown("y", &[]), 0),
            (2, edited.clone())
        );
        assert_eq!(
            begin(&data, "a", "run5", false, "y", &shown("y", &[]), 0),
            (2, edited)
        );
        assert_eq!(
            begin(&data, "a", "run6", false, "y", &shown("y", &[]), 0),
            (2, None)
        );
        assert!(
            begin(&data, "b", "run7", false, "z", &shown("z", &[]), 0)
                .1
                .is_some()
        );
        // A model or thinking change alone leaves the history as it was.
        assert_eq!(
            begin(&data, "b", "run8", false, "zz", &shown("z", &[]), 0).1,
            None
        );
        assert_eq!(
            Ledger::load(&data).next,
            24 + 10 + 6 + 1 + 3 + 1 + 3 + 3 + 1 + 3 + 1 + 3
        );
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn the_counter_survives_a_restart_and_a_go_store_sets_its_start() {
        let data = directory("restart");
        assert_eq!(
            begin(&data, "a", "r1", true, "x", &Shown::default(), 0).0,
            2
        );
        // A restart is a new load of the same file.
        assert_eq!(
            begin(&data, "b", "r2", true, "x", &Shown::default(), 0).0,
            2 + 6 + 1 + 3
        );
        let fresh = directory("adopt");
        adopt(&fresh, "imported", 99);
        assert_eq!(
            begin(&fresh, "imported", "r1", false, "x", &Shown::default(), 0).0,
            99
        );
        // The imported conversation's first configuration is not counted; the next conversation follows its number.
        assert_eq!(Ledger::load(&fresh).next, 100 + 3);
        assert_eq!(
            begin(&fresh, "other", "r2", true, "x", &Shown::default(), 0).0,
            103
        );
        let _ = fs::remove_dir_all(&data);
        let _ = fs::remove_dir_all(&fresh);
    }
}
