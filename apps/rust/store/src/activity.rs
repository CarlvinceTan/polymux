//! Go's README activity kinds: the memory facts a bot saves and forgets.
use crate::journal;
use crate::{JournalError, Store};

impl Store {
    /// Go's `Activity`: append one activity event to a conversation.
    pub fn activity(
        &mut self,
        thread: &str,
        kind: &str,
        id: &str,
        label: &str,
    ) -> Result<(), JournalError> {
        let style = match kind {
            "memory.saved" => "Saved",
            "memory.deleted" => "Deleted",
            _ => return Err(JournalError::Encode),
        };
        let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
        let label = bounded(&label, 160);
        let at = crate::clock::utc(&self.0)?;
        let payload = journal::Activity {
            kind,
            verb: style,
            object_id: id,
            object_label: &label,
            icon_or_agent_id: "brain",
            at: &at,
        };
        let tx = self.0.transaction()?;
        journal::append_activity(&tx, Some(&self.2.events), thread, &payload)?;
        tx.commit()?;
        Ok(())
    }
}

// bounded mirrors Go's boundedText: one spaced line, cut at a character boundary.
fn bounded(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_brain_activity_and_refuses_other_kinds() {
        let mut store = Store::new(rusqlite::Connection::open_in_memory().unwrap());
        store
            .0
            .execute_batch(
                "CREATE TABLE threads(id TEXT PRIMARY KEY,last_seq INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE events(thread_id TEXT,seq INTEGER,data TEXT);
                 INSERT INTO threads(id) VALUES('chat');",
            )
            .unwrap();
        store
            .activity("chat", "memory.saved", "tea", "Prefers  green tea.")
            .unwrap();
        let rows = store.event_records("chat", 0, 10).unwrap();
        assert_eq!(rows.len(), 1);
        let event: serde_json::Value = serde_json::from_str(&rows[0]).unwrap();
        assert_eq!(event["type"], "activity");
        assert_eq!(event["agentID"], "chat");
        assert_eq!(event["payload"]["kind"], "memory.saved");
        assert_eq!(event["payload"]["verb"], "Saved");
        assert_eq!(event["payload"]["objectID"], "tea");
        assert_eq!(event["payload"]["objectLabel"], "Prefers green tea.");
        assert_eq!(event["payload"]["iconOrAgentID"], "brain");
        assert!(store.activity("chat", "skill.saved", "x", "y").is_err());
    }
}
