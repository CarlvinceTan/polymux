use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use std::{path::Path, time::Duration};

mod notices;
mod schema;
pub use schema::migrate_schema;
#[cfg(test)]
pub(crate) use schema::open_schema;
pub(crate) use schema::open_schema_with;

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

const EXECUTION: &str = "
ALTER TABLE threads ADD COLUMN lead_agent_id TEXT NOT NULL DEFAULT '';
UPDATE threads SET lead_agent_id=agent_id;
CREATE TABLE jobs_next(id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, request TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued', input TEXT);
INSERT INTO jobs_next(id,thread_id,request,state) SELECT id,thread_id,request,state FROM jobs ORDER BY rowid;
DROP TABLE jobs;
ALTER TABLE jobs_next RENAME TO jobs;
CREATE INDEX jobs_queue ON jobs(thread_id,state);
CREATE TABLE runs(id TEXT PRIMARY KEY, job_id TEXT NOT NULL, thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, agent_id TEXT NOT NULL, status TEXT NOT NULL, data TEXT NOT NULL);
CREATE INDEX runs_scope ON runs(thread_id,agent_id,status);
CREATE INDEX runs_job ON runs(job_id);
CREATE TABLE deliveries(id TEXT PRIMARY KEY, source_agent TEXT NOT NULL, target_agent TEXT NOT NULL, thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, data TEXT NOT NULL, input TEXT NOT NULL);
PRAGMA user_version=4;";

/// Applies v2 through v4 and the inbox backfill to an existing server database.
/// This does not initialize a database or apply later migrations.
pub fn upgrade_legacy(file: &Path) -> rusqlite::Result<()> {
    let mut db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_secs(5))?;
    crate::wal::durable_sync(&db)?;
    db.pragma_update(None, "foreign_keys", true)?;
    migrate(&mut db)
}

/// Runs a schema step as one transaction: it lands whole, and a durable connection syncs once, not per statement.
pub(crate) fn atomic<T>(
    db: &Connection,
    step: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let value = step(&tx)?;
    tx.commit()?;
    Ok(value)
}

fn migrate(db: &mut Connection) -> rusqlite::Result<()> {
    if version(db)? < 2 {
        atomic(db, |db| db.execute_batch(SEQUENCES))?;
    }
    if version(db)? < 3 {
        migrate_groups(db)?;
    }
    if version(db)? < 4 {
        let tx = db.transaction()?;
        tx.execute_batch(EXECUTION)?;
        tx.commit()?;
    }
    migrate_inbox(db)
}

fn version(db: &Connection) -> rusqlite::Result<i64> {
    db.pragma_query_value(None, "user_version", |row| row.get(0))
}

fn migrate_groups(db: &mut Connection) -> rusqlite::Result<()> {
    db.pragma_update(None, "foreign_keys", false)?;
    let groups = (|| {
        let tx = db.transaction()?;
        tx.execute_batch(GROUPS)?;
        tx.commit()
    })();
    groups.and(db.pragma_update(None, "foreign_keys", true))
}

fn has_column(db: &Connection, table: &str, name: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?) WHERE name=?)",
        [table, name],
        |row| row.get(0),
    )
}

fn migrate_inbox(db: &Connection) -> rusqlite::Result<()> {
    let delivery = has_column(db, "jobs", "delivery")?;
    let sequence = has_column(db, "jobs", "enqueued_seq")?;
    if delivery && sequence {
        return Ok(());
    }
    atomic(db, |db| {
        if !delivery {
            db.execute_batch("ALTER TABLE jobs ADD COLUMN delivery TEXT NOT NULL DEFAULT 'queue'")?;
        }
        if !sequence {
            db.execute_batch("ALTER TABLE jobs ADD COLUMN enqueued_seq INTEGER")?;
        }
        db.execute_batch(
            "UPDATE jobs SET delivery = CASE WHEN state='steer' THEN 'steer' ELSE 'queue' END;
         UPDATE jobs SET enqueued_seq = rowid;
         CREATE UNIQUE INDEX IF NOT EXISTS jobs_inbox_seq ON jobs(thread_id,enqueued_seq);",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_schema_step_leaves_nothing_behind() {
        let db = Connection::open_in_memory().unwrap();
        let failed = atomic(&db, |db| {
            db.execute_batch("CREATE TABLE first(x); CREATE TABLE second(y);")?;
            db.execute_batch("CREATE TABLE first(z)")
        });
        assert!(failed.is_err());
        let tables: i64 = db
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tables, 0);
        assert!(db.is_autocommit());
    }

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
        assert!(migrate_groups(&mut db).is_err());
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
