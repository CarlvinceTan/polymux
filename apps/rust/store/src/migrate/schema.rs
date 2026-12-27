use super::{atomic, has_column, migrate};
use crate::{clock, vector};
use rusqlite::{Connection, OpenFlags};
use std::{path::Path, time::Duration};

const BASE: &str = "
CREATE TABLE IF NOT EXISTS agents(id TEXT PRIMARY KEY, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS agent_definitions(agent_id TEXT PRIMARY KEY REFERENCES agents(id), data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS deleted_agents(id TEXT PRIMARY KEY, deleted_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS threads(id TEXT PRIMARY KEY, agent_id TEXT UNIQUE NOT NULL REFERENCES agents(id), last_read_seq INTEGER NOT NULL DEFAULT 0, last_seq INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS events(thread_id TEXT NOT NULL REFERENCES threads(id), seq INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(thread_id,seq));
CREATE TABLE IF NOT EXISTS messages(id TEXT PRIMARY KEY, thread_id TEXT NOT NULL REFERENCES threads(id), seq INTEGER NOT NULL, role TEXT NOT NULL, status TEXT NOT NULL, data TEXT NOT NULL, indexing_state TEXT NOT NULL DEFAULT 'pending');
CREATE INDEX IF NOT EXISTS messages_history ON messages(thread_id,seq);
CREATE TABLE IF NOT EXISTS attachments(id TEXT PRIMARY KEY, data TEXT NOT NULL, path TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS jobs(id TEXT PRIMARY KEY REFERENCES messages(id), thread_id TEXT NOT NULL, request TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued');
CREATE TABLE IF NOT EXISTS sessions(agent_id TEXT PRIMARY KEY, path TEXT NOT NULL);
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(message_id UNINDEXED, thread_id UNINDEXED, body);
CREATE TABLE IF NOT EXISTS media_index(message_id TEXT PRIMARY KEY REFERENCES messages(id), text TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS media_vectors(message_id TEXT PRIMARY KEY REFERENCES messages(id), thread_id TEXT NOT NULL, embedding BLOB NOT NULL, model TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS vectors_scope ON media_vectors(thread_id);
CREATE TABLE IF NOT EXISTS search_entities(id TEXT PRIMARY KEY, thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, body TEXT NOT NULL, embedding BLOB NOT NULL, model TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS run_submissions(run_id TEXT PRIMARY KEY, submission_id INTEGER NOT NULL);";

const PROACTIVITY: &str = "
CREATE TABLE IF NOT EXISTS routines(
 id TEXT PRIMARY KEY, agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
 next_at INTEGER, data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS routines_due ON routines(next_at);
CREATE TABLE IF NOT EXISTS routine_watches(
 routine_id TEXT PRIMARY KEY REFERENCES routines(id) ON DELETE CASCADE,
 fingerprint TEXT NOT NULL DEFAULT '', content TEXT NOT NULL DEFAULT '', pending TEXT NOT NULL DEFAULT '',
 changed_at INTEGER, checked_at TEXT NOT NULL DEFAULT '', error TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS proactivity(
 agent_id TEXT PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE,
 next_at INTEGER, data TEXT NOT NULL, last_notice TEXT NOT NULL DEFAULT '',
 recent_notices TEXT NOT NULL DEFAULT '[]');
CREATE TABLE IF NOT EXISTS open_work(
 id TEXT NOT NULL, agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
 thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, data TEXT NOT NULL,
\t PRIMARY KEY(id,agent_id,thread_id));
CREATE TABLE IF NOT EXISTS routine_failures(
 routine_id TEXT PRIMARY KEY REFERENCES routines(id) ON DELETE CASCADE, count INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS memory_reviews(
 agent_id TEXT PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE, at INTEGER NOT NULL);";

const AUTOMATION: &str = "
CREATE TABLE IF NOT EXISTS tasks(
 id TEXT PRIMARY KEY, agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
 thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
 status TEXT NOT NULL, next_at INTEGER, data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS tasks_due ON tasks(next_at);
CREATE TABLE IF NOT EXISTS effects(
 run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE, call_id TEXT NOT NULL,
 name TEXT NOT NULL, digest TEXT NOT NULL, status TEXT NOT NULL,
 PRIMARY KEY(run_id,call_id));
PRAGMA user_version=6;
CREATE TABLE IF NOT EXISTS triggers(
 id TEXT PRIMARY KEY,agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS trigger_events(
 trigger_id TEXT NOT NULL REFERENCES triggers(id) ON DELETE CASCADE,
 event_id TEXT NOT NULL, digest TEXT NOT NULL, job_id TEXT NOT NULL,
 PRIMARY KEY(trigger_id,event_id));";

const FEATURES: &str = "
CREATE TABLE IF NOT EXISTS mcp_servers(name TEXT PRIMARY KEY,data TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS mcp_bindings(agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,name TEXT NOT NULL,enabled INTEGER NOT NULL DEFAULT 0,hidden INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(agent_id,name));
CREATE TABLE IF NOT EXISTS projects(slug TEXT PRIMARY KEY,name TEXT NOT NULL,description TEXT NOT NULL DEFAULT '');
 CREATE TABLE IF NOT EXISTS project_members(slug TEXT NOT NULL REFERENCES projects(slug),agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,PRIMARY KEY(slug,agent_id));
CREATE TABLE IF NOT EXISTS sidebar_events(seq INTEGER PRIMARY KEY AUTOINCREMENT,actor_id TEXT NOT NULL,at INTEGER NOT NULL,data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS sidebar_rate ON sidebar_events(actor_id,at);
CREATE TABLE IF NOT EXISTS sidebar_audit(seq INTEGER PRIMARY KEY REFERENCES sidebar_events(seq),actor_id TEXT NOT NULL,section TEXT NOT NULL,returned_ids TEXT NOT NULL,created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS cleanups(kind TEXT NOT NULL, target TEXT NOT NULL, PRIMARY KEY(kind,target));
CREATE TABLE IF NOT EXISTS task_threads(
 thread_id TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
 description TEXT NOT NULL, status TEXT NOT NULL, pinned_at TEXT, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS plugins(name TEXT PRIMARY KEY,data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS plugin_chats(name TEXT NOT NULL REFERENCES plugins(name) ON DELETE CASCADE,thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,PRIMARY KEY(name,thread_id));
CREATE INDEX IF NOT EXISTS plugin_chats_thread ON plugin_chats(thread_id);
CREATE TABLE IF NOT EXISTS plugin_layout(id INTEGER PRIMARY KEY CHECK(id=1),data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS channel_links(plugin TEXT NOT NULL,handle TEXT NOT NULL,thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,role TEXT NOT NULL,created_at INTEGER NOT NULL,PRIMARY KEY(plugin,handle));
CREATE INDEX IF NOT EXISTS channel_links_thread ON channel_links(thread_id);
CREATE TABLE IF NOT EXISTS channel_codes(hash TEXT PRIMARY KEY,kind TEXT NOT NULL,plugin TEXT NOT NULL DEFAULT '',handle TEXT NOT NULL DEFAULT '',thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,approval TEXT NOT NULL DEFAULT '',option_id TEXT NOT NULL DEFAULT '',expires INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS channel_misses(key TEXT PRIMARY KEY,fails INTEGER NOT NULL,until INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS channel_media(attachment_id TEXT PRIMARY KEY,plugin TEXT NOT NULL,created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS channel_pending(id TEXT PRIMARY KEY,plugin TEXT NOT NULL,handle TEXT NOT NULL,thread_id TEXT NOT NULL,expires INTEGER NOT NULL,UNIQUE(plugin,handle));
CREATE TABLE IF NOT EXISTS channel_jobs(job_id TEXT PRIMARY KEY,plugin TEXT NOT NULL,handle TEXT NOT NULL,inbound TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS channel_reads(plugin TEXT NOT NULL,attachment_id TEXT NOT NULL,PRIMARY KEY(plugin,attachment_id));
CREATE INDEX IF NOT EXISTS messages_pending ON messages(status) WHERE indexing_state='pending';
CREATE INDEX IF NOT EXISTS messages_failed ON messages(id) WHERE indexing_state='error';
CREATE INDEX IF NOT EXISTS runs_agent ON runs(agent_id,status);";

/// Creates or migrates the SQLite schema without running application recovery.
/// The caller owns the data directory.
pub fn migrate_schema(file: &Path) -> rusqlite::Result<()> {
    open_schema(file).map(drop)
}

pub(crate) fn open_schema(file: &Path) -> rusqlite::Result<Connection> {
    open_schema_with(file, OpenFlags::empty())
}

pub(crate) fn open_schema_with(file: &Path, extra: OpenFlags) -> rusqlite::Result<Connection> {
    vector::register()?;
    let mut db = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | extra,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    crate::wal::durable_sync(&db)?;
    crate::wal::enable_wal(&db)?;
    db.pragma_update(None, "foreign_keys", true)?;
    atomic(&db, |db| db.execute_batch(BASE))?;
    migrate(&mut db)?;
    atomic(&db, |db| {
        proactivity(db)?;
        db.execute_batch(AUTOMATION)
    })?;
    super::notices::migrate_notices(&mut db)?;
    layout(&mut db)?;
    atomic(&db, |db| db.execute_batch(FEATURES))?;
    if !has_column(&db, "channel_jobs", "inbound")? {
        db.execute_batch("ALTER TABLE channel_jobs ADD COLUMN inbound TEXT NOT NULL DEFAULT ''")?;
    }
    Ok(db)
}

fn proactivity(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(PROACTIVITY)?;
    let (now, _) = clock::now();
    let next = now + 14_400;
    db.execute(
        "INSERT OR IGNORE INTO proactivity(agent_id,next_at,data)
         SELECT t.agent_id,?1,json_object('enabled',json('true'),'intervalSeconds',14400,
            'nextAt',strftime('%Y-%m-%dT%H:%M:%SZ',?1,'unixepoch'))
         FROM threads t WHERE t.id=t.agent_id
         AND EXISTS(SELECT 1 FROM messages m WHERE m.thread_id=t.id AND m.role='user')",
        [next],
    )?;
    if !has_column(db, "proactivity", "recent_notices")? {
        db.execute_batch(
            "ALTER TABLE proactivity ADD COLUMN recent_notices TEXT NOT NULL DEFAULT '[]'",
        )?;
    }
    Ok(())
}

fn layout(db: &mut Connection) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    for (name, sql) in [
        (
            "pinned",
            "ALTER TABLE threads ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
        ),
        ("pin_order", "ALTER TABLE threads ADD COLUMN pin_order REAL"),
    ] {
        if !has_column(&tx, "threads", name)? {
            tx.execute_batch(sql)?;
        }
    }
    tx.commit()?;

    let tx = db.transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS sections(id TEXT PRIMARY KEY,name TEXT NOT NULL,position REAL NOT NULL,collapsed INTEGER NOT NULL DEFAULT 0,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
DROP INDEX IF EXISTS sections_name;
CREATE UNIQUE INDEX IF NOT EXISTS sections_custom_name ON sections(name COLLATE NOCASE) WHERE id<>'__unassigned__';
CREATE TABLE IF NOT EXISTS sidebar_sources(source TEXT PRIMARY KEY,data TEXT NOT NULL,updated_at TEXT NOT NULL);",
    )?;
    for (name, sql) in [
        (
            "section_id",
            "ALTER TABLE threads ADD COLUMN section_id TEXT REFERENCES sections(id) ON DELETE SET NULL",
        ),
        (
            "section_order",
            "ALTER TABLE threads ADD COLUMN section_order REAL",
        ),
    ] {
        if !has_column(&tx, "threads", name)? {
            tx.execute_batch(sql)?;
        }
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS threads_section ON threads(section_id,section_order)",
    )?;
    let created = clock::now();
    let updated = clock::now();
    tx.execute(
        "INSERT OR IGNORE INTO sections(id,name,position,created_at,updated_at)
         VALUES('__unassigned__','Unassigned',(SELECT COALESCE(max(position)+1,0) FROM sections),
         strftime('%Y-%m-%dT%H:%M:%S',?1,'unixepoch') || ?2 || 'Z',
         strftime('%Y-%m-%dT%H:%M:%S',?3,'unixepoch') || ?4 || 'Z')",
        (created.0, created.1, updated.0, updated.1),
    )?;
    tx.commit()
}
