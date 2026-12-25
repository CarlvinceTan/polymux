//! Reads new messages from Messages' `chat.db`, opened read-only in place. Columns differ across macOS versions, so
//! the schema is read once into capability flags and each query names only columns that exist. Every query selects
//! only rows sent by an allowed handle; nothing else is ever read.

use rusqlite::{Connection, OpenFlags, params};
use std::path::{Path, PathBuf};

/// Seconds from the Unix epoch to Apple's, 2001-01-01.
const APPLE_EPOCH: i64 = 978_307_200;
/// The most rows one read takes.
pub const PAGE: i64 = 200;

/// What this `chat.db` has.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Caps {
    /// `message.attributedBody`, where newer macOS keeps the text.
    pub attributed_body: bool,
    /// `message.associated_message_type`: reactions and other non-messages to skip.
    pub associated: bool,
    /// `chat.style`, where 43 marks a group.
    pub chat_style: bool,
    /// `message.service`, naming iMessage or SMS.
    pub service: bool,
    /// The attachment tables.
    pub attachments: bool,
}

/// Why the database couldn't be read.
#[derive(Debug, PartialEq)]
pub enum OpenError {
    /// The process has no Full Disk Access.
    NoAccess,
    Missing,
    Unreadable(String),
}

/// A chat a message belongs to.
#[derive(Clone, Debug, PartialEq)]
pub struct Chat {
    pub guid: String,
    pub group: bool,
    /// Whether one of `owners` is in the chat.
    pub owner_present: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct File {
    pub path: PathBuf,
    pub name: String,
    pub mime: String,
    pub size: i64,
}

/// One message an allowed handle sent.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub rowid: i64,
    pub guid: String,
    pub handle: String,
    pub text: String,
    /// Unix seconds.
    pub sent: i64,
    pub chat: Option<Chat>,
    pub files: Vec<File>,
}

pub struct Reader {
    db: Connection,
    pub caps: Caps,
    /// Where `~/Library/Messages` is for attachment paths, beside the database.
    messages: PathBuf,
}

/// Messages' dates are seconds since 2001 before High Sierra and nanoseconds after.
pub fn unix_seconds(date: i64) -> i64 {
    let seconds = if date.abs() > 1_000_000_000_000 { date / 1_000_000_000 } else { date };
    seconds + APPLE_EPOCH
}

/// A handle as Messages stores it: emails in lower case, phone numbers without spaces or punctuation.
pub fn normalise(handle: &str) -> String {
    let handle = handle.trim();
    if handle.contains('@') {
        return handle.to_lowercase();
    }
    handle
        .chars()
        .enumerate()
        .filter(|(index, c)| c.is_ascii_digit() || (*index == 0 && *c == '+'))
        .map(|(_, c)| c)
        .collect()
}

/// Whether the file can be opened at all: `EPERM` means no Full Disk Access.
pub fn probe(path: &Path) -> Result<(), OpenError> {
    match std::fs::File::open(path) {
        Ok(_) => Ok(()),
        // EPERM, or EACCES on older systems.
        Err(error) if matches!(error.raw_os_error(), Some(1 | 13)) => Err(OpenError::NoAccess),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(OpenError::Missing),
        Err(error) => Err(OpenError::Unreadable(error.to_string())),
    }
}

impl Reader {
    /// Opens the database read-only where it is; it is never copied.
    pub fn open(path: &Path) -> Result<Self, OpenError> {
        probe(path)?;
        let uri = format!("file:{}?mode=ro", path.display());
        let db = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| OpenError::Unreadable(error.to_string()))?;
        db.busy_timeout(std::time::Duration::from_secs(2))
            .map_err(|error| OpenError::Unreadable(error.to_string()))?;
        let caps = caps(&db).map_err(|error| OpenError::Unreadable(error.to_string()))?;
        let messages = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Ok(Self { db, caps, messages })
    }

    /// The newest message's row, so a first start skips everything already there.
    pub fn newest(&self) -> rusqlite::Result<i64> {
        self.db.query_row("SELECT coalesce(max(ROWID),0) FROM message", [], |row| row.get(0))
    }

    /// Messages in rows `after` to `upto` that one of `handles` sent over iMessage, oldest first, at most a page.
    /// Chats report whether one of `owners` is in them.
    pub fn read(&self, after: i64, upto: i64, handles: &[String], owners: &[String]) -> rusqlite::Result<Vec<Row>> {
        if handles.is_empty() {
            return Ok(Vec::new());
        }
        let allowed = serde_json::to_string(&handles.iter().map(|h| normalise(h)).collect::<Vec<_>>()).unwrap();
        let owners = serde_json::to_string(&owners.iter().map(|h| normalise(h)).collect::<Vec<_>>()).unwrap();
        let body = if self.caps.attributed_body { "m.attributedBody" } else { "NULL" };
        let group = if self.caps.chat_style {
            "c.style=43"
        } else {
            "(SELECT count(*) FROM chat_handle_join g WHERE g.chat_id=c.ROWID)>1"
        };
        let mut filters = String::from(" AND m.is_from_me=0");
        if self.caps.service {
            // SMS is never read, so a reply never goes out as one.
            filters.push_str(" AND m.service='iMessage'");
        }
        if self.caps.associated {
            filters.push_str(" AND coalesce(m.associated_message_type,0)=0");
        }
        let sql = format!(
            "SELECT m.ROWID, m.guid, m.text, {body}, m.date, h.id, c.guid, {group},
               EXISTS(SELECT 1 FROM chat_handle_join o JOIN handle oh ON oh.ROWID=o.handle_id
                      WHERE o.chat_id=c.ROWID AND lower(oh.id) IN (SELECT value FROM json_each(?3)))
             FROM message m
             JOIN handle h ON h.ROWID=m.handle_id
             LEFT JOIN chat_message_join j ON j.message_id=m.ROWID
             LEFT JOIN chat c ON c.ROWID=j.chat_id
             WHERE m.ROWID>?1 AND m.ROWID<=?4 AND lower(h.id) IN (SELECT value FROM json_each(?2)){filters}
             ORDER BY m.ROWID LIMIT {PAGE}"
        );
        let mut query = self.db.prepare(&sql)?;
        let rows = query.query_map(params![after, allowed, owners, upto], |row| {
            let text: Option<String> = row.get(2)?;
            let body: Option<Vec<u8>> = row.get(3)?;
            let chat: Option<String> = row.get(6)?;
            Ok(Row {
                rowid: row.get(0)?,
                guid: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                text: text
                    .filter(|text| !text.trim().is_empty())
                    .or_else(|| body.as_deref().and_then(crate::typedstream::text))
                    .unwrap_or_default(),
                sent: unix_seconds(row.get::<_, Option<i64>>(4)?.unwrap_or_default()),
                handle: row.get(5)?,
                chat: chat.map(|guid| Chat {
                    guid,
                    group: row.get::<_, Option<bool>>(7).ok().flatten().unwrap_or(false),
                    owner_present: row.get::<_, Option<bool>>(8).ok().flatten().unwrap_or(false),
                }),
                files: Vec::new(),
            })
        })?;
        let mut out = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        if self.caps.attachments {
            for row in &mut out {
                row.files = self.files(row.rowid)?;
            }
        }
        // The object replacement character stands for an attachment in the text.
        for row in &mut out {
            row.text = row.text.replace('\u{fffc}', "").trim().to_owned();
        }
        Ok(out)
    }

    /// The files of a message already selected.
    fn files(&self, message: i64) -> rusqlite::Result<Vec<File>> {
        let mut query = self.db.prepare_cached(
            "SELECT a.filename, a.mime_type, a.transfer_name, a.total_bytes FROM message_attachment_join j
             JOIN attachment a ON a.ROWID=j.attachment_id WHERE j.message_id=? ORDER BY a.ROWID",
        )?;
        let rows = query.query_map([message], |row| {
            let path: Option<String> = row.get(0)?;
            let name: Option<String> = row.get(2)?;
            Ok((path, row.get::<_, Option<String>>(1)?, name, row.get::<_, Option<i64>>(3)?))
        })?;
        let mut files = Vec::new();
        for row in rows {
            let (Some(path), mime, name, size) = row? else { continue };
            let path = self.resolve(&path);
            let name = name
                .filter(|name| !name.is_empty())
                .or_else(|| path.file_name().map(|name| name.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "attachment".into());
            files.push(File {
                path,
                name,
                mime: mime.unwrap_or_else(|| "application/octet-stream".into()),
                size: size.unwrap_or_default(),
            });
        }
        Ok(files)
    }

    /// `~/Library/Messages/...` beside this database; any other path as written.
    fn resolve(&self, path: &str) -> PathBuf {
        match path.strip_prefix("~/Library/Messages/") {
            Some(rest) => self.messages.join(rest),
            None => PathBuf::from(path),
        }
    }
}

fn columns(db: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut query = db.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = query.query_map([], |row| row.get::<_, String>(1))?;
    names.collect()
}

/// Reads the schema into flags; a database without the core tables is refused.
pub fn caps(db: &Connection) -> rusqlite::Result<Caps> {
    let message = columns(db, "message")?;
    let chat = columns(db, "chat")?;
    let handle = columns(db, "handle")?;
    let has = |list: &[String], name: &str| list.iter().any(|column| column.eq_ignore_ascii_case(name));
    let core = ["ROWID", "guid", "text", "handle_id", "date", "is_from_me"].iter().all(|name| has(&message, name))
        && has(&handle, "id")
        && has(&chat, "guid")
        && !columns(db, "chat_message_join")?.is_empty()
        && !columns(db, "chat_handle_join")?.is_empty();
    if !core {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(Caps {
        attributed_body: has(&message, "attributedBody"),
        associated: has(&message, "associated_message_type"),
        chat_style: has(&chat, "style"),
        service: has(&message, "service"),
        attachments: !columns(db, "attachment")?.is_empty() && !columns(db, "message_attachment_join")?.is_empty(),
    })
}
