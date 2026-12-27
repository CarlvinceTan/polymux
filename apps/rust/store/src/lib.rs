//! Storage compatibility for the server's `polymux.db` format.

mod activity;
mod agents;
mod attachments;
mod channels;
mod choice;
mod clock;
mod default_bot;
mod delete;
mod devices;
mod effects;
mod files;
mod history;
mod inbox;
mod ingest;
mod journal;
mod mcp;
mod memory;
mod merge;
mod migrate;
mod notices;
mod open_work;
mod plugins;
mod projects;
mod reactions;
mod readers;
mod recovery;
mod repair;
mod runs;
mod schedule;
mod search_index;
mod secrets;
mod sections;
mod sidebar;
mod sqlite;
mod threads;
mod transcripts;
mod triggers;
mod vector;
mod wake;
mod wal;
pub use wal::durable_sync;
mod watch;
pub use agents::{
    Agent, AgentEdit, AgentProfile, AnimationBlock, Avatar, CreateError, Fallback, FallbackModel,
    Integrations, McpServer, NewAgent, RoutineInput, StoredDefinition, WatchInput, WatchStatus,
    WriteError, default_avatar, float_text,
};

pub use default_bot::DEFAULT_BOT_NAME;
pub use open_work::{WorkError, WorkItem};

pub use agents::session_revision;
pub use mcp::{McpError, McpRecord, McpWrite, McpWriteError};
pub use memory::{Document, MemoryError, MemoryStore, NOTE_FADE_SECONDS, tier_rank};
pub use channels::{APPROVAL_SECONDS, GUEST, LINK_CARD, LINK_NO, LINK_YES, OWNER, ApprovalCode, Approved, ChannelError, ChannelLink, Inbound, Linked, Origin, PAIR_SECONDS};
pub use plugins::{PluginEvent, PluginRecord};
pub use projects::{Project, ProjectError, valid_slug};

// new_id mirrors server.ID: sixteen random bytes, hex encoded.
pub fn new_id() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("system randomness");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
pub use attachments::{Attachment, AttachmentError};
pub use choice::ChoiceError;
pub use delete::DeleteError;
pub use devices::{
    Device, DeviceStore, Enrollment, Fill, Identity, Pairing, Peer, PeerRecord, Redemption,
    client_device, new_token,
};
pub use files::{adopt_merge_folders, merge_folders};
pub use history::{HistoryMessage, HistoryScope};
pub use inbox::{DirectAdmission, Work};
pub use ingest::{IngestError, TriggerEvent};
pub use journal::{
    Approval, ApprovalOption, ChatError, ChoiceOption, CredentialRequest, JournalError, Message,
    MessageEvent, Part, Reaction, ReplyContext, Usage, VaultCard,
};
pub use merge::{MergeError, Merged, merge_rules};
pub use migrate::{migrate_schema, upgrade_legacy};
pub use notices::{
    DeviceError, Notice, NoticeError, NoticePage, Push, PushDevice, PushResult, PushState,
};
pub use readers::Readers;
pub use recovery::{Checkpoint, Invite, Member, PeerDelivery, Task, wrap};
pub use recovery::{Group, PromptSettlement};
pub use runs::{ExternalAgent, Run, ToolActivity};
pub use search_index::{SearchEntity, SearchThread, corpus_text};
pub use secrets::{
    Credential, CredentialError, CredentialImports, CredentialStore, valid_credential_name,
};
pub use sections::{
    Placement, PlacementRequest, Section, SidebarActor, SidebarError, SidebarImport, SidebarOrder,
    SidebarReport, SourceSection, UNASSIGNED,
};
pub use threads::{TaskEdit, TaskInfo, Thread, ThreadError};
pub use transcripts::Cleanup;
pub use triggers::{Trigger, TriggerError};
pub use wake::Wake;
pub use watch::{DueWatch, DueWatchData};

use rusqlite::{Connection, OpenFlags, params};
use serde::de::DeserializeOwned;
use std::error::Error;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub struct Store(
    Connection,
    Arc<()>,
    wake::Wakes,
    Option<sections::SidebarActor>,
);

fn checkpoint(db: &Connection) -> rusqlite::Result<()> {
    db.query_row("PRAGMA main.wal_checkpoint(TRUNCATE)", [], |row| {
        let busy: i32 = row.get(0)?;
        let frames: i32 = row.get(1)?;
        let copied: i32 = row.get(2)?;
        if busy != 0 || frames < 0 || copied != frames {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some(format!(
                    "incomplete WAL checkpoint: busy={busy}, copied={copied}/{frames}"
                )),
            ));
        }
        Ok(())
    })
}

impl Store {
    fn new(connection: Connection) -> Self {
        plugins::watch_revision(&connection);
        plugins::watch_events(&connection);
        Self(connection, Arc::new(()), wake::Wakes::default(), None)
    }

    pub fn thread_changed(&self, thread: &str) -> Wake {
        self.2.events.watch(thread)
    }

    pub fn job_queued(&self, thread: &str) -> Wake {
        self.2.jobs.watch(thread)
    }

    pub fn event_records(
        &self,
        thread: &str,
        after: i64,
        limit: i64,
    ) -> rusqlite::Result<Vec<String>> {
        let mut query = self
            .0
            .prepare("SELECT data FROM events WHERE thread_id=? AND seq>? ORDER BY seq LIMIT ?")?;
        query
            .query_map(params![thread, after, limit], |row| row.get(0))?
            .collect()
    }

    /// Whether nothing a person added exists yet: database test
    /// behind GET /network, where an untouched default bot is not data. A
    /// failed read counts as used.
    pub fn untouched(&self) -> bool {
        self.unused().unwrap_or(false)
            && self
                .0
                .query_row("SELECT NOT EXISTS(SELECT 1 FROM plugins)", [], |row| {
                    row.get::<_, bool>(0)
                })
                .unwrap_or(false)
    }

    /// Opens the database, applies schema migrations, and repairs startup cards.
    pub fn open(file: &Path) -> Result<Self, Box<dyn Error>> {
        Self::open_with(file, OpenFlags::empty())
    }

    /// Open the database under a canonical, locked directory without following a database symlink.
    pub fn open_locked(file: &Path) -> Result<Self, Box<dyn Error>> {
        Self::open_with(file, OpenFlags::SQLITE_OPEN_NOFOLLOW)
    }

    fn open_with(file: &Path, extra: OpenFlags) -> Result<Self, Box<dyn Error>> {
        if let Some(parent) = file.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            files::private_dir(parent)?;
        }
        let mut store = Self::new(migrate::open_schema_with(file, extra)?);
        store.repair_cards()?;
        Ok(store)
    }

    pub fn open_existing(file: &Path) -> rusqlite::Result<Self> {
        vector::register()?;
        let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.busy_timeout(Duration::from_secs(5))?;
        wal::durable_sync(&db)?;
        db.pragma_update(None, "foreign_keys", true)?;
        Ok(Self::new(db))
    }

    pub fn open_read_only(file: &Path) -> rusqlite::Result<Self> {
        vector::register()?;
        let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_secs(5))?;
        wal::durable_sync(&db)?;
        Ok(Self::new(db))
    }

    pub fn version(&self) -> rusqlite::Result<i64> {
        self.0
            .pragma_query_value(None, "user_version", |row| row.get(0))
    }

    /// Writes what SQLite still holds in its journal into the database file, so
    /// a copy taken while this store is open is consistent.
    pub fn checkpoint(&self) -> rusqlite::Result<()> {
        checkpoint(&self.0)
    }

    pub fn has_thread(&self, id: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM threads WHERE id=?)",
            [id],
            |row| row.get(0),
        )
    }

    pub fn has_direct_thread(&self, id: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM threads WHERE id=?1 AND agent_id=?1)",
            [id],
            |row| row.get(0),
        )
    }

    pub fn read_cursor(&self, id: &str) -> rusqlite::Result<i64> {
        self.0.query_row(
            "SELECT last_read_seq FROM threads WHERE id=?",
            [id],
            |row| row.get(0),
        )
    }

    pub fn read_through(&self, id: &str, seq: i64) -> rusqlite::Result<()> {
        self.0.execute(
            "UPDATE threads SET last_read_seq=max(last_read_seq,min(last_seq,?)) WHERE id=?",
            params![seq, id],
        )?;
        Ok(())
    }

    pub fn messages(
        &self,
        thread: &str,
        before: i64,
        limit: i64,
    ) -> Result<Vec<Message>, JournalError> {
        self.message_page(thread, before, limit)
    }

    fn message_page<T: DeserializeOwned>(
        &self,
        thread: &str,
        before: i64,
        limit: i64,
    ) -> Result<Vec<T>, JournalError> {
        let before = if before <= 0 { 1 << 62 } else { before };
        let mut query = self.0.prepare(
            "SELECT data FROM (
                SELECT data, seq FROM messages
                WHERE thread_id = ? AND status != 'silent' AND seq < ?
                ORDER BY seq DESC LIMIT ?
            ) ORDER BY seq",
        )?;
        let rows = query.query_map(params![thread, before, limit], |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|data| serde_json::from_str(&data?).map_err(JournalError::Decode))
            .collect()
    }

    pub fn indexed_ids(&self, term: &str) -> rusqlite::Result<Vec<String>> {
        let mut query = self.0.prepare(
            "SELECT message_id FROM messages_fts WHERE messages_fts MATCH ? ORDER BY message_id",
        )?;
        query.query_map([term], |row| row.get(0))?.collect()
    }
}
