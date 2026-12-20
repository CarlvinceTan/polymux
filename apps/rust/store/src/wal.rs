use std::{
    thread,
    time::{Duration, Instant},
};

use rusqlite::{Connection, ErrorCode};

/// Switches the database to WAL and returns the mode it is in. SQLite doesn't
/// run the busy handler for this change, so another opener is waited out here.
pub(crate) fn enable_wal(db: &Connection) -> rusqlite::Result<String> {
    let started = Instant::now();
    loop {
        match db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0)) {
            Err(err)
                if err.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && started.elapsed() < Duration::from_secs(5) =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_another_writer() {
        let file = std::env::temp_dir().join(format!("polymux-wal-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let holder = Connection::open(&file).unwrap();
        holder
            .execute_batch("CREATE TABLE t(x); BEGIN IMMEDIATE; INSERT INTO t VALUES(1)")
            .unwrap();
        let db = Connection::open(&file).unwrap();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            holder.execute_batch("COMMIT").unwrap();
        });
        let mode = enable_wal(&db);
        release.join().unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let mut name = file.clone().into_os_string();
            name.push(suffix);
            let _ = std::fs::remove_file(name);
        }
        assert_eq!(mode.unwrap(), "wal");
    }
}
