//! Go's `triggers` table: a source binding a trusted watcher posts events to.
use crate::{JournalError, Store};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Trigger {
    pub id: String,
    #[serde(rename = "agentID")]
    pub agent_id: String,
    pub source: String,
    pub prompt: String,
    pub enabled: bool,
}

#[derive(Debug)]
pub enum TriggerError {
    /// Go's `ErrTrigger`: a bad binding.
    Invalid,
    /// Go's `ErrMembers`: the ID belongs to another bot.
    Owned,
    /// A database failure, which Go answers with 500.
    Failed,
}

impl From<rusqlite::Error> for TriggerError {
    fn from(_: rusqlite::Error) -> Self {
        TriggerError::Failed
    }
}

impl From<JournalError> for TriggerError {
    fn from(_: JournalError) -> Self {
        TriggerError::Failed
    }
}

impl Store {
    /// Go's `SaveTrigger`: validation, the owner check, the 32-binding cap, upsert.
    pub fn save_trigger(&mut self, trigger: &Trigger) -> Result<(), TriggerError> {
        if trigger.id.trim().is_empty()
            || trigger.id.len() > 128
            || trigger.source.trim().is_empty()
            || trigger.source.len() > 128
            || trigger.prompt.trim().is_empty()
            || trigger.prompt.len() > 4096
        {
            return Err(TriggerError::Invalid);
        }
        let tx = self.0.transaction()?;
        let owner: Option<String> = tx
            .query_row(
                "SELECT agent_id FROM triggers WHERE id=?",
                [&trigger.id],
                |row| row.get(0),
            )
            .optional()?;
        if owner.is_some_and(|owner| owner != trigger.agent_id) {
            return Err(TriggerError::Owned);
        }
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM triggers WHERE agent_id=? AND id!=?",
            params![trigger.agent_id, trigger.id],
            |row| row.get(0),
        )?;
        if count >= 32 {
            return Err(TriggerError::Invalid);
        }
        tx.execute(
            "INSERT INTO triggers(id,agent_id,data) VALUES(?,?,?)
             ON CONFLICT(id) DO UPDATE SET data=excluded.data",
            params![
                trigger.id,
                trigger.agent_id,
                polymux_settings::to_json(trigger).ok_or(TriggerError::Failed)?
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Go's `Triggers`: this bot's bindings by ID.
    pub fn triggers(&self, agent: &str) -> rusqlite::Result<Vec<Trigger>> {
        let mut query = self
            .0
            .prepare("SELECT data FROM triggers WHERE agent_id=? ORDER BY id")?;
        query
            .query_map([agent], |row| row.get::<_, String>(0))?
            .map(|data| serde_json::from_str(&data?).map_err(|_| rusqlite::Error::InvalidQuery))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        let mut store = Store::new(rusqlite::Connection::open_in_memory().unwrap());
        store
            .0
            .execute_batch(
                "CREATE TABLE agents(id TEXT PRIMARY KEY,data TEXT);
                 CREATE TABLE triggers(id TEXT PRIMARY KEY,agent_id TEXT NOT NULL,data TEXT NOT NULL);
                 INSERT INTO agents VALUES('a','{\"id\":\"a\"}'),('b','{\"id\":\"b\"}');",
            )
            .unwrap();
        store
    }

    fn trigger(id: &str, agent: &str) -> Trigger {
        Trigger {
            id: id.into(),
            agent_id: agent.into(),
            source: "webhook".into(),
            prompt: "Ship it.".into(),
            enabled: true,
        }
    }

    #[test]
    fn saves_lists_and_replaces_a_binding() {
        let mut store = store();
        let mut first = trigger("t1", "a");
        store.save_trigger(&first).unwrap();
        first.enabled = false;
        store.save_trigger(&first).unwrap();
        assert_eq!(store.triggers("a").unwrap(), vec![first]);
        assert!(store.triggers("b").unwrap().is_empty());
    }

    #[test]
    fn refuses_bad_bindings_another_owner_and_the_cap() {
        let mut store = store();
        for (bad, why) in [
            (trigger("", "a"), "empty id"),
            (trigger(&"x".repeat(129), "a"), "long id"),
            (trigger("t", "a"), "fine"),
        ] {
            let saved = store.save_trigger(&bad);
            if why == "fine" {
                assert!(saved.is_ok());
            } else {
                assert!(matches!(saved, Err(TriggerError::Invalid)), "{why}");
            }
        }
        let mut blank = trigger("blank", "a");
        blank.source = " ".into();
        assert!(matches!(
            store.save_trigger(&blank),
            Err(TriggerError::Invalid)
        ));
        assert!(matches!(
            store.save_trigger(&trigger("t", "b")),
            Err(TriggerError::Owned)
        ));
        // "t" took one slot, so 31 more fill the cap of 32.
        for n in 0..31 {
            store
                .save_trigger(&trigger(&format!("cap{n}"), "a"))
                .unwrap();
        }
        assert!(matches!(
            store.save_trigger(&trigger("over", "a")),
            Err(TriggerError::Invalid)
        ));
        // Replacing a binding that already counts is still allowed.
        store.save_trigger(&trigger("cap0", "a")).unwrap();
    }
}
