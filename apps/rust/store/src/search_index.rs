//! Search-index access: the worker queue, the corpus write, and the reads
//! behind the global search route.

use crate::{Attachment, JournalError, Message, MessageEvent, Store};
use rusqlite::{OptionalExtension, params};

/// The thread row Go's ThreadTitles gives the global search entity list.
pub struct SearchThread {
    pub id: String,
    pub agent_id: String,
    pub title: String,
    pub members: Vec<String>,
}

/// Go's store.Text: the searchable view of a message's parts.
pub fn corpus_text(message: &Message) -> String {
    let mut pieces: Vec<&str> = Vec::new();
    for part in message.parts.iter().flatten() {
        if let Some(text) = &part.text {
            pieces.push(text);
        }
        if let Some(attachment) = &part.attachment {
            pieces.push(&attachment.name);
            if let Some(text) = &attachment.extracted_text {
                pieces.push(text);
            }
        }
    }
    pieces.join("\n")
}

impl Store {
    /// The next messages to index, oldest first, as Go's batch selects them.
    pub fn pending_index(&self) -> Result<Vec<String>, JournalError> {
        self.0
            .prepare("SELECT data FROM messages WHERE indexing_state='pending' AND status IN ('done','error') ORDER BY rowid LIMIT 8")?
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|data| serde_json::from_str::<Message>(&data?).map(|message| message.id).map_err(JournalError::Decode))
            .collect()
    }

    /// Carries one message into the corpus, keyword side only, as Go's Ingest
    /// does while no embedding endpoint is configured.
    pub fn index_message(
        &mut self,
        id: &str,
        thread: &str,
        text: &str,
    ) -> Result<(), JournalError> {
        let tx = self.0.transaction()?;
        let live = tx
            .query_row("SELECT thread_id FROM messages WHERE id=?", [id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        if live.as_deref() != Some(thread) {
            return Err(JournalError::Conflict(id.to_owned()));
        }
        tx.execute("DELETE FROM messages_fts WHERE message_id=?", [id])?;
        tx.execute(
            "INSERT INTO messages_fts(message_id,thread_id,body) VALUES(?,?,?)",
            params![id, thread, text],
        )?;
        tx.execute(
            "INSERT INTO media_index(message_id,text) VALUES(?,?) ON CONFLICT(message_id) DO UPDATE SET text=excluded.text",
            params![id, text],
        )?;
        tx.execute("DELETE FROM media_vectors WHERE message_id=?", [id])?;
        tx.execute(
            "UPDATE messages SET indexing_state='ready' WHERE id=? AND thread_id=?",
            params![id, thread],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Parks a message the index could not carry, for a later retry.
    pub fn index_failed(&self, id: &str) -> Result<(), JournalError> {
        self.0.execute(
            "UPDATE messages SET indexing_state='error' WHERE id=?",
            [id],
        )?;
        Ok(())
    }

    /// Records an extracted attachment and tells the conversation, as Go's
    /// Prepare writes each extraction back.
    pub fn note_attachment(
        &mut self,
        attachment: &Attachment,
        event: MessageEvent,
        message: Message,
    ) -> Result<(), JournalError> {
        self.update_attachment(attachment)
            .map_err(|_| JournalError::Encode)?;
        let tx = self.0.transaction()?;
        crate::journal::append_waking(&tx, event, Some(message), Some(&self.2.events))?;
        tx.commit()?;
        Ok(())
    }

    pub fn message_by_id(&self, id: &str) -> Result<Option<Message>, JournalError> {
        self.0
            .query_row("SELECT data FROM messages WHERE id=?", [id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
            .map(|data| serde_json::from_str(&data).map_err(JournalError::Decode))
            .transpose()
    }

    pub fn message_index_state(&self, id: &str) -> Result<String, JournalError> {
        Ok(self.0.query_row(
            "SELECT indexing_state FROM messages WHERE id=?",
            [id],
            |row| row.get(0),
        )?)
    }

    /// Agent names and roles, as Go's Agents hands them to the entity list.
    pub fn search_agents(&self) -> Result<Vec<(String, String, String)>, JournalError> {
        let mut statement = self
            .0
            .prepare(
                "SELECT id,COALESCE(json_extract(data,'$.name'),''),COALESCE(json_extract(data,'$.role'),'') FROM agents",
            )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Threads in Go's ThreadTitles order, joined to their agent.
    pub fn search_threads(&self) -> Result<Vec<SearchThread>, JournalError> {
        let mut statement = self
            .0
            .prepare(
                "SELECT t.id,t.agent_id,COALESCE(NULLIF(t.title,''),json_extract(a.data,'$.name')),
                 (SELECT json_group_array(agent_id) FROM (SELECT agent_id FROM thread_members WHERE thread_id=t.id ORDER BY position))
                 FROM threads t JOIN agents a ON a.id=t.agent_id
                 ORDER BY t.pinned DESC,t.pin_order,CASE t.id WHEN 'assistant' THEN 0 ELSE 1 END,t.id",
            )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, agent_id, title, members) = row?;
            out.push(SearchThread {
                id,
                agent_id,
                title,
                members: serde_json::from_str(&members).map_err(JournalError::Decode)?,
            });
        }
        Ok(out)
    }

    /// The keyword half of Go's corpus: the same scoped FTS search, in the
    /// same order, with the same bare snippet around each match.
    pub fn search_lexical(
        &self,
        kind: &str,
        thread: &str,
        query: &str,
    ) -> Result<Vec<(String, String)>, JournalError> {
        let mut scope = "(?='' OR m.thread_id=?)".to_owned();
        match kind {
            "bots" | "conversations" => scope.push_str(" AND 0"),
            "media" | "files" => {
                let mut media =
                    "substr(json_extract(p.value,'$.attachment.mimeType'),1,6) IN ('image/','video/','audio/')".to_owned();
                if kind == "files" {
                    media = format!("NOT ({media})");
                }
                scope.push_str(&format!(
                    " AND EXISTS(SELECT 1 FROM json_each(m.data,'$.parts') p WHERE json_type(p.value,'$.attachment')='object' AND {media})"
                ));
            }
            _ => {}
        }
        let sql = format!(
            "SELECT message_id,snippet(messages_fts,2,'','','…',28)
             FROM messages_fts JOIN messages m ON m.id=message_id
             WHERE messages_fts MATCH ? AND {scope} ORDER BY bm25(messages_fts) LIMIT 80"
        );
        let mut statement = self.0.prepare(&sql)?;
        let rows = statement.query_map(params![query, thread, thread], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}
