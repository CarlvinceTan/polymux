//! `polymux-imessage probe [--db <chat.db>]`: whether this Mac's `chat.db` has every table and column the reader
//! queries, and whether Messages may be automated. It reads the schema alone (`sqlite_master` names and
//! `PRAGMA user_version` and `table_info`), never a row of a data table, and sends no Apple event. The report's
//! `tables` are what `e2e/imessage-schema.json` keeps to build the e2e's fake `chat.db`.

use crate::reader::{self, OpenError};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

/// Every table the reader names, with the columns it reads; `optional` ones only when they exist.
pub const NEEDED: &[(&str, &[&str], &[&str])] = &[
    ("message", &["ROWID", "guid", "text", "handle_id", "date", "is_from_me"], &["attributedBody", "service", "associated_message_type"]),
    ("handle", &["ROWID", "id"], &[]),
    ("chat", &["ROWID", "guid"], &["style"]),
    ("chat_message_join", &["chat_id", "message_id"], &[]),
    ("chat_handle_join", &["chat_id", "handle_id"], &[]),
    ("attachment", &[], &["ROWID", "filename", "mime_type", "transfer_name", "total_bytes"]),
    ("message_attachment_join", &[], &["message_id", "attachment_id"]),
];

/// The only statements the probe runs. `{table}` is a name `TABLES` returned, quoted.
pub const TABLES: &str = "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name";
pub const VERSION: &str = "PRAGMA user_version";
pub const COLUMNS: &str = "PRAGMA table_info(\"{table}\")";

fn open(path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let tried = Connection::open_with_flags(format!("file:{}?mode=ro", path.display()), flags)
        .and_then(|db| db.query_row(VERSION, [], |_| Ok(())).map(|()| db));
    match tried {
        Ok(db) => Ok(db),
        Err(_) => Connection::open_with_flags(format!("file:{}?mode=ro&immutable=1", path.display()), flags)
            .map_err(|error| error.to_string()),
    }
}

fn columns(db: &Connection, table: &str) -> rusqlite::Result<Vec<serde_json::Value>> {
    let mut query = db.prepare(&COLUMNS.replace("{table}", &table.replace('"', "\"\"")))?;
    let rows = query.query_map([], |row| {
        Ok(serde_json::json!({
            "name": row.get::<_, String>(1)?,
            "type": row.get::<_, String>(2)?,
            "notnull": row.get::<_, i64>(3)? != 0,
            "default": row.get::<_, Option<String>>(4)?,
            "pk": row.get::<_, i64>(5)?,
        }))
    })?;
    rows.collect()
}

/// The report, and whether the reader would work with this database.
pub fn run(path: &Path) -> (serde_json::Value, bool) {
    let automation = crate::macos::automation().name();
    if let Err(error) = reader::probe(path) {
        let reason = match error {
            OpenError::NoAccess => "no Full Disk Access".to_owned(),
            OpenError::Missing => "missing".to_owned(),
            OpenError::Unreadable(why) => why,
        };
        return (serde_json::json!({ "db": path, "fullDiskAccess": false, "error": reason, "automation": automation }), false);
    }
    let report = || -> Result<serde_json::Value, String> {
        let db = open(path)?;
        let text = |error: rusqlite::Error| error.to_string();
        let version: i64 = db.query_row(VERSION, [], |row| row.get(0)).map_err(text)?;
        let names: Vec<String> =
            db.prepare(TABLES).map_err(text)?.query_map([], |row| row.get(0)).map_err(text)?.collect::<Result<_, _>>().map_err(text)?;
        let mut tables = serde_json::Map::new();
        let mut missing = Vec::new();
        for (table, required, optional) in NEEDED {
            if !names.iter().any(|name| name == table) {
                missing.push(table.to_string());
                continue;
            }
            let found = columns(&db, table).map_err(text)?;
            let has = |column: &str| found.iter().any(|c| c["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(column)));
            for column in required.iter() {
                // ROWID is implicit when a table doesn't name it.
                if !has(column) && *column != "ROWID" {
                    missing.push(format!("{table}.{column}"));
                }
            }
            let absent: Vec<&str> = optional.iter().copied().filter(|c| !has(c) && *c != "ROWID").collect();
            tables.insert(table.to_string(), serde_json::json!({ "columns": found, "optionalAbsent": absent }));
        }
        let caps = reader::caps(&db).map(|c| format!("{c:?}")).map_err(text);
        Ok(serde_json::json!({
            "db": path, "fullDiskAccess": true, "userVersion": version, "tableNames": names, "tables": tables,
            "missing": missing, "caps": caps.as_ref().ok(), "capsError": caps.err(), "automation": automation,
        }))
    };
    match report() {
        Ok(value) => {
            let ok = value["missing"].as_array().is_some_and(Vec::is_empty) && value["capsError"].is_null();
            (value, ok)
        }
        Err(error) => (serde_json::json!({ "db": path, "fullDiskAccess": true, "error": error, "automation": automation }), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probe_reads_the_schema_of_every_generation_and_no_rows() {
        let dir = std::env::temp_dir().join(format!("polymux-imessage-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for version in crate::fixtures::VERSIONS {
            let path = dir.join(format!("{version}.db"));
            let db = crate::fixtures::create(&path, version);
            crate::fixtures::insert(&db, version, &crate::fixtures::Message { handle: "+15550001111", text: "secret", ..Default::default() });
            drop(db);
            let (report, ok) = run(&path);
            assert!(ok, "{version}: {report}");
            assert!(!report.to_string().contains("secret") && !report.to_string().contains("+1555"), "no row is read");
        }
        let (report, ok) = run(&dir.join("absent.db"));
        assert!(!ok && report["error"] == "missing", "{report}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
