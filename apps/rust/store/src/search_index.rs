//! Search-index access: the worker queue, the corpus write, and the reads
//! behind the global search route.

use crate::{Attachment, JournalError, Message, MessageEvent, Store, vector};
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;

/// The thread row Go's ThreadTitles gives the global search entity list.
pub struct SearchThread {
    pub id: String,
    pub agent_id: String,
    pub title: String,
    pub members: Vec<String>,
}

/// One searchable chat or bot, as Go's `Index.entities` builds it. The index
/// writes `body` as the entity's vector text and the search route filters
/// stored vectors against it, so both read the entity from here.
pub struct SearchEntity {
    pub id: String,
    pub kind: &'static str,
    pub title: String,
    pub snippet: String,
    pub thread_id: String,
    pub agent_id: String,
    pub body: String,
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
        let live = live_thread(&tx, id)?;
        if live.as_deref() != Some(thread) {
            return Err(JournalError::Conflict(id.to_owned()));
        }
        write_text(&tx, id, thread, text)?;
        tx.execute("DELETE FROM media_vectors WHERE message_id=?", [id])?;
        tx.execute(
            "UPDATE messages SET indexing_state='ready' WHERE id=? AND thread_id=?",
            params![id, thread],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Writes the keyword side of one message, as Go's Ingest commits it before
    /// it asks the endpoint for an embedding.
    pub fn index_text(&mut self, id: &str, thread: &str, text: &str) -> Result<(), JournalError> {
        let tx = self.0.transaction()?;
        let live = live_thread(&tx, id)?;
        if live.as_deref() != Some(thread) {
            return Err(JournalError::Conflict(id.to_owned()));
        }
        write_text(&tx, id, thread, text)?;
        tx.commit()?;
        Ok(())
    }

    /// Stores a message's vector and marks it ready, as Go's Ingest does once
    /// the embedding came back. A message that left its chat is never marked.
    pub fn index_vector(
        &mut self,
        id: &str,
        thread: &str,
        values: &[f32],
        model: &str,
    ) -> Result<(), JournalError> {
        let tx = self.0.transaction()?;
        let live = live_thread(&tx, id)?;
        if live.as_deref() != Some(thread) {
            return Err(JournalError::Conflict(id.to_owned()));
        }
        tx.execute(
            "INSERT INTO media_vectors(message_id,thread_id,embedding,model) VALUES(?,?,?,?) ON CONFLICT(message_id) DO UPDATE SET embedding=excluded.embedding,model=excluded.model",
            params![id, thread, vector::float_blob(values), model],
        )?;
        tx.execute(
            "UPDATE messages SET indexing_state='ready' WHERE id=?",
            [id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Queues keyword-only and failed rows once an embedding backend is
    /// configured, as Go's PrepareSemantic does.
    pub fn prepare_semantic(&self) -> Result<(), JournalError> {
        self.0.execute(
            "UPDATE messages SET indexing_state='pending'
             WHERE indexing_state='error'
             OR (indexing_state='ready' AND NOT EXISTS (SELECT 1 FROM media_vectors WHERE message_id=messages.id))",
            [],
        )?;
        Ok(())
    }

    /// Drops entity rows of another model and queues messages holding a vector
    /// of another model, in one transaction as Go's reindex does.
    pub fn reindex_stale(&mut self, model: &str) -> Result<(), JournalError> {
        let tx = self.0.transaction()?;
        tx.execute("DELETE FROM search_entities WHERE model<>?", [model])?;
        tx.execute(
            "UPDATE messages SET indexing_state='pending'
             WHERE id IN (SELECT message_id FROM media_vectors WHERE model<>?)",
            [model],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Requeues failed rows once nothing is left to index, as Go's retry does.
    pub fn retry_errors(&self) -> Result<(), JournalError> {
        self.0.execute(
            "UPDATE messages SET indexing_state='pending'
             WHERE indexing_state='error' AND NOT EXISTS (
                SELECT 1 FROM messages WHERE indexing_state='pending' AND status IN ('done','error'))",
            [],
        )?;
        Ok(())
    }

    /// Every stored entity body, as Go's entityBodies.
    pub fn entity_bodies(&self) -> Result<HashMap<String, String>, JournalError> {
        let mut statement = self.0.prepare("SELECT id,body FROM search_entities")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, body) = row?;
            out.insert(id, body);
        }
        Ok(out)
    }

    /// Writes one entity vector, but only while its thread lives: a deleted
    /// conversation must not be recreated by an in-flight embedding.
    pub fn upsert_entity(
        &self,
        id: &str,
        thread: &str,
        body: &str,
        values: &[f32],
        model: &str,
    ) -> Result<(), JournalError> {
        self.0.execute(
            "INSERT INTO search_entities(id,thread_id,body,embedding,model)
             SELECT ?,id,?,?,? FROM threads WHERE id=?
             ON CONFLICT(id) DO UPDATE SET body=excluded.body,embedding=excluded.embedding,model=excluded.model",
            params![id, body, vector::float_blob(values), model, thread],
        )?;
        Ok(())
    }

    /// Chat and bot vectors of one model, nearest first, as Go's entityRanks
    /// selects them before the live-body filter.
    pub fn search_entity_ranks(
        &self,
        model: &str,
        values: &[f32],
    ) -> Result<Vec<(String, String, f64)>, JournalError> {
        let blob = vector::float_blob(values);
        let mut statement = self.0.prepare(
            "SELECT id,body,vec_distance_cosine(embedding,?) FROM search_entities
             WHERE model=? ORDER BY vec_distance_cosine(embedding,?), rowid",
        )?;
        let rows = statement.query_map(params![&blob, model, &blob], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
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
        let tx = self.0.transaction()?;
        crate::attachments::update(&tx, attachment).map_err(|_| JournalError::Encode)?;
        let event = crate::journal::append(&tx, event, Some(message))?;
        tx.commit()?;
        self.2.events.notify(&event.conversation_id);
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
        let scope = scope(kind);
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

    /// The vector half of Go's corpus for messages, nearest first in the same
    /// scope the keyword half applies.
    pub fn search_vectors(
        &self,
        kind: &str,
        thread: &str,
        values: &[f32],
        model: &str,
    ) -> Result<Vec<(String, f64)>, JournalError> {
        let scope = scope(kind);
        let blob = vector::float_blob(values);
        let sql = format!(
            "SELECT message_id,vec_distance_cosine(embedding,?)
             FROM media_vectors JOIN messages m ON m.id=message_id
             WHERE {scope} AND model=?
             ORDER BY vec_distance_cosine(embedding,?) LIMIT 80"
        );
        let mut statement = self.0.prepare(&sql)?;
        let rows = statement.query_map(params![&blob, thread, thread, model, &blob], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Every chat and bot the search page lists, as Go's `Index.entities`
    /// builds them: one per conversation, plus one per bot's own chat.
    pub fn search_entities(&self) -> Result<Vec<SearchEntity>, JournalError> {
        let agents = self.search_agents()?;
        let names: HashMap<&str, (&str, &str)> = agents
            .iter()
            .map(|(id, name, role)| (id.as_str(), (name.as_str(), role.as_str())))
            .collect();
        let mut out = Vec::new();
        for thread in self.search_threads()? {
            let snippet = thread
                .members
                .iter()
                .map(|member| names.get(member.as_str()).map_or("", |agent| agent.0))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(SearchEntity {
                id: format!("conversation/{}", thread.id),
                kind: "conversations",
                title: thread.title.clone(),
                snippet: snippet.clone(),
                thread_id: thread.id.clone(),
                agent_id: thread.agent_id.clone(),
                body: format!("{}\n{}", thread.title, snippet),
            });
            if thread.id != thread.agent_id {
                continue;
            }
            let (name, role) = names
                .get(thread.agent_id.as_str())
                .copied()
                .unwrap_or_default();
            out.push(SearchEntity {
                id: format!("bot/{}", thread.agent_id),
                kind: "bots",
                title: name.to_owned(),
                snippet: role.to_owned(),
                thread_id: thread.id.clone(),
                agent_id: thread.agent_id.clone(),
                body: format!("{name}\n{role}"),
            });
        }
        Ok(out)
    }
}

/// The access scope both halves of one corpus query share, as Go's
/// `searchScope.predicate` writes it.
fn scope(kind: &str) -> String {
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
    scope
}

fn live_thread(tx: &rusqlite::Transaction<'_>, id: &str) -> rusqlite::Result<Option<String>> {
    tx.query_row("SELECT thread_id FROM messages WHERE id=?", [id], |row| {
        row.get::<_, String>(0)
    })
    .optional()
}

fn write_text(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    thread: &str,
    text: &str,
) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM messages_fts WHERE message_id=?", [id])?;
    tx.execute(
        "INSERT INTO messages_fts(message_id,thread_id,body) VALUES(?,?,?)",
        params![id, thread, text],
    )?;
    tx.execute(
        "INSERT INTO media_index(message_id,text) VALUES(?,?) ON CONFLICT(message_id) DO UPDATE SET text=excluded.text",
        params![id, text],
    )?;
    Ok(())
}

#[test]
fn attachment_and_message_retry_together_after_journal_failure() {
    use crate::Part;
    let dir = std::env::temp_dir().join(format!("attachment-retry-{}", crate::new_id()));
    let file = dir.join("polymux.db");
    let mut store = Store::open(&file).unwrap();
    store.seed_default().unwrap();
    let thread = store.agents().unwrap()[0].id().to_owned();
    let mut item = Attachment {
        id: "file".into(),
        indexing_state: "pending".into(),
        ..Default::default()
    };
    store.insert_attachment(&item, "file.txt").unwrap();
    let mut message = store
        .post_message(Message {
            id: "m".into(),
            thread_id: thread.clone(),
            agent_id: Some(thread.clone()),
            role: "assistant".into(),
            status: "done".into(),
            created_at: store.timestamp().unwrap(),
            parts: Some(vec![Part {
                kind: "attachment".into(),
                attachment: Some(item.clone()),
                ..Default::default()
            }]),
            ..Default::default()
        })
        .unwrap();
    let before = store.event_records(&thread, 0, 10).unwrap();
    item.indexing_state = "ready".into();
    item.extracted_text = Some("indexed".into());
    message.parts.as_mut().unwrap()[0].attachment = Some(item.clone());
    let event = || MessageEvent {
        kind: "message.attachment".into(),
        conversation_id: thread.clone(),
        message_id: Some(message.id.clone()),
        attachment: Some(item.clone()),
        ..Default::default()
    };
    store
        .0
        .execute_batch(
            "CREATE TEMP TRIGGER fail_append BEFORE INSERT ON events
        BEGIN SELECT RAISE(ABORT,'journal failed'); END",
        )
        .unwrap();
    let wake = store.thread_changed(&thread);
    assert!(
        store
            .note_attachment(&item, event(), message.clone())
            .is_err()
    );
    assert!(!wake.wait(std::time::Duration::ZERO));
    drop(store);

    let check = |store: &Store, status: &str| {
        let row = store.attachment("file").unwrap().0;
        let saved = store.message_by_id("m").unwrap().unwrap();
        assert_eq!(row.indexing_state, status);
        assert_eq!(saved.parts.unwrap()[0].attachment.as_ref(), Some(&row));
    };
    let mut store = Store::open(&file).unwrap();
    check(&store, "pending");
    assert_eq!(store.event_records(&thread, 0, 10).unwrap(), before);
    let wake = store.thread_changed(&thread);
    store.note_attachment(&item, event(), message).unwrap();
    assert!(wake.wait(std::time::Duration::ZERO));
    drop(store);
    let store = Store::open(&file).unwrap();
    check(&store, "ready");
    assert_eq!(
        store.event_records(&thread, 0, 10).unwrap().len(),
        before.len() + 1
    );
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}
