//! Go's README activity kinds: the memory facts a bot saves and forgets, and the
//! skill and instructions files its file tools save.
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
        // Go's activityKinds: the verb and icon each kind shows.
        let (verb, icon) = match kind {
            "memory.saved" => ("Saved", "brain"),
            "memory.deleted" => ("Deleted", "brain"),
            "skill.saved" => ("Saved", "sparkles"),
            "skill.removed" => ("Removed", "sparkles"),
            "connector.added" => ("Connected", "powerplug"),
            "connector.removed" => ("Disconnected", "powerplug"),
            "instructions.updated" => ("Updated", "doc.text"),
            "device.added" => ("Connected", "desktopcomputer"),
            "device.removed" => ("Disconnected", "desktopcomputer"),
            _ => return Err(JournalError::Encode),
        };
        let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
        let label = bounded(&label, 160);
        let at = crate::clock::utc(&self.0)?;
        let payload = journal::Activity {
            kind,
            verb,
            object_id: id,
            object_label: &label,
            icon_or_agent_id: icon,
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
    fn appends_memory_and_file_activity_and_refuses_other_kinds() {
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

        store
            .activity("chat", "instructions.updated", "AGENTS.md", "AGENTS.md")
            .unwrap();
        let rows = store.event_records("chat", 0, 10).unwrap();
        let event: serde_json::Value = serde_json::from_str(&rows[1]).unwrap();
        assert_eq!(event["payload"]["kind"], "instructions.updated");
        assert_eq!(event["payload"]["verb"], "Updated");
        assert_eq!(event["payload"]["iconOrAgentID"], "doc.text");
        assert!(store.activity("chat", "task.created", "x", "y").is_err());
    }
}
