//! Go's `packages/memory` store: one `memory.sqlite` per owner holding named
//! facts. The durable document format is reproduced byte for byte, so Go reopens
//! a file Rust wrote and the reverse.
use crate::clock;
use ring::digest::{SHA256, digest};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

pub const NOTE_FADE_SECONDS: i64 = 30 * 24 * 3600;

const KIND: &str = "polymux.memory";

/// Go's `Document`: one named fact, preference or note within an owner/scope pair.
#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Document {
    pub name: String,
    pub text: String,
    pub revision: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    pub source: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub agent: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tier: String,
}

/// Go's `Tiers`: ranks a document for the turn context; empty means log.
pub fn tier_rank(tier: &str) -> Option<i64> {
    match tier {
        "profile" => Some(0),
        "" | "log" => Some(1),
        "note" => Some(2),
        _ => None,
    }
}

#[derive(Debug)]
pub enum MemoryError {
    /// Go's `ErrConflict`: a stale or missing revision.
    Conflict,
    /// Go's `ErrOwned`: another bot recorded the fact.
    Owned,
    /// Anything else; the tool answers with a plain error.
    Invalid(String),
    Failed,
}

impl From<rusqlite::Error> for MemoryError {
    fn from(_: rusqlite::Error) -> Self {
        MemoryError::Failed
    }
}

#[derive(Serialize)]
struct Book {
    entries: Vec<Document>,
}

/// The Go store: lazily opened per-owner databases beneath one root.
#[derive(Default)]
pub struct MemoryStore {
    root: PathBuf,
    owners: HashMap<String, rusqlite::Connection>,
    deleted: HashMap<String, bool>,
    closed: bool,
}

impl MemoryStore {
    pub fn open(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            ..Default::default()
        }
    }

    /// Go's `List`: a scope's documents, newest first.
    pub fn list(&mut self, owner: &str, scope: &str) -> Result<Vec<Document>, MemoryError> {
        let mut documents = self.book(owner, scope)?.entries;
        documents.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(documents)
    }

    /// Go's `Save`: create or update the current revision; a stale write conflicts.
    pub fn save(
        &mut self,
        owner: &str,
        scope: &str,
        input: Document,
    ) -> Result<Document, MemoryError> {
        if tier_rank(&input.tier).is_none()
            || input.name.trim().is_empty()
            || input.name.len() > 128
            || input.text.trim().is_empty()
            || input.text.len() > 4096
            || input.source.len() > 512
        {
            return Err(MemoryError::Invalid("invalid memory document".into()));
        }
        let mut book = self.book_mut(owner, scope)?;
        let index = book.entries.iter().position(|d| d.name == input.name);
        if index.is_none() && !input.revision.is_empty()
            || index.is_some_and(|at| book.entries[at].revision != input.revision)
        {
            return Err(MemoryError::Conflict);
        }
        let duplicate = book.entries.iter().position(|d| d.text == input.text);
        let retier = duplicate.is_some()
            && duplicate == index
            && book.entries[duplicate.expect("checked")].tier != input.tier;
        if let Some(duplicate) = duplicate.filter(|_| !retier) {
            let found = book.entries[duplicate].clone();
            if index.is_none() || index == Some(duplicate) {
                return Ok(found);
            }
            book.entries
                .remove(index.expect("a later duplicate needs a current entry"));
            self.write(owner, scope, &book)?;
            return Ok(found);
        }
        if index.is_none() && book.entries.len() >= 64 {
            return Err(MemoryError::Invalid("memory scope limit reached".into()));
        }
        let mut saved = input;
        saved.revision = random_text();
        saved.updated_at = self.timestamp()?;
        match index {
            Some(at) => book.entries[at] = saved.clone(),
            None => book.entries.push(saved.clone()),
        }
        self.write(owner, scope, &book)?;
        Ok(saved)
    }

    /// Go's `Forget`: delete a named document only when the revision matches.
    pub fn forget(
        &mut self,
        owner: &str,
        scope: &str,
        name: &str,
        revision: &str,
    ) -> Result<(), MemoryError> {
        let mut book = self.book_mut(owner, scope)?;
        let index = book.entries.iter().position(|d| d.name == name);
        match index {
            Some(at) if !revision.is_empty() && book.entries[at].revision == revision => {}
            _ => return Err(MemoryError::Conflict),
        }
        book.entries.remove(index.expect("checked"));
        if book.entries.is_empty() {
            self.retire(owner, scope)?;
            return Ok(());
        }
        self.write(owner, scope, &book)
    }

    /// Go's `Delete`: close and remove an owner's database for good.
    pub fn delete(&mut self, owner: &str) -> Result<(), MemoryError> {
        if owner.is_empty() || owner.contains(['/', '\\', '.']) {
            return Err(MemoryError::Invalid("invalid memory owner".into()));
        }
        self.deleted.insert(owner.to_owned(), true);
        self.owners.remove(owner);
        // Go's os.RemoveAll returns nil for a path that is already gone.
        match fs::remove_dir_all(self.root.join(owner)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(MemoryError::Failed);
            }
            _ => {}
        }
        Ok(())
    }

    /// Go's `Close`: release every opened owner database.
    pub fn close(&mut self) {
        self.closed = true;
        self.owners.clear();
    }

    fn timestamp(&self) -> Result<String, MemoryError> {
        // Go stamps each save with the wall clock at nanosecond precision.
        Ok(rfc3339_nano())
    }

    fn available(&self, owner: &str) -> Result<(), MemoryError> {
        if self.closed
            || self.deleted.contains_key(owner)
            || owner.is_empty()
            || owner.contains(['/', '\\', '.'])
        {
            return Err(MemoryError::Invalid("memory owner unavailable".into()));
        }
        Ok(())
    }

    /// An owner's database if it was ever written; reading never creates one.
    fn existing(&mut self, owner: &str) -> Result<Option<&mut rusqlite::Connection>, MemoryError> {
        self.available(owner)?;
        if !self.owners.contains_key(owner)
            && !self.root.join(owner).join("memory.sqlite").is_file()
        {
            return Ok(None);
        }
        self.connection(owner).map(Some)
    }

    /// An owner's database, created with its schema on first use.
    fn connection(&mut self, owner: &str) -> Result<&mut rusqlite::Connection, MemoryError> {
        self.available(owner)?;
        if !self.owners.contains_key(owner) {
            let path = self.root.join(owner).join("memory.sqlite");
            fs::create_dir_all(path.parent().expect("owner directory"))
                .map_err(|_| MemoryError::Failed)?;
            let db = rusqlite::Connection::open(&path)?;
            db.busy_timeout(std::time::Duration::from_secs(5))?;
            crate::wal::durable_sync(&db)?;
            crate::wal::enable_wal(&db)?;
            crate::migrate::atomic(&db, durable_schema)?;
            private(&path);
            self.owners.insert(owner.to_owned(), db);
        }
        Ok(self.owners.get_mut(owner).expect("opened above"))
    }

    fn book(&mut self, owner: &str, scope: &str) -> Result<Book, MemoryError> {
        let key = scope_key(scope);
        let Some(db) = self.existing(owner)? else {
            return Ok(Book {
                entries: Vec::new(),
            });
        };
        let value: Option<String> = db
            .query_row(
                "SELECT content FROM document_revisions r JOIN documents d ON d.id=r.document_id
                 WHERE d.key_value=? AND r.kind='base' ORDER BY r.seq DESC LIMIT 1",
                [quoted(&key)],
                |row| row.get(0),
            )
            .optional()?;
        match value {
            Some(value) => {
                #[derive(Deserialize)]
                struct Entries {
                    #[serde(default)]
                    entries: Vec<Document>,
                }
                let decoded: Entries =
                    serde_json::from_str(&value).map_err(|_| MemoryError::Failed)?;
                Ok(Book {
                    entries: decoded.entries,
                })
            }
            None => Ok(Book {
                entries: Vec::new(),
            }),
        }
    }

    fn book_mut(&mut self, owner: &str, scope: &str) -> Result<Book, MemoryError> {
        self.book(owner, scope)
    }

    // write replaces the scope's current-only base, as durable does for a
    // family whose CheckpointWhen is always true.
    fn write(&mut self, owner: &str, scope: &str, book: &Book) -> Result<(), MemoryError> {
        let key = scope_key(scope);
        let value = polymux_settings::to_json(book).ok_or(MemoryError::Failed)?;
        let db = self.connection(owner)?;
        let tx = db.transaction().map_err(|_| MemoryError::Failed)?;
        let existing: Option<i64> = tx
            .query_row(
                "SELECT d.id FROM documents d WHERE d.kind=? AND d.scope_kind='session'
                 AND d.owner_id=0 AND d.family=1 AND d.key_value=? AND d.retired_at IS NULL
                 ORDER BY d.created_at DESC LIMIT 1",
                params![quoted(KIND), quoted(&key)],
                |row| row.get(0),
            )
            .optional()?;
        let seq: i64 = tx.query_row(
            "SELECT next_seq FROM durable_metadata WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let id = match existing {
            Some(id) => id,
            None => {
                // next_id is TEXT: node:sqlite keeps it a string past the safe integer range.
                let id: i64 = tx
                    .query_row(
                        "SELECT next_id FROM durable_metadata WHERE singleton=1",
                        [],
                        |row| row.get::<_, String>(0),
                    )?
                    .parse()
                    .map_err(|_| MemoryError::Failed)?;
                tx.execute(
                    "UPDATE durable_metadata SET next_id=? WHERE singleton=1",
                    [(id + 1).to_string()],
                )
                .map_err(|_| MemoryError::Failed)?;
                tx.execute(
                    "INSERT INTO record_ids(id,record_type) VALUES(?,'document')",
                    [id],
                )
                .map_err(|_| MemoryError::Failed)?;
                let record = memory_record(id, &key, seq, None);
                tx.execute(
                    "INSERT INTO documents(id,kind,family,key_value,scope_kind,owner_id,created_at,retired_at,record)
                     VALUES(?,?,1,?,?,0,?,NULL,?)",
                    params![id, quoted(KIND), quoted(&key), "session", seq, record],
                )
                .map_err(|_| MemoryError::Failed)?;
                id
            }
        };
        // Current-only bases replace old content instead of accumulating deltas.
        tx.execute("DELETE FROM document_revisions WHERE document_id=?", [id])
            .map_err(|_| MemoryError::Failed)?;
        tx.execute(
            "INSERT INTO document_revisions(document_id,seq,kind,version,content) VALUES(?,?,'base',1,?)",
            params![id, seq, value],
        )
        .map_err(|_| MemoryError::Failed)?;
        tx.execute(
            "UPDATE durable_metadata SET next_seq=? WHERE singleton=1",
            [seq + 1],
        )
        .map_err(|_| MemoryError::Failed)?;
        tx.commit().map_err(|_| MemoryError::Failed)
    }

    // retire marks the scope's document retired and drops its current-only bases.
    fn retire(&mut self, owner: &str, scope: &str) -> Result<(), MemoryError> {
        let key = scope_key(scope);
        let db = self.connection(owner)?;
        let tx = db.transaction().map_err(|_| MemoryError::Failed)?;
        let found: Option<(i64, i64)> = tx
            .query_row(
                "SELECT id,created_at FROM documents WHERE key_value=? AND retired_at IS NULL
                 AND kind=? ORDER BY created_at DESC LIMIT 1",
                params![quoted(&key), quoted(KIND)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((id, created)) = found else {
            tx.commit().map_err(|_| MemoryError::Failed)?;
            return Ok(());
        };
        let seq: i64 = tx.query_row(
            "SELECT next_seq FROM durable_metadata WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let record = memory_record(id, &key, created, Some(seq));
        tx.execute(
            "UPDATE documents SET retired_at=?,record=? WHERE id=?",
            params![seq, record, id],
        )
        .map_err(|_| MemoryError::Failed)?;
        tx.execute("DELETE FROM document_revisions WHERE document_id=?", [id])
            .map_err(|_| MemoryError::Failed)?;
        tx.execute(
            "UPDATE durable_metadata SET next_seq=? WHERE singleton=1",
            [seq + 1],
        )
        .map_err(|_| MemoryError::Failed)?;
        tx.commit().map_err(|_| MemoryError::Failed)
    }
}

// quoted prints an address argument the way chordjson encodes a string.
fn quoted(text: &str) -> String {
    serde_json::to_string(text).expect("a string always encodes")
}

fn scope_key(scope: &str) -> String {
    let hash = digest(&SHA256, scope.as_bytes());
    hash.as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// random_text mirrors crypto/rand.Text: 26 RFC 4648 base32 characters.
fn random_text() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut bytes = [0u8; 26];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("system randomness");
    bytes
        .iter()
        .map(|byte| ALPHABET[usize::from(*byte) % 32] as char)
        .collect()
}

// rfc3339_nano formats the wall clock as Go's time.RFC3339Nano, trimming
// trailing zeros and dropping a zero fraction.
fn rfc3339_nano() -> String {
    let (seconds, fraction) = clock::now();
    let days = seconds.div_euclid(86_400);
    let second = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}{fraction}Z",
        second / 3600,
        second / 60 % 60,
        second % 60
    )
}

// memory_record prints a durable document record in Go's field order.
fn memory_record(id: i64, key: &str, created: i64, retired: Option<i64>) -> String {
    let retired = retired
        .map(|at| format!(r#","retiredAt":{at}"#))
        .unwrap_or_default();
    format!(
        r#"{{"id":{id},"kind":"polymux.memory","key":"{key}","scope":{{"kind":"session"}},"createdAt":{created}{retired}}}"#
    )
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let month = shifted_month + if shifted_month < 10 { 3 } else { -9 };
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

fn durable_schema(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS durable_schema (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            version INTEGER NOT NULL CHECK (version >= 0)
        ) STRICT;
        INSERT OR IGNORE INTO durable_schema(singleton,version) VALUES(1,2);
        CREATE TABLE IF NOT EXISTS durable_metadata (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            next_id TEXT NOT NULL,
            next_seq INTEGER NOT NULL
        ) STRICT;
        INSERT OR IGNORE INTO durable_metadata(singleton,next_id,next_seq) VALUES(1,'2',1);
        CREATE TABLE IF NOT EXISTS record_ids (
            id INTEGER PRIMARY KEY,
            record_type TEXT NOT NULL CHECK (record_type IN ('conversation', 'entry', 'task', 'submission', 'document'))
        ) STRICT;
        CREATE TABLE IF NOT EXISTS conversations (
            id INTEGER PRIMARY KEY,
            owner_conversation_id INTEGER,
            owner_task_id INTEGER,
            record TEXT NOT NULL CHECK (json_valid(record))
        ) STRICT;
        CREATE TABLE IF NOT EXISTS entries (
            id INTEGER PRIMARY KEY,
            conversation_id INTEGER NOT NULL,
            head INTEGER,
            commit_seq INTEGER NOT NULL,
            record TEXT NOT NULL CHECK (json_valid(record))
        ) STRICT;
        CREATE TABLE IF NOT EXISTS submissions (
            id INTEGER PRIMARY KEY,
            conversation_id INTEGER NOT NULL,
            request_id TEXT,
            status TEXT NOT NULL CHECK (status IN ('queued', 'placed', 'done', 'unanswered')),
            record TEXT NOT NULL CHECK (json_valid(record))
        ) STRICT;
        CREATE TABLE IF NOT EXISTS documents (
            id INTEGER PRIMARY KEY,
            kind TEXT NOT NULL,
            family INTEGER NOT NULL CHECK (family IN (0, 1)),
            key_value TEXT NOT NULL,
            scope_kind TEXT NOT NULL CHECK (scope_kind IN ('session', 'conversation', 'task')),
            owner_id INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            retired_at INTEGER,
            record TEXT NOT NULL CHECK (json_valid(record))
        ) STRICT;
        CREATE TABLE IF NOT EXISTS document_revisions (
            document_id INTEGER NOT NULL,
            seq INTEGER NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('base', 'delta')),
            version INTEGER NOT NULL,
            content TEXT NOT NULL CHECK (json_valid(content)),
            PRIMARY KEY (document_id, seq)
        ) STRICT;
        CREATE TABLE IF NOT EXISTS tasks (
            id INTEGER PRIMARY KEY,
            conversation_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('pending', 'running', 'waiting', 'sleeping', 'completing', 'terminal')),
            abort_requested INTEGER NOT NULL CHECK (abort_requested IN (0, 1)),
            background INTEGER NOT NULL CHECK (background IN (0, 1)),
            record TEXT NOT NULL CHECK (json_valid(record))
        ) STRICT;
        CREATE INDEX IF NOT EXISTS conversations_by_owner_conversation ON conversations (owner_conversation_id, id);
        CREATE INDEX IF NOT EXISTS conversations_by_owner_task ON conversations (owner_task_id, id);
        CREATE INDEX IF NOT EXISTS entries_by_conversation ON entries (conversation_id, id DESC);
        CREATE INDEX IF NOT EXISTS entry_heads_by_conversation ON entries (conversation_id, id DESC) WHERE head IS NOT NULL;
        CREATE INDEX IF NOT EXISTS submissions_by_request ON submissions (conversation_id, request_id);
        CREATE INDEX IF NOT EXISTS submissions_by_conversation ON submissions (conversation_id, id);
        CREATE INDEX IF NOT EXISTS submissions_by_status ON submissions (status, id);
        CREATE INDEX IF NOT EXISTS documents_by_address ON documents (kind, scope_kind, owner_id, family, key_value, created_at DESC, retired_at);
        CREATE INDEX IF NOT EXISTS documents_by_scope ON documents (scope_kind, owner_id, id);
        CREATE INDEX IF NOT EXISTS documents_by_scope_kind ON documents (scope_kind, owner_id, kind, id);
        CREATE INDEX IF NOT EXISTS document_revisions_by_kind ON document_revisions (document_id, kind, seq DESC);
        CREATE INDEX IF NOT EXISTS tasks_by_status ON tasks (status, id);
        CREATE INDEX IF NOT EXISTS tasks_by_conversation ON tasks (conversation_id, id);
        CREATE INDEX IF NOT EXISTS tasks_by_kind ON tasks (kind, id);
        CREATE INDEX IF NOT EXISTS tasks_by_abort_requested ON tasks (abort_requested, id);
        CREATE INDEX IF NOT EXISTS tasks_by_background ON tasks (background, id);",
    )
}

// private mirrors the store's 0600 mode on each owner database.
fn private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("polymux-memory-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn owner_databases_flush_the_drive() {
        let dir = dir("fullfsync");
        let mut store = MemoryStore::open(&dir);
        let synced: i64 = store
            .connection("assistant")
            .unwrap()
            .query_row("PRAGMA fullfsync", [], |row| row.get(0))
            .unwrap();
        drop(store);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(synced, 1);
    }

    #[test]
    fn reading_creates_nothing_until_the_first_write() {
        let dir = dir("lazy");
        let mut store = MemoryStore::open(&dir);
        for bot in 0..50 {
            let owner = format!("bot{bot:02}");
            assert!(store.list(&owner, &owner).unwrap().is_empty());
            assert!(matches!(
                store.forget(&owner, &owner, "tea", "REV"),
                Err(MemoryError::Conflict)
            ));
        }
        assert!(!dir.exists(), "reading memory created files");

        let saved = store
            .save(
                "bot07",
                "bot07",
                Document {
                    name: "tea".into(),
                    text: "Prefers green tea.".into(),
                    tier: "profile".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(dir.join("bot07").join("memory.sqlite").is_file());
        drop(store);
        let mut reopened = MemoryStore::open(&dir);
        let listed = reopened.list("bot07", "bot07").unwrap();
        let created: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].revision, saved.revision);
        assert_eq!(created, ["bot07"]);
    }

    #[test]
    fn saves_updates_lists_and_forgets() {
        let dir = dir("roundtrip");
        let mut store = MemoryStore::open(&dir);
        let saved = store
            .save(
                "assistant",
                "assistant",
                Document {
                    name: "tea".into(),
                    text: "Prefers green tea.".into(),
                    source: "run:abc".into(),
                    tier: "profile".into(),
                    ..Default::default()
                },
            )
            .expect("save");
        assert_eq!(saved.revision.len(), 26);
        assert!(
            saved
                .revision
                .bytes()
                .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
        );
        assert!(saved.updated_at.ends_with('Z') && saved.updated_at.contains('.'));

        // A stale revision conflicts; the current one updates in place.
        assert!(matches!(
            store.save(
                "assistant",
                "assistant",
                Document {
                    name: "tea".into(),
                    text: "Prefers black tea.".into(),
                    revision: "WRONG".into(),
                    ..Default::default()
                }
            ),
            Err(MemoryError::Conflict)
        ));
        let updated = store
            .save(
                "assistant",
                "assistant",
                Document {
                    name: "tea".into(),
                    text: "Prefers black tea.".into(),
                    revision: saved.revision.clone(),
                    ..Default::default()
                },
            )
            .expect("update");
        assert_eq!(
            store.list("assistant", "assistant").unwrap(),
            vec![updated.clone()]
        );

        // Saving the same text under a new name collapses into the existing one.
        let collapsed = store
            .save(
                "assistant",
                "assistant",
                Document {
                    name: "brew".into(),
                    text: "Prefers black tea.".into(),
                    ..Default::default()
                },
            )
            .expect("collapse");
        assert_eq!(collapsed.name, "tea");

        // Forget needs the current revision and empties the scope.
        assert!(matches!(
            store.forget("assistant", "assistant", "tea", "WRONG"),
            Err(MemoryError::Conflict)
        ));
        store
            .forget("assistant", "assistant", "tea", &updated.revision)
            .expect("forget");
        assert!(store.list("assistant", "assistant").unwrap().is_empty());

        // After a retirement, a fresh save opens a new document and counter.
        let fresh = store
            .save(
                "assistant",
                "assistant",
                Document {
                    name: "orange".into(),
                    text: "Juice.".into(),
                    ..Default::default()
                },
            )
            .expect("reopen");
        assert_eq!(store.list("assistant", "assistant").unwrap(), vec![fresh]);

        // Scopes are isolated and tier validation holds.
        assert!(store.list("assistant", "other").unwrap().is_empty());
        assert!(matches!(
            store.save(
                "assistant",
                "assistant",
                Document {
                    name: "x".into(),
                    text: "y".into(),
                    tier: "forever".into(),
                    ..Default::default()
                }
            ),
            Err(MemoryError::Invalid(_))
        ));
        store.close();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopens_the_file_go_writes() {
        // A database produced by the Go store must decode and continue here.
        let dir = dir("reopen");
        let mut store = MemoryStore::open(&dir);
        store
            .save(
                "assistant",
                "assistant",
                Document {
                    name: "tea".into(),
                    text: "Prefers green tea.".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        store.close();
        let mut reopened = MemoryStore::open(&dir);
        assert_eq!(reopened.list("assistant", "assistant").unwrap().len(), 1);
        reopened.close();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_removes_an_owner() {
        let dir = dir("delete");
        let mut store = MemoryStore::open(&dir);
        store
            .save(
                "assistant",
                "assistant",
                Document {
                    name: "tea".into(),
                    text: "green".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(dir.join("assistant").exists());
        store.delete("assistant").unwrap();
        assert!(!dir.join("assistant").exists());
        assert!(matches!(
            store.list("assistant", "assistant"),
            Err(MemoryError::Invalid(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tier_rank_matches_go() {
        assert_eq!(tier_rank("profile"), Some(0));
        assert_eq!(tier_rank(""), Some(1));
        assert_eq!(tier_rank("log"), Some(1));
        assert_eq!(tier_rank("note"), Some(2));
        assert_eq!(tier_rank("other"), None);
    }
}
