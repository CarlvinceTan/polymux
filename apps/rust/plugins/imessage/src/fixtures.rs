//! Synthetic `chat.db` files shaped like each macOS generation's schema: tables and columns only, with generated rows
//! and typedstream blobs. No real message is ever used.

use rusqlite::{Connection, params};
use std::path::Path;

/// The schema generations the reader is tested against, oldest first.
pub const VERSIONS: &[&str] = &["10.10", "10.13", "11", "13", "15", "26"];

/// Creates a database at `path` with the tables `version` has.
pub fn create(path: &Path, version: &str) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    let modern = version != "10.10";
    let mut message = String::from(
        "ROWID INTEGER PRIMARY KEY AUTOINCREMENT, guid TEXT UNIQUE NOT NULL, text TEXT, replace INTEGER DEFAULT 0,
         service_center TEXT, handle_id INTEGER DEFAULT 0, subject TEXT, country TEXT, version INTEGER DEFAULT 0,
         type INTEGER DEFAULT 0, service TEXT, account TEXT, date INTEGER, date_read INTEGER, date_delivered INTEGER,
         is_delivered INTEGER DEFAULT 0, is_finished INTEGER DEFAULT 0, is_from_me INTEGER DEFAULT 0,
         cache_has_attachments INTEGER DEFAULT 0, cache_roomnames TEXT",
    );
    if modern {
        message.push_str(", attributedBody BLOB, associated_message_guid TEXT, associated_message_type INTEGER DEFAULT 0");
    }
    if matches!(version, "11" | "13" | "15" | "26") {
        message.push_str(", thread_originator_guid TEXT, destination_caller_id TEXT");
    }
    if matches!(version, "13" | "15" | "26") {
        message.push_str(", date_edited INTEGER DEFAULT 0, date_retracted INTEGER DEFAULT 0, part_count INTEGER");
    }
    if matches!(version, "15" | "26") {
        message.push_str(", is_stewie INTEGER DEFAULT 0, scheduled_type INTEGER DEFAULT 0");
    }
    let chat_style = if modern { ", style INTEGER" } else { "" };
    db.execute_batch(&format!(
        "CREATE TABLE message({message});
         CREATE TABLE handle(ROWID INTEGER PRIMARY KEY AUTOINCREMENT UNIQUE, id TEXT NOT NULL, country TEXT,
           service TEXT NOT NULL, uncanonicalized_id TEXT, UNIQUE(id, service));
         CREATE TABLE chat(ROWID INTEGER PRIMARY KEY AUTOINCREMENT, guid TEXT UNIQUE NOT NULL{chat_style},
           state INTEGER, account_id TEXT, chat_identifier TEXT, service_name TEXT, display_name TEXT);
         CREATE TABLE chat_message_join(chat_id INTEGER, message_id INTEGER, PRIMARY KEY(chat_id, message_id));
         CREATE TABLE chat_handle_join(chat_id INTEGER, handle_id INTEGER, UNIQUE(chat_id, handle_id));
         CREATE TABLE attachment(ROWID INTEGER PRIMARY KEY AUTOINCREMENT, guid TEXT UNIQUE NOT NULL, created_date INTEGER,
           filename TEXT, uti TEXT, mime_type TEXT, transfer_state INTEGER, is_outgoing INTEGER, transfer_name TEXT,
           total_bytes INTEGER);
         CREATE TABLE message_attachment_join(message_id INTEGER, attachment_id INTEGER, UNIQUE(message_id, attachment_id));"
    ))
    .unwrap();
    db
}

/// A generated message.
pub struct Message<'a> {
    pub handle: &'a str,
    pub text: &'a str,
    pub from_me: bool,
    pub service: &'a str,
    /// A group chat's GUID and its members, else a one-to-one chat with `handle`.
    pub group: Option<(&'a str, &'a [&'a str])>,
    /// A reaction rather than a message.
    pub reaction: bool,
    pub files: &'a [(&'a str, &'a str)],
}

impl Default for Message<'_> {
    fn default() -> Self {
        Self { handle: "", text: "", from_me: false, service: "iMessage", group: None, reaction: false, files: &[] }
    }
}

fn next() -> u64 {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn handle(db: &Connection, id: &str, service: &str) -> i64 {
    db.execute("INSERT OR IGNORE INTO handle(id, service) VALUES(?, ?)", params![id, service]).unwrap();
    db.query_row("SELECT ROWID FROM handle WHERE id=? AND service=?", params![id, service], |row| row.get(0)).unwrap()
}

fn chat(db: &Connection, guid: &str, group: bool, members: &[i64]) -> i64 {
    let style = db.prepare("SELECT style FROM chat").is_ok();
    if style {
        db.execute(
            "INSERT OR IGNORE INTO chat(guid, style, chat_identifier) VALUES(?, ?, ?)",
            params![guid, if group { 43 } else { 45 }, guid],
        )
        .unwrap();
    } else {
        db.execute("INSERT OR IGNORE INTO chat(guid, chat_identifier) VALUES(?, ?)", params![guid, guid]).unwrap();
    }
    let id: i64 = db.query_row("SELECT ROWID FROM chat WHERE guid=?", [guid], |row| row.get(0)).unwrap();
    for member in members {
        db.execute("INSERT OR IGNORE INTO chat_handle_join VALUES(?, ?)", params![id, member]).unwrap();
    }
    id
}

/// Adds `message` the way Messages does for `version`: newer systems keep the text only in `attributedBody`, and
/// date it in nanoseconds.
pub fn insert(db: &Connection, version: &str, message: &Message<'_>) -> i64 {
    let sender = handle(db, message.handle, message.service);
    let (chat_guid, members): (String, Vec<i64>) = match message.group {
        Some((guid, members)) => (guid.into(), members.iter().map(|m| handle(db, m, message.service)).collect()),
        None => (format!("{};-;{}", message.service, message.handle), vec![sender]),
    };
    let chat = chat(db, &chat_guid, message.group.is_some(), &members);
    let seconds = 700_000_000i64;
    let date = if version == "10.10" { seconds } else { seconds * 1_000_000_000 };
    let guid = format!("G-{}", next());
    let modern_text = matches!(version, "13" | "15" | "26");
    let text = (!modern_text).then_some(message.text);
    if version == "10.10" {
        db.execute(
            "INSERT INTO message(guid, text, handle_id, service, date, is_from_me) VALUES(?, ?, ?, ?, ?, ?)",
            params![guid, text, sender, message.service, date, message.from_me],
        )
        .unwrap();
    } else {
        db.execute(
            "INSERT INTO message(guid, text, attributedBody, handle_id, service, date, is_from_me, associated_message_type)
             VALUES(?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                guid,
                text,
                crate::typedstream::archive(message.text),
                sender,
                message.service,
                date,
                message.from_me,
                if message.reaction { 2000 } else { 0 }
            ],
        )
        .unwrap();
    }
    let id = db.last_insert_rowid();
    db.execute("INSERT INTO chat_message_join VALUES(?, ?)", params![chat, id]).unwrap();
    for (path, mime) in message.files {
        db.execute(
            "INSERT INTO attachment(guid, filename, mime_type, transfer_name, total_bytes) VALUES(?, ?, ?, ?, 3)",
            params![format!("A-{}", next()), path, mime, Path::new(path).file_name().unwrap().to_str()],
        )
        .unwrap();
        db.execute("INSERT INTO message_attachment_join VALUES(?, ?)", params![id, db.last_insert_rowid()]).unwrap();
    }
    id
}
