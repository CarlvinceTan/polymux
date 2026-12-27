use super::{atomic, has_column};
use rusqlite::Connection;

pub(super) fn migrate_notices(db: &mut Connection) -> rusqlite::Result<()> {
    atomic(db, columns)?;
    let schema: String = db.query_row(
        "SELECT sql FROM sqlite_master WHERE name='notices'",
        [],
        |row| row.get(0),
    )?;
    if !schema.contains("message_id TEXT NOT NULL UNIQUE") {
        return Ok(());
    }
    let tx = db.transaction()?;
    tx.execute_batch(
        "CREATE TEMP TABLE saved_push AS SELECT * FROM push_queue;
CREATE TABLE notices_next(seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, message_id TEXT REFERENCES messages(id) ON DELETE CASCADE, notice_key TEXT NOT NULL UNIQUE, data TEXT NOT NULL);
INSERT INTO notices_next SELECT seq,thread_id,message_id,message_id,json_set(data,'$.body','New message in Polymux','$.outcome','done') FROM notices;
DROP TABLE push_queue;
DROP TABLE notices;
ALTER TABLE notices_next RENAME TO notices;
CREATE TABLE push_queue(notice_seq INTEGER NOT NULL REFERENCES notices(seq) ON DELETE CASCADE, device_id TEXT NOT NULL REFERENCES push_devices(id) ON DELETE CASCADE, state TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0, retry_at INTEGER, PRIMARY KEY(notice_seq,device_id));
INSERT INTO push_queue SELECT * FROM saved_push;
DROP TABLE saved_push;",
    )?;
    tx.commit()
}

fn columns(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS notices(
 seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
 message_id TEXT REFERENCES messages(id) ON DELETE CASCADE, notice_key TEXT NOT NULL UNIQUE, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS push_devices(id TEXT PRIMARY KEY,token TEXT NOT NULL,environment TEXT NOT NULL,server TEXT NOT NULL,enabled INTEGER NOT NULL,muted TEXT NOT NULL DEFAULT '[]');
CREATE TABLE IF NOT EXISTS push_queue(
 notice_seq INTEGER NOT NULL REFERENCES notices(seq) ON DELETE CASCADE,
 device_id TEXT NOT NULL REFERENCES push_devices(id) ON DELETE CASCADE,
 state TEXT NOT NULL DEFAULT 'pending',attempts INTEGER NOT NULL DEFAULT 0,retry_at INTEGER,PRIMARY KEY(notice_seq,device_id));",
    )?;
    if !has_column(db, "push_queue", "attempts")? {
        db.execute_batch(
            "ALTER TABLE push_queue ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE push_queue ADD COLUMN retry_at INTEGER;",
        )?;
    }
    if !has_column(db, "push_devices", "pairing")? {
        db.execute_batch("ALTER TABLE push_devices ADD COLUMN pairing TEXT NOT NULL DEFAULT ''")?;
    }
    if !has_column(db, "push_devices", "muted")? {
        db.execute_batch("ALTER TABLE push_devices ADD COLUMN muted TEXT NOT NULL DEFAULT '[]'")?;
    }
    Ok(())
}
