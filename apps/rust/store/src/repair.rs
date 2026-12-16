use crate::{JournalError, Message, MessageEvent, Store, journal};
use rusqlite::{OptionalExtension, params};

impl Store {
    /// Settles retained first-run choices and interrupted approvals.
    /// Crash recovery of work and run state is separate.
    pub fn repair_cards(&mut self) -> Result<(), JournalError> {
        self.close_focus()?;
        self.expire_approvals()
    }

    fn close_focus(&mut self) -> Result<(), JournalError> {
        let tx = self.0.transaction()?;
        let cards = {
            let mut query = tx.prepare(
                "SELECT data FROM messages
                 WHERE id LIKE 'focus:%' AND json_extract(data,'$.parts[0].kind')='choice'
                 AND json_extract(data,'$.parts[0].answerID') IS NULL",
            )?;
            let mut rows = query.query([])?;
            let mut cards = Vec::new();
            while let Some(row) = rows.next()? {
                cards.push(decode(&row.get::<_, String>(0)?)?);
            }
            cards
        };
        for mut card in cards {
            if let Some(first) = card.parts.as_mut().and_then(|parts| parts.first_mut()) {
                first.answer_id = Some("_dismissed".to_owned());
            }
            let event = MessageEvent {
                conversation_id: card.thread_id.clone(),
                kind: "message.start".to_owned(),
                message_id: Some(card.id.clone()),
                ..Default::default()
            };
            journal::append(&tx, event, Some(card))?;
        }
        tx.commit()?;
        Ok(())
    }

    fn expire_approvals(&mut self) -> Result<(), JournalError> {
        let cards = {
            let mut query = self.0.prepare(
                "SELECT id, thread_id FROM messages
                 WHERE json_extract(data,'$.parts[0].kind')='approval'
                 AND json_extract(data,'$.parts[0].approval.status')='pending'",
            )?;
            let rows = query.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (id, thread) in cards {
            self.expire_approval(&thread, &id)?;
        }
        Ok(())
    }

    fn expire_approval(&mut self, thread: &str, id: &str) -> Result<(), JournalError> {
        let tx = self.0.transaction()?;
        let Some(data) = tx
            .query_row(
                "SELECT data FROM messages WHERE id=? AND thread_id=? AND role='assistant'",
                params![id, thread],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(());
        };
        let mut card = decode(&data)?;
        let (Some(agent), Some([part])) = (&card.agent_id, card.parts.as_deref_mut()) else {
            return Ok(());
        };
        let Some(approval) = part.approval.as_mut() else {
            return Ok(());
        };
        if part.kind != "approval" || approval.status != "pending" {
            return Ok(());
        }
        approval.status = "expired".to_owned();
        let event = MessageEvent {
            conversation_id: thread.to_owned(),
            kind: "message.done".to_owned(),
            agent_id: Some(agent.clone()),
            ..Default::default()
        };
        journal::append(&tx, event, Some(card))?;
        tx.commit()?;
        Ok(())
    }
}

fn decode(raw: &str) -> Result<Message, JournalError> {
    serde_json::from_str(raw).map_err(JournalError::Decode)
}
