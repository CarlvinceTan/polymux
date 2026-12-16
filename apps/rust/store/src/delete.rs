use crate::Store;
use crate::clock;
use crate::journal::JournalError;
use crate::recovery;
use crate::sections;
use rusqlite::{OptionalExtension, params};
use std::fmt;

/// Why a deletion stopped. `NotFound` and `NotGroup` map to HTTP answers; `Journal` is a fault.
#[derive(Debug)]
pub enum DeleteError {
    NotFound,
    NotGroup,
    Journal(JournalError),
}

impl fmt::Display for DeleteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("nothing to delete"),
            Self::NotGroup => f.write_str("not a group chat"),
            Self::Journal(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DeleteError {}

impl From<rusqlite::Error> for DeleteError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Journal(error.into())
    }
}

impl From<JournalError> for DeleteError {
    fn from(error: JournalError) -> Self {
        Self::Journal(error)
    }
}

impl From<crate::sections::SidebarError> for DeleteError {
    fn from(error: crate::sections::SidebarError) -> Self {
        match error {
            crate::sections::SidebarError::Db(error) => Self::Journal(error.into()),
            error => Self::Journal(JournalError::Conflict(error.to_string())),
        }
    }
}

impl Store {
    /// Deletes a bot: its chats and runs, its profile and credentials, and files queued in `cleanups`.
    pub fn delete_agent(&mut self, id: &str) -> Result<(), DeleteError> {
        let tx = self.recovery_tx()?;
        let before = sections::snapshot(&tx)?;
        recovery::close_peers_where(
            &tx,
            "SELECT data,input FROM deliveries WHERE (source_agent=? OR target_agent=?)
             AND json_extract(data,'$.status')='queued'",
            params![id, id],
        )?;
        for query in [
            "INSERT OR IGNORE INTO cleanups(kind,target) SELECT 'agent',id FROM agents WHERE id=?",
            "INSERT OR IGNORE INTO cleanups(kind,target) SELECT 'transcript',path FROM sessions WHERE agent_id=?",
            "INSERT OR IGNORE INTO cleanups(kind,target) SELECT 'transcript',path FROM group_sessions WHERE agent_id=?",
            "INSERT OR IGNORE INTO cleanups(kind,target) SELECT 'member',thread_id||'/'||agent_id FROM thread_members WHERE agent_id=? AND thread_id<>agent_id",
        ] {
            tx.execute(query, [id])?;
        }
        tx.execute("DELETE FROM group_sessions WHERE agent_id=?", [id])?;
        tx.execute("DELETE FROM thread_members WHERE agent_id=?", [id])?;
        tx.execute(
            "INSERT OR IGNORE INTO cleanups(kind,target)
             SELECT 'draft',id FROM threads t WHERE id<>?
             AND NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=t.id)",
            [id],
        )?;
        tx.execute(
            "UPDATE threads SET agent_id=(SELECT agent_id FROM thread_members WHERE thread_id=threads.id ORDER BY position LIMIT 1)
             WHERE id<>agent_id AND agent_id=? AND EXISTS(SELECT 1 FROM thread_members WHERE thread_id=threads.id)",
            [id],
        )?;
        let (attachments, files) = owned_attachments(
            &tx,
            "SELECT a.id,a.path FROM attachments a
             WHERE EXISTS(SELECT 1 FROM messages m, json_each(m.data,'$.parts') p
               WHERE m.thread_id IN(SELECT t.id FROM threads t WHERE t.id=?1
                 OR NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=t.id))
                 AND json_extract(p.value,'$.attachment.id')=a.id)
             AND NOT EXISTS(SELECT 1 FROM messages m, json_each(m.data,'$.parts') p
               WHERE m.thread_id NOT IN(SELECT t.id FROM threads t WHERE t.id=?1
                 OR NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=t.id))
                 AND json_extract(p.value,'$.attachment.id')=a.id)",
            params![id],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO deleted_agents(id,deleted_at) SELECT id,? FROM agents WHERE id=?",
            params![clock::utc_nanos(&tx)?, id],
        )?;
        for query in [
            "DELETE FROM runs WHERE thread_id IN(SELECT t.id FROM threads t WHERE t.id=? OR NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=t.id))",
            "DELETE FROM jobs WHERE thread_id IN(SELECT t.id FROM threads t WHERE t.id=? OR NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=t.id))",
            "DELETE FROM media_vectors WHERE thread_id IN(SELECT t.id FROM threads t WHERE t.id=? OR NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=t.id))",
            "DELETE FROM media_index WHERE message_id IN(SELECT m.id FROM messages m JOIN threads t ON t.id=m.thread_id WHERE t.id=? OR NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=t.id))",
            "DELETE FROM messages_fts WHERE thread_id IN(SELECT t.id FROM threads t WHERE t.id=? OR NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=t.id))",
            "DELETE FROM events WHERE thread_id IN(SELECT t.id FROM threads t WHERE t.id=? OR NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=t.id))",
            "DELETE FROM messages WHERE thread_id IN(SELECT t.id FROM threads t WHERE t.id=? OR NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=t.id))",
            "DELETE FROM threads WHERE id=? OR NOT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=threads.id)",
            "DELETE FROM sessions WHERE agent_id=?",
            "DELETE FROM agent_definitions WHERE agent_id=?",
            "DELETE FROM agents WHERE id=?",
        ] {
            tx.execute(query, [id])?;
        }
        release(&tx, &attachments, &files)?;
        let changed = sections::sidebar_commit(&tx, before, None, &[])?;
        tx.commit()?;
        self.wake_sidebar(&changed);
        Ok(())
    }

    /// Deletes a group chat with its sessions, notices and deliveries. Members stay.
    pub fn delete_group(&mut self, id: &str) -> Result<(), DeleteError> {
        let tx = self.recovery_tx()?;
        let before = sections::snapshot(&tx)?;
        let agent: Option<String> = tx
            .query_row("SELECT agent_id FROM threads WHERE id=?", [id], |row| {
                row.get(0)
            })
            .optional()?;
        match agent {
            None => return Err(DeleteError::NotFound),
            Some(agent) if agent == id => return Err(DeleteError::NotGroup),
            Some(_) => {}
        }
        recovery::close_peers_where(
            &tx,
            "SELECT data,input FROM deliveries WHERE thread_id=?
             AND json_extract(data,'$.status')='queued'",
            [id],
        )?;
        let (attachments, files) = owned_attachments(
            &tx,
            "SELECT a.id,a.path FROM attachments a
             WHERE EXISTS(SELECT 1 FROM messages m, json_each(m.data,'$.parts') p
               WHERE m.thread_id=?1 AND json_extract(p.value,'$.attachment.id')=a.id)
             AND NOT EXISTS(SELECT 1 FROM messages m, json_each(m.data,'$.parts') p
               WHERE m.thread_id<>?1 AND json_extract(p.value,'$.attachment.id')=a.id)",
            params![id],
        )?;
        for query in [
            "INSERT OR IGNORE INTO cleanups(kind,target) VALUES('group',?)",
            "INSERT OR IGNORE INTO cleanups(kind,target) SELECT 'transcript',path FROM group_sessions WHERE thread_id=?",
            "DELETE FROM runs WHERE thread_id=?",
            "DELETE FROM jobs WHERE thread_id=?",
            "DELETE FROM media_vectors WHERE thread_id=?",
            "DELETE FROM media_index WHERE message_id IN(SELECT id FROM messages WHERE thread_id=?)",
            "DELETE FROM messages_fts WHERE thread_id=?",
            "DELETE FROM events WHERE thread_id=?",
            "DELETE FROM messages WHERE thread_id=?",
            "DELETE FROM threads WHERE id=?",
        ] {
            tx.execute(query, [id])?;
        }
        release(&tx, &attachments, &files)?;
        let changed = sections::sidebar_commit(&tx, before, None, &[])?;
        tx.commit()?;
        self.wake_sidebar(&changed);
        Ok(())
    }

    /// The threads an agent appears in: its own chat plus the groups it joined.
    /// The agents in a thread's membership, which a group deletion retires the checkouts of.
    pub fn thread_agents(&self, thread: &str) -> rusqlite::Result<Vec<String>> {
        let mut query = self
            .0
            .prepare("SELECT agent_id FROM thread_members WHERE thread_id=? ORDER BY position")?;
        query.query_map([thread], |row| row.get(0))?.collect()
    }

    pub fn agent_threads(&self, agent: &str) -> rusqlite::Result<Vec<String>> {
        let mut query = self.0.prepare(
            "SELECT id FROM threads WHERE agent_id=?1
             UNION SELECT thread_id FROM thread_members WHERE agent_id=?1 ORDER BY 1",
        )?;
        query.query_map([agent], |row| row.get(0))?.collect()
    }

    /// Forgets one owner's stored credentials, as deleting the owner does. The credentials table
    /// belongs to the secrets store, so it is absent when no secrets store was ever opened here.
    pub fn drop_credentials(&mut self, owner: &str) -> rusqlite::Result<()> {
        let held: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='credentials')",
            [],
            |row| row.get(0),
        )?;
        if held {
            self.0
                .execute("DELETE FROM credentials WHERE owner=?", [owner])?;
        }
        Ok(())
    }
}

/// Lists attachments only the selected threads reference, as `(id, path)` pairs.
fn owned_attachments(
    tx: &rusqlite::Transaction<'_>,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<(Vec<String>, Vec<String>), rusqlite::Error> {
    let mut query = tx.prepare(sql)?;
    let mut rows = query.query(params)?;
    let mut attachments = Vec::new();
    let mut files = Vec::new();
    while let Some(row) = rows.next()? {
        attachments.push(row.get(0)?);
        files.push(row.get(1)?);
    }
    Ok((attachments, files))
}

/// Drops rows for attachments nothing keeps, and queues their files for the sweeper.
fn release(
    tx: &rusqlite::Transaction<'_>,
    attachments: &[String],
    files: &[String],
) -> Result<(), rusqlite::Error> {
    for attachment in attachments {
        tx.execute("DELETE FROM attachments WHERE id=?", [attachment])?;
    }
    for file in files {
        tx.execute(
            "INSERT OR IGNORE INTO cleanups(kind,target) VALUES('attachment',?)",
            [file],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fresh() -> Store {
        let db = crate::migrate::open_schema(Path::new(":memory:")).unwrap();
        Store::new(db)
    }

    fn seeded() -> Store {
        let mut store = fresh();
        for query in [
            "INSERT INTO agents(id,data) VALUES('bot','{\"id\":\"bot\"}'),('keeper','{\"id\":\"keeper\"}')",
            "INSERT INTO agent_definitions(agent_id,data) VALUES('bot','{}')",
            "INSERT INTO sessions(agent_id,path) VALUES('bot','/home/bot.jsonl')",
            "INSERT INTO threads(id,agent_id) VALUES('bot','bot'),('team','bot'),('solo','keeper'),('empty','keeper')",
            "INSERT INTO thread_members(thread_id,agent_id,position) VALUES('bot','bot',0),('team','bot',0),('team','keeper',1),('solo','keeper',0)",
            "INSERT INTO group_sessions(thread_id,agent_id,path) VALUES('team','bot','/home/team-bot.jsonl'),('team','keeper','/home/team-keeper.jsonl')",
            "INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m1','team',1,'assistant','done','{\"parts\":[{\"attachment\":{\"id\":\"att1\"}},{\"attachment\":{\"id\":\"att2\"}}]}')",
            "INSERT INTO attachments(id,data,path) VALUES('att1','{}','/home/attachments/att1'),('att2','{}','/home/attachments/att2')",
            "INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m2','solo',1,'assistant','done','{\"parts\":[{\"attachment\":{\"id\":\"att2\"}}]}')",
        ] {
            store.0.execute_batch(query).unwrap();
        }
        store
    }

    fn rows(store: &Store, sql: &str) -> Vec<String> {
        let mut query = store.0.prepare(sql).unwrap();
        let found: Vec<String> = query
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        found
    }

    #[test]
    fn delete_agent_clears_profile_chats_and_files() {
        let mut store = seeded();
        store.delete_agent("bot").unwrap();
        assert_eq!(
            rows(&store, "SELECT id FROM agents ORDER BY id"),
            ["keeper"]
        );
        assert_eq!(rows(&store, "SELECT id FROM deleted_agents"), ["bot"]);
        assert_eq!(
            rows(&store, "SELECT id||'|'||agent_id FROM threads ORDER BY id"),
            ["solo|keeper", "team|keeper"]
        );
        assert!(rows(&store, "SELECT agent_id FROM sessions").is_empty());
        assert_eq!(
            rows(
                &store,
                "SELECT agent_id FROM group_sessions ORDER BY agent_id"
            ),
            ["keeper"]
        );
        assert_eq!(
            rows(&store, "SELECT id FROM messages ORDER BY id"),
            ["m1", "m2"]
        );
        assert_eq!(
            rows(&store, "SELECT id FROM attachments ORDER BY id"),
            ["att1", "att2"]
        );
        let mut queued = rows(
            &store,
            "SELECT kind||'/'||target FROM cleanups ORDER BY kind,target",
        );
        queued.sort();
        assert_eq!(
            queued,
            [
                "agent/bot",
                "draft/empty",
                "member/team/bot",
                "transcript//home/bot.jsonl",
                "transcript//home/team-bot.jsonl",
            ]
        );
    }

    #[test]
    fn deleting_a_second_time_only_sweeps_orphan_chats() {
        let mut store = seeded();
        store.delete_agent("ghost").unwrap();
        assert_eq!(
            rows(&store, "SELECT id FROM threads ORDER BY id"),
            ["bot", "solo", "team"]
        );
        assert_eq!(
            rows(&store, "SELECT kind||'/'||target FROM cleanups"),
            ["draft/empty"]
        );
    }

    #[test]
    fn delete_group_keeps_members_and_shared_files() {
        let mut store = seeded();
        assert!(matches!(
            store.delete_group("bot").unwrap_err(),
            DeleteError::NotGroup
        ));
        assert!(matches!(
            store.delete_group("nobody").unwrap_err(),
            DeleteError::NotFound
        ));
        store.delete_group("team").unwrap();
        assert_eq!(
            rows(&store, "SELECT id FROM threads ORDER BY id"),
            ["bot", "empty", "solo"]
        );
        assert_eq!(
            rows(&store, "SELECT id FROM agents ORDER BY id"),
            ["bot", "keeper"]
        );
        assert_eq!(rows(&store, "SELECT id FROM messages ORDER BY id"), ["m2"]);
        assert_eq!(rows(&store, "SELECT id FROM attachments"), ["att2"]);
        assert_eq!(
            rows(
                &store,
                "SELECT kind||'/'||target FROM cleanups ORDER BY kind,target",
            ),
            [
                "attachment//home/attachments/att1",
                "group/team",
                "transcript//home/team-bot.jsonl",
                "transcript//home/team-keeper.jsonl",
            ]
        );
    }
}
