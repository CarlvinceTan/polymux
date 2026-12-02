use rusqlite::{Connection, OpenFlags};
use std::{path::Path, time::Duration};

const SEQUENCES: &str = "
UPDATE messages SET seq=COALESCE((SELECT min(e.seq) FROM events e WHERE e.thread_id=messages.thread_id AND json_extract(e.data,'$.messageID')=messages.id),seq);
UPDATE messages SET data=json_set(data,'$.seq',seq);
UPDATE events SET data=json_set(data,'$.message.seq',(SELECT m.seq FROM messages m WHERE m.id=json_extract(events.data,'$.message.id'))) WHERE json_type(data,'$.message')='object';
PRAGMA user_version=2;";

const GROUPS: &str = "
CREATE TABLE threads_next(id TEXT PRIMARY KEY, agent_id TEXT NOT NULL REFERENCES agents(id), title TEXT NOT NULL DEFAULT '', last_read_seq INTEGER NOT NULL DEFAULT 0, last_seq INTEGER NOT NULL DEFAULT 0);
INSERT INTO threads_next(id,agent_id,last_read_seq,last_seq) SELECT id,agent_id,last_read_seq,last_seq FROM threads;
DROP TABLE threads;
ALTER TABLE threads_next RENAME TO threads;
CREATE INDEX threads_agent ON threads(agent_id);
CREATE TABLE thread_members(thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, agent_id TEXT NOT NULL REFERENCES agents(id), position INTEGER NOT NULL, PRIMARY KEY(thread_id,agent_id), UNIQUE(thread_id,position));
INSERT INTO thread_members(thread_id,agent_id,position) SELECT id,agent_id,0 FROM threads;
CREATE TABLE group_sessions(thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, agent_id TEXT NOT NULL REFERENCES agents(id), path TEXT NOT NULL, PRIMARY KEY(thread_id,agent_id));
PRAGMA user_version=3;";

/// Applies the numbered v2 and v3 migrations to an existing server database.
/// This does not initialize a database or apply later migrations.
pub fn migrate_groups(file: &Path) -> rusqlite::Result<()> {
    let mut db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "foreign_keys", true)?;
    migrate(&mut db)
}

fn migrate(db: &mut Connection) -> rusqlite::Result<()> {
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version < 2 {
        db.execute_batch(SEQUENCES)?;
    }
    if version >= 3 {
        return Ok(());
    }
    db.pragma_update(None, "foreign_keys", false)?;
    let groups = (|| {
        let tx = db.transaction()?;
        tx.execute_batch(GROUPS)?;
        tx.commit()
    })();
    groups.and(db.pragma_update(None, "foreign_keys", true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_group_upgrade_rolls_back_and_restores_foreign_keys() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             PRAGMA user_version=2;
             CREATE TABLE threads(id TEXT PRIMARY KEY);
             INSERT INTO threads VALUES('kept');",
        )
        .unwrap();
        assert!(migrate(&mut db).is_err());
        let foreign_keys: i64 = db
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        let version: i64 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        let id: String = db
            .query_row("SELECT id FROM threads", [], |row| row.get(0))
            .unwrap();
        let temp: i64 = db
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name='threads_next'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            (foreign_keys, version, id.as_str(), temp),
            (1, 2, "kept", 0)
        );
    }
}
