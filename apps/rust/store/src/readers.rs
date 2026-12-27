use crate::{Store, vector, wal};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// Read-only connections for requests that only read SQL, so they don't wait behind the writer's synced commits.
///
/// Each read is a WAL snapshot holding every commit that finished before it began, so a read that starts after a
/// write was acknowledged sees it. Open the pool after migrations, on the canonical path `Store::open_locked` takes; a later schema change only re-prepares statements.
/// Wakes, the sidebar actor and anything else held in memory stay on the writer's `Store`, and reads that follow a
/// wake stay there too: wakes fire before their transaction commits.
pub struct Readers {
    pool: Vec<Mutex<Store>>,
    next: AtomicUsize,
}

impl Readers {
    pub fn open(file: &Path, size: usize) -> rusqlite::Result<Self> {
        vector::register()?;
        let pool = (0..size.max(1))
            .map(|_| {
                let db = Connection::open_with_flags(
                    file,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                )?;
                db.busy_timeout(Duration::from_secs(5))?;
                wal::durable_sync(&db)?;
                Ok(Mutex::new(Store::new(db)))
            })
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            pool,
            next: AtomicUsize::new(0),
        })
    }

    /// A free connection, or the next one in turn when all are busy.
    pub fn get(&self) -> MutexGuard<'_, Store> {
        let start = self.next.fetch_add(1, Ordering::Relaxed);
        let size = self.pool.len();
        (0..size)
            .find_map(|offset| self.pool[(start + offset) % size].try_lock().ok())
            .unwrap_or_else(|| self.pool[start % size].lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Message, MessageEvent};
    use std::sync::Arc;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("polymux-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("polymux.db")
    }

    fn message(thread: &str, id: &str) -> (MessageEvent, Message) {
        let message = Message {
            id: id.to_owned(),
            thread_id: thread.to_owned(),
            role: "user".to_owned(),
            status: "done".to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            ..Default::default()
        };
        let event = MessageEvent {
            conversation_id: thread.to_owned(),
            kind: "message.created".to_owned(),
            ..Default::default()
        };
        (event, message)
    }

    #[test]
    fn a_read_after_a_commit_sees_it_while_others_write() {
        let file = temp("readers");
        let store = Store::open(&file).unwrap();
        store
            .0
            .execute_batch(
                r#"INSERT INTO agents(id,data) VALUES('a','{"id":"a","name":"A"}');
                 INSERT INTO threads(id,agent_id) VALUES('a','a');"#,
            )
            .unwrap();
        let thread = "a".to_owned();
        let readers = Arc::new(Readers::open(&file.canonicalize().unwrap(), 3).unwrap());
        let store = Arc::new(Mutex::new(store));
        let writers: Vec<_> = (0..4)
            .map(|writer| {
                let (store, readers, thread) = (store.clone(), readers.clone(), thread.clone());
                std::thread::spawn(move || {
                    for n in 0..25 {
                        let id = format!("w{writer}-{n}");
                        let (event, message) = message(&thread, &id);
                        store
                            .lock()
                            .unwrap()
                            .append_message(event, message)
                            .unwrap();
                        let seen = readers.get().messages(&thread, 0, 1000).unwrap();
                        assert!(seen.iter().any(|m| m.id == id), "{id} not visible");
                    }
                })
            })
            .collect();
        let reader = {
            let (readers, thread) = (readers.clone(), thread.clone());
            std::thread::spawn(move || {
                for _ in 0..200 {
                    readers.get().messages(&thread, 0, 1000).unwrap();
                    readers.get().sidebar().unwrap();
                    readers.get().chats().unwrap();
                }
            })
        };
        for writer in writers {
            writer.join().unwrap();
        }
        reader.join().unwrap();
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn readers_cannot_write() {
        let file = temp("readers-ro");
        drop(Store::open(&file).unwrap());
        let readers = Readers::open(&file.canonicalize().unwrap(), 1).unwrap();
        assert!(readers.get().0.execute("DELETE FROM threads", []).is_err());
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
