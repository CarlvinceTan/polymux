use super::*;
use polymux_store::{NewAgent, Store, default_avatar};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Mutex;
use tear_pbt::prelude::*;

const CHATS: [&str; 3] = ["a", "b", "c"];
const PLUGINS: [&str; 3] = ["p0", "p1", "p2"];

fn store() -> (tempfile_dir::Dir, Store) {
    let dir = tempfile_dir::Dir::new();
    let mut store = Store::open(&dir.0.join("polymux.db")).expect("store");
    for chat in CHATS {
        add_chat(&mut store, chat);
    }
    (dir, store)
}

/// A store in memory, with the same schema and revision triggers, for properties that open many: each write to a
/// file syncs it, which costs seconds per case on Windows runners.
fn memory_store() -> Store {
    let mut store = Store::open(std::path::Path::new(":memory:")).expect("store");
    for chat in CHATS {
        add_chat(&mut store, chat);
    }
    store
}

fn add_chat(store: &mut Store, id: &str) {
    let _ = store.create_agent(
        NewAgent {
            id: id.to_owned(),
            name: format!("Bot {id}"),
            role: "Bot".into(),
            prompt: String::new(),
            provider: String::new(),
            model: String::new(),
            reasoning: String::new(),
            avatar: default_avatar(),
            creator: None,
        },
        None,
        None,
    );
}

fn record(kind: u8) -> String {
    match kind {
        0 => r#"{"title":"Gate","manifest":{"provides":["gate"]}}"#.to_owned(),
        1 => r#"{"title":"Tools","manifest":{"provides":["tools"]}}"#.to_owned(),
        _ => "not json".to_owned(),
    }
}

#[derive(Clone, Debug)]
enum Op {
    Save(usize, u8),
    Chats(usize, Vec<bool>),
    Remove(usize),
    DropChat(usize),
    AddChat(usize),
}

fn apply(store: &mut Store, op: &Op) {
    match op {
        Op::Save(plugin, kind) => {
            let _ = store.save_plugin(PLUGINS[*plugin], &record(*kind));
        }
        Op::Chats(plugin, on) => {
            let chats: Vec<String> = CHATS
                .iter()
                .zip(on)
                .filter(|(_, on)| **on)
                .map(|(chat, _)| chat.to_string())
                .collect();
            let _ = store.set_plugin_chats(PLUGINS[*plugin], &chats);
        }
        Op::Remove(plugin) => {
            let _ = store.remove_plugin(PLUGINS[*plugin]);
        }
        // Deleting a bot deletes its chat, and the chat's plugin rows go with it.
        Op::DropChat(chat) => {
            let _ = store.delete_agent(CHATS[*chat]);
        }
        Op::AddChat(chat) => add_chat(store, CHATS[*chat]),
    }
}

fn ops() -> Gen<Vec<Op>> {
    let plugin = || gens::usize_range(0..=2);
    let chat = || gens::usize_range(0..=2);
    let op = gens::one_of([
        gens::tuple((plugin(), gens::u8_range(0..=2))).map(|(p, k)| Op::Save(p, k)),
        gens::tuple((plugin(), gens::vec(gens::bool(), 3..=3))).map(|(p, on)| Op::Chats(p, on)),
        plugin().map(Op::Remove),
        chat().map(Op::DropChat),
        chat().map(Op::AddChat),
    ]);
    gens::vec(op, 1..=24)
}

type Seen = Result<Vec<(String, String, String)>, ()>;

fn seen(gates: Result<Vec<ChatGate>, ()>) -> Seen {
    gates.map(|gates| {
        gates
            .into_iter()
            .map(|gate| (gate.plugin, gate.chat, gate.title))
            .collect()
    })
}

fn uncached(store: &Store, chats: &[String]) -> Seen {
    let rows = super::super::hotpath::load(store, &|data: &str| serde_json::from_str(data).ok())
        .map_err(|_| ())?;
    seen(gates_in(&rows, chats))
}

fn cached(store: &Store, chats: &[String]) -> Seen {
    let rows = plugin_rows(store).map_err(|_| ())?;
    seen(gates_in(&rows, chats))
}

#[test]
fn cached_gates_match_the_rows_after_any_change() {
    property(
        (ops(), gens::vec(gens::bool(), 3..=3)),
        |_cx, (ops, asked)| {
            let mut store = memory_store();
            let chats: Vec<String> = CHATS
                .iter()
                .zip(&asked)
                .filter(|(_, on)| **on)
                .map(|(chat, _)| chat.to_string())
                .collect();
            // Read once first, so later reads have a snapshot to go stale.
            prop_assert_eq!(cached(&store, &chats), uncached(&store, &chats));
            for op in &ops {
                apply(&mut store, op);
                prop_assert_eq!(cached(&store, &chats), uncached(&store, &chats), "after {op:?}");
            }
        },
    )
    .check();
}

#[test]
fn rows_and_revision_never_disagree_under_concurrent_writes() {
    let (_dir, store) = store();
    let state = Arc::new(Mutex::new(store));
    let chats = vec!["a".to_owned()];
    let expected = Arc::new(Mutex::new(HashMap::new()));
    {
        let store = state.lock().unwrap();
        let (rev, _) = rows_at(&store).unwrap();
        expected
            .lock()
            .unwrap()
            .insert(rev.expect("revision"), uncached(&store, &chats));
    }
    let writer = {
        let (state, expected, chats) = (state.clone(), expected.clone(), chats.clone());
        std::thread::spawn(move || {
            let steps = [
                Op::Save(0, 0),
                Op::Chats(0, vec![true, false, false]),
                Op::Save(0, 1),
                Op::Save(0, 0),
                Op::DropChat(0),
                Op::AddChat(0),
                Op::Chats(0, vec![true, true, false]),
                Op::Save(0, 2),
                Op::Remove(0),
            ];
            for round in 0..200 {
                let mut store = state.lock().unwrap();
                apply(&mut store, &steps[round % steps.len()]);
                let rev = store.plugin_rev().expect("revision");
                let now = uncached(&store, &chats);
                let before = expected.lock().unwrap().insert(rev, now.clone());
                // A write that changed what the chat sees has to move the revision.
                assert!(before.is_none_or(|before| before == now), "revision {rev} reused");
            }
        })
    };
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (state, chats) = (state.clone(), chats.clone());
            std::thread::spawn(move || {
                let mut out = Vec::new();
                for _ in 0..400 {
                    let store = state.lock().unwrap();
                    let (rev, rows) = rows_at(&store).unwrap();
                    out.push((rev.expect("revision"), seen(gates_in(&rows, &chats))));
                }
                out
            })
        })
        .collect();
    writer.join().unwrap();
    let expected = expected.lock().unwrap();
    for reader in readers {
        for (rev, got) in reader.join().unwrap() {
            let want = expected.get(&rev).expect("a revision some write produced");
            // A gate that bound the chat at this revision must still bind it in what the reader saw.
            assert_eq!(&got, want, "revision {rev}");
        }
    }
}

#[test]
fn a_record_that_will_not_parse_blocks_its_chats() {
    let (_dir, mut store) = store();
    apply(&mut store, &Op::Save(0, 2));
    apply(&mut store, &Op::Chats(0, vec![true, false, false]));
    assert_eq!(cached(&store, &["a".to_owned()]), Err(()));
    assert_eq!(cached(&store, &["b".to_owned()]), Ok(Vec::new()));
}

mod tempfile_dir {
    pub(super) struct Dir(pub(super) std::path::PathBuf);

    impl Dir {
        pub(super) fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "polymux-gates-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[test]
fn hooks_and_events_need_a_service_api_8_and_known_names() {
    let check = |extra: Value| {
        let mut manifest = json!({"name": "x", "kind": "scoped", "engines": {"plugins": 8}, "service": "bin/x"});
        manifest.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        serde_json::from_value::<Manifest>(manifest).unwrap().validate_capabilities()
    };
    assert!(check(json!({"hooks": ["tool.before", "message.outgoing"], "events": ["turn.finished", "message.created"]})).is_ok());
    assert!(check(json!({"hooks": ["tool.after"]})).is_err());
    assert!(check(json!({"events": ["everything"]})).is_err());
    assert!(check(json!({"events": ["turn.finished"], "service": ""})).is_err());
    assert!(check(json!({"events": ["turn.finished"], "engines": {"plugins": 7}})).is_err());
    assert!(check(json!({"hooks": ["tool.before"], "kind": "global"})).is_err());
    assert!(check(json!({"hooks": ["message.outgoing"], "kind": "global"})).is_ok());
}
