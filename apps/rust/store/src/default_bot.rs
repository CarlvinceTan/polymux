//! The default bot: a profile that has never held a bot starts with one,
//! blank like New Bot with its model Not set.

use crate::{Avatar, CreateError, JournalError, NewAgent, Store, default_avatar, new_id};
use rusqlite::Connection;
use serde_json::{Value, json};

/// The default bot's name.
pub const DEFAULT_BOT_NAME: &str = "Assistant";
const DEFAULT_BOT_TOOLS: [&str; 6] = ["read", "write", "edit", "bash", "find", "ls"];

// True only for a profile that has never held a bot; tombstones keep it false.
const SEEDABLE: &str =
    "SELECT NOT EXISTS(SELECT 1 FROM agents) AND NOT EXISTS(SELECT 1 FROM deleted_agents)
    AND NOT EXISTS(SELECT 1 FROM threads) AND NOT EXISTS(SELECT 1 FROM messages)";

impl Store {
    /// Creates the default bot, without an introduction, when the profile has
    /// never held one. It goes through `create_agent`, so a blank prompt keeps
    /// the built-in instructions.
    pub fn seed_default(&mut self) -> Result<bool, JournalError> {
        if !self
            .0
            .query_row(SEEDABLE, [], |row| row.get::<_, bool>(0))?
        {
            return Ok(false);
        }
        let new = NewAgent {
            id: new_id(),
            name: DEFAULT_BOT_NAME.into(),
            role: String::new(),
            prompt: String::new(),
            provider: String::new(),
            model: String::new(),
            reasoning: String::new(),
            avatar: default_avatar(),
            creator: None,
        };
        match self.create(new, None, None, false) {
            Ok(_) => Ok(true),
            Err(CreateError::Failed(error)) => Err(error),
            Err(_) => Ok(false),
        }
    }

    ///  no messages, and no bots other than an untouched default.
    pub(crate) fn unused(&self) -> rusqlite::Result<bool> {
        let (messages, agents): (i64, i64) = self.0.query_row(
            "SELECT (SELECT count(*) FROM messages),(SELECT count(*) FROM agents)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if messages > 0 {
            return Ok(false);
        }
        Ok(untouched_defaults(&self.0, "main")?.len() as i64 == agents)
    }
}

/// Bots in `schema` that are still the seeded default and used nowhere: no
/// messages and no chat besides their own.
pub(crate) fn untouched_defaults(conn: &Connection, schema: &str) -> rusqlite::Result<Vec<String>> {
    let mut query = conn.prepare(&format!(
        "SELECT a.id,a.data,d.data FROM {schema}.agents a JOIN {schema}.agent_definitions d ON d.agent_id=a.id
         WHERE NOT EXISTS(SELECT 1 FROM {schema}.messages WHERE thread_id=a.id)
         AND NOT EXISTS(SELECT 1 FROM {schema}.thread_members WHERE agent_id=a.id AND thread_id<>a.id)
         AND NOT EXISTS(SELECT 1 FROM {schema}.threads WHERE agent_id=a.id AND id<>a.id)"
    ))?;
    let rows = query.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut ids = Vec::new();
    for row in rows {
        let (id, agent, definition) = row?;
        if untouched(&agent, &definition) {
            ids.push(id);
        }
    }
    Ok(ids)
}

// Whether a bot is still exactly the seeded default, reading absent fields as
// zero values.
fn untouched(agent: &str, definition: &str) -> bool {
    let (Ok(agent), Ok(definition)) = (
        serde_json::from_str::<Value>(agent),
        serde_json::from_str::<Value>(definition),
    ) else {
        return false;
    };
    let blank = |value: &Value, key: &str| value[key].as_str().unwrap_or_default().is_empty();
    let avatar = serde_json::from_value::<Avatar>(agent["avatar"].clone())
        .ok()
        .filter(|_| agent["avatar"].is_object())
        .and_then(|avatar| serde_json::to_value(avatar).ok());
    agent["name"] == DEFAULT_BOT_NAME
        && ["role", "model", "provider", "reasoning", "createdBy"]
            .iter()
            .all(|key| blank(&agent, key))
        && agent["fallback"].is_null()
        && avatar.is_some_and(|avatar| serde_json::to_value(default_avatar()).ok() == Some(avatar))
        && blank(&definition, "prompt")
        && definition["tools"] == json!(DEFAULT_BOT_TOOLS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> (Store, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("polymux-default-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        (Store::open_locked(&dir.join("polymux.db")).unwrap(), dir)
    }

    fn ids(store: &Store) -> String {
        store
            .0
            .query_row("SELECT group_concat(id) FROM agents", [], |row| row.get(0))
            .unwrap()
    }

    fn count(store: &Store, query: &str) -> i64 {
        store.0.query_row(query, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn seeds_once_and_never_after_a_bot_was_held() {
        let (mut store, dir) = store("once");
        assert!(store.seed_default().unwrap());
        assert!(!store.seed_default().unwrap());
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM agents WHERE json_extract(data,'$.name')='Assistant'"
            ),
            1
        );
        assert_eq!(
            count(
                &store,
                "SELECT (SELECT count(*) FROM jobs)+(SELECT count(*) FROM messages)"
            ),
            0
        );
        assert!(store.unused().unwrap());
        store
            .0
            .execute_batch(
                "INSERT INTO deleted_agents(id,deleted_at) SELECT id,'2026-01-01' FROM agents;
                 DELETE FROM thread_members; DELETE FROM agent_definitions; DELETE FROM threads; DELETE FROM agents;",
            )
            .unwrap();
        assert!(!store.seed_default().unwrap(), "seeded after a delete");
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_changed_or_used_default_is_data() {
        for change in [
            "UPDATE agents SET data=json_set(data,'$.name','Coach')",
            "UPDATE agents SET data=json_set(data,'$.role','Tutor')",
            "UPDATE agents SET data=json_set(data,'$.model','m')",
            "UPDATE agents SET data=json_set(data,'$.avatar.color','rouge')",
            "UPDATE agent_definitions SET data=json_set(data,'$.prompt','Be brief.')",
            "UPDATE agent_definitions SET data=json_set(data,'$.tools',json('[\"read\"]'))",
            "INSERT INTO messages(id,thread_id,seq,role,status,data) SELECT 'm1',id,1,'user','done','{}' FROM threads",
        ] {
            let (mut store, dir) = store("changed");
            store.seed_default().unwrap();
            store.0.execute(change, []).unwrap();
            assert!(!store.unused().unwrap(), "{change}");
            drop(store);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn survives_a_restart_without_a_second_seed() {
        let (mut store, dir) = store("restart");
        assert!(store.seed_default().unwrap());
        let before = ids(&store);
        drop(store);
        let mut store = Store::open_locked(&dir.join("polymux.db")).unwrap();
        assert!(!store.seed_default().unwrap());
        assert_eq!(count(&store, "SELECT count(*) FROM agents"), 1);
        assert_eq!(ids(&store), before);
        // The blank prompt keeps the built-in instructions.
        let definition: String = store
            .0
            .query_row("SELECT data FROM agent_definitions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&definition).unwrap()["prompt"],
            ""
        );
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_profile_with_a_bot_is_not_seeded() {
        let (mut store, dir) = store("held");
        store
            .0
            .execute(
                "INSERT INTO agents(id,data) VALUES('b','{\"id\":\"b\"}')",
                [],
            )
            .unwrap();
        assert!(!store.seed_default().unwrap());
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn merge_drops_an_untouched_default_from_there() {
        let (mut here, here_dir) = store("here");
        let (mut there, there_dir) = store("there");
        here.seed_default().unwrap();
        there.seed_default().unwrap();
        there
            .0
            .execute_batch(
                "INSERT INTO agents(id,data) VALUES('b1','{\"id\":\"b1\",\"name\":\"Scout\"}');
                 INSERT INTO agent_definitions(agent_id,data) VALUES('b1','{\"agent\":{\"id\":\"b1\"}}');
                 INSERT INTO threads(id,agent_id) VALUES('b1','b1');
                 INSERT INTO thread_members(thread_id,agent_id,position) VALUES('b1','b1',0);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        let source = there_dir.join("polymux.db");
        let merged = here
            .merge(source.to_str().unwrap(), "Studio", "/old", "/new")
            .unwrap();
        assert_eq!((merged.bots, merged.chats), (1, 1));
        assert_eq!(
            count(
                &here,
                "SELECT count(*) FROM agents WHERE json_extract(data,'$.name')='Assistant'"
            ),
            1
        );
        assert_eq!(count(&here, "SELECT count(*) FROM agents"), 2);
        drop((here, there));
        std::fs::remove_dir_all(&here_dir).unwrap();
        std::fs::remove_dir_all(&there_dir).unwrap();
    }

    #[test]
    fn reads_a_sparse_default_as_untouched() {
        let avatar = serde_json::to_string(&default_avatar()).unwrap();
        // An older writer used its own field order and omitted empty ones.
        let agent = format!(
            r#"{{"id":"x","name":"Assistant","role":"","model":"","active":false,"avatar":{avatar}}}"#
        );
        let definition = format!(
            r#"{{"agent":{agent},"prompt":"","tools":["read","write","edit","bash","find","ls"]}}"#
        );
        assert!(untouched(&agent, &definition));
        assert!(!untouched(
            &agent.replace("Assistant", "Coach"),
            &definition
        ));
    }
}
