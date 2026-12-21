use crate::{JournalError, Message, MessageEvent, Reaction, Store, journal};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use unicode_segmentation::UnicodeSegmentation;

impl Store {
    /// Apply the active agent's reaction within its own conversation.
    pub fn react(
        &mut self,
        thread: &str,
        message: &str,
        agent: &str,
        emoji: &str,
        remove: bool,
    ) -> Result<Option<Message>, JournalError> {
        if agent.is_empty() || message.len() > 128 {
            return Ok(None);
        }
        self.set_reaction(thread, message, Some(agent), emoji, remove)
    }

    pub fn react_as_user(
        &mut self,
        thread: &str,
        message: &str,
        emoji: &str,
        remove: bool,
    ) -> Result<Option<Message>, JournalError> {
        self.set_reaction(thread, message, None, emoji, remove)
    }

    fn set_reaction(
        &mut self,
        thread: &str,
        id: &str,
        agent: Option<&str>,
        emoji: &str,
        remove: bool,
    ) -> Result<Option<Message>, JournalError> {
        if !valid_reaction(emoji) {
            return Ok(None);
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(raw) = tx.query_row(
            "SELECT data FROM messages
             WHERE id=?1 AND thread_id=?2 AND role IN('user','assistant') AND status IN('done','error')
             AND (?3 IS NULL OR (SELECT count(*) FROM thread_members WHERE thread_id=?2 AND agent_id=?3)=1)",
            params![id, thread, agent],
            |row| row.get::<_, String>(0),
        ).optional()? else {
            return Ok(None);
        };
        let mut message: Message = serde_json::from_str(&raw).map_err(JournalError::Decode)?;
        let index = message
            .reactions
            .as_deref()
            .unwrap_or_default()
            .iter()
            .position(|r| {
                r.emoji == emoji
                    && r.agent_id.as_deref().unwrap_or_default() == agent.unwrap_or_default()
            });
        if remove == index.is_none() {
            return Ok(Some(message));
        }
        let reactions = message.reactions.get_or_insert_default();
        if let Some(index) = index {
            reactions.remove(index);
        } else {
            reactions.push(Reaction {
                emoji: emoji.into(),
                agent_id: agent.map(str::to_owned),
            });
        }
        if reactions.is_empty() {
            message.reactions = None;
        }
        tx.execute(
            "UPDATE messages SET data=? WHERE id=? AND thread_id=?",
            params![journal::encoded(&message)?, id, thread],
        )?;
        let event = MessageEvent {
            conversation_id: thread.into(),
            kind: "message.reactions".into(),
            message_id: Some(message.id.clone()),
            agent_id: agent.map(str::to_owned),
            message: Some(message),
            ..Default::default()
        };
        let event = journal::append(&tx, event, None)?;
        tx.commit()?;
        self.2.events.notify(thread);
        Ok(event.message)
    }
}

#[test]
fn legacy_reactions_still_require_one_emoji() {
    for emoji in ["👍🏽", "👩🏾‍💻", "🇦🇺", "1️⃣", "❤️", "\u{1faea}"] {
        assert!(valid_reaction(emoji), "{emoji}");
    }
    for invalid in ["1", "👍👍", "🇦🇺🇨", "👍\u{1ade}", "👍\u{200d}\u{1f7f1}"] {
        assert!(!valid_reaction(invalid), "{invalid}");
    }
}

#[test]
fn reactions_are_scoped_idempotent_and_atomic() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
            r#"CREATE TABLE threads(id TEXT PRIMARY KEY,last_seq INTEGER);
            CREATE TABLE thread_members(thread_id TEXT,agent_id TEXT);
            CREATE TABLE messages(id TEXT,thread_id TEXT,role TEXT,status TEXT,data TEXT,indexing_state TEXT);
            CREATE TABLE events(thread_id TEXT,seq INTEGER,data TEXT);
            INSERT INTO threads VALUES('chat',1);
            INSERT INTO messages VALUES('m','chat','user','done',
            '{"id":"m","threadID":"chat","role":"user","status":"done","parts":[],"seq":1}', 'indexed');"#,
        ).unwrap();
    let mut store = Store::new(db);
    let emoji = "👩🏽‍💻";
    assert!(
        store
            .react("chat", "m", "agent", emoji, false)
            .unwrap()
            .is_none()
    );
    store
        .0
        .execute("INSERT INTO thread_members VALUES('chat','agent')", [])
        .unwrap();
    assert!(
        store
            .react("chat", "m", "agent", "👍👍", false)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .react("chat", "m", "agent", emoji, true)
            .unwrap()
            .unwrap()
            .reactions
            .is_none()
    );
    for _ in 0..2 {
        assert_eq!(
            store
                .react("chat", "m", "agent", emoji, false)
                .unwrap()
                .unwrap()
                .reactions
                .unwrap()
                .len(),
            1
        );
    }
    let events = store.event_records("chat", 0, 10).unwrap();
    assert_eq!(events.len(), 1);
    store.0.execute_batch("CREATE TRIGGER fail_events BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    assert!(store.react("chat", "m", "agent", emoji, true).is_err());
    let unchanged = store
        .react("chat", "m", "agent", emoji, false)
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.reactions.unwrap().len(), 1);
    assert_eq!(store.event_records("chat", 0, 10).unwrap(), events);
    store.0.execute("DROP TRIGGER fail_events", []).unwrap();
    assert!(
        store
            .react("chat", "m", "agent", emoji, true)
            .unwrap()
            .unwrap()
            .reactions
            .is_none()
    );
    assert_eq!(store.event_records("chat", 0, 10).unwrap().len(), 2);
    let state: String = store
        .0
        .query_row("SELECT indexing_state FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(state, "indexed");
}

#[test]
fn unicode18_reactions() {
    for base in [
        '\u{1f6d9}',
        '\u{1fa8b}',
        '\u{1fa8c}',
        '\u{1fa8d}',
        '\u{1facc}',
        '\u{1fadd}',
        '\u{1faeb}',
        '\u{1faf9}',
        '\u{1fafa}',
    ] {
        assert!(valid_reaction(&base.to_string()));
        for tone in '🏻'..='🏿' {
            assert_eq!(
                valid_reaction(&format!("{base}{tone}")),
                matches!(base, '\u{1faf9}' | '\u{1fafa}')
            );
        }
    }
    for invalid in [
        "\u{1faf9}🏻🏻",
        "\u{1fafa}\u{fe0f}",
        "👍\u{200d}\u{1faeb}",
        "\u{1f6d9}\u{200d}👍",
        "\u{1faec}",
    ] {
        assert!(!valid_reaction(invalid));
    }
}

fn unicode18(c: char) -> bool {
    matches!(c as u32, 0x1f6d9 | 0x1fa8b..=0x1fa8d | 0x1facc | 0x1fadd | 0x1faeb | 0x1faf9..=0x1fafa)
}

fn valid_reaction(emoji: &str) -> bool {
    if emoji.len() > 128 {
        return false;
    }
    let mut chars = emoji.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !emoji_base(first) {
        return false;
    }
    // Only the two new thumb signs have multi-scalar Unicode 18 forms.
    if unicode18(first) {
        return match chars.next() {
            None => true,
            Some('🏻'..='🏿') => {
                matches!(first, '\u{1faf9}' | '\u{1fafa}') && chars.next().is_none()
            }
            _ => false,
        };
    }
    emoji.graphemes(true).count() == 1
        && (!first.is_ascii() || emoji.contains('\u{20e3}'))
        && chars.all(|c| {
            (emoji_base(c) && !unicode18(c))
                || matches!(
                    c,
                    '\u{200d}' | '\u{20e3}' | '\u{fe0e}' | '\u{fe0f}' | '\u{e0020}'..='\u{e007f}'
                )
        })
}

// Unicode 18 Emoji property; see apps/rust/store/Emoji-LICENSE.txt.
fn emoji_base(c: char) -> bool {
    matches!(c as u32,
        0x23 | 0x2a | 0x30..=0x39 | 0xa9 | 0xae | 0x203c | 0x2049 | 0x2122 | 0x2139 |
        0x2194..=0x2199 | 0x21a9..=0x21aa | 0x231a..=0x231b | 0x2328 | 0x23cf |
        0x23e9..=0x23f3 | 0x23f8..=0x23fa | 0x24c2 | 0x25aa..=0x25ab | 0x25b6 | 0x25c0 |
        0x25fb..=0x25fe | 0x2600..=0x2604 | 0x260e | 0x2611 | 0x2614..=0x2615 | 0x2618 | 0x261d |
        0x2620 | 0x2622..=0x2623 | 0x2626 | 0x262a | 0x262e..=0x262f | 0x2638..=0x263a |
        0x2640 | 0x2642 | 0x2648..=0x2653 | 0x265f..=0x2660 | 0x2663 | 0x2665..=0x2666 | 0x2668 |
        0x267b | 0x267e..=0x267f | 0x2692..=0x2697 | 0x2699 | 0x269b..=0x269c | 0x26a0..=0x26a1 |
        0x26a7 | 0x26aa..=0x26ab | 0x26b0..=0x26b1 | 0x26bd..=0x26be | 0x26c4..=0x26c5 | 0x26c8 |
        0x26ce..=0x26cf | 0x26d1 | 0x26d3..=0x26d4 | 0x26e9..=0x26ea | 0x26f0..=0x26f5 |
        0x26f7..=0x26fa | 0x26fd | 0x2702 | 0x2705 | 0x2708..=0x270d | 0x270f | 0x2712 | 0x2714 |
        0x2716 | 0x271d | 0x2721 | 0x2728 | 0x2733..=0x2734 | 0x2744 | 0x2747 | 0x274c | 0x274e |
        0x2753..=0x2755 | 0x2757 | 0x2763..=0x2764 | 0x2795..=0x2797 | 0x27a1 | 0x27b0 | 0x27bf |
        0x2934..=0x2935 | 0x2b05..=0x2b07 | 0x2b1b..=0x2b1c | 0x2b50 | 0x2b55 | 0x3030 | 0x303d |
        0x3297 | 0x3299 | 0x1f004 | 0x1f0cf | 0x1f170..=0x1f171 | 0x1f17e..=0x1f17f | 0x1f18e |
        0x1f191..=0x1f19a | 0x1f1e6..=0x1f1ff | 0x1f201..=0x1f202 | 0x1f21a | 0x1f22f |
        0x1f232..=0x1f23a | 0x1f250..=0x1f251 | 0x1f300..=0x1f321 | 0x1f324..=0x1f393 |
        0x1f396..=0x1f397 | 0x1f399..=0x1f39b | 0x1f39e..=0x1f3f0 | 0x1f3f3..=0x1f3f5 |
        0x1f3f7..=0x1f4fd | 0x1f4ff..=0x1f53d | 0x1f549..=0x1f54e | 0x1f550..=0x1f567 |
        0x1f56f..=0x1f570 | 0x1f573..=0x1f57a | 0x1f587 | 0x1f58a..=0x1f58d | 0x1f590 |
        0x1f595..=0x1f596 | 0x1f5a4..=0x1f5a5 | 0x1f5a8 | 0x1f5b1..=0x1f5b2 | 0x1f5bc |
        0x1f5c2..=0x1f5c4 | 0x1f5d1..=0x1f5d3 | 0x1f5dc..=0x1f5de | 0x1f5e1 | 0x1f5e3 |
        0x1f5e8 | 0x1f5ef | 0x1f5f3 | 0x1f5fa..=0x1f64f | 0x1f680..=0x1f6c5 | 0x1f6cb..=0x1f6d2 |
        0x1f6d5..=0x1f6d9 | 0x1f6dc..=0x1f6e5 | 0x1f6e9 | 0x1f6eb..=0x1f6ec | 0x1f6f0 |
        0x1f6f3..=0x1f6fc | 0x1f7e0..=0x1f7eb | 0x1f7f0 | 0x1f90c..=0x1f93a | 0x1f93c..=0x1f945 |
        0x1f947..=0x1f9ff | 0x1fa70..=0x1fa7c | 0x1fa80..=0x1fac6 | 0x1fac8 |
        0x1facc..=0x1fadd | 0x1fadf..=0x1faeb | 0x1faef..=0x1fafa)
}
