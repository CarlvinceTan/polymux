use crate::Store;
use rusqlite::{Connection, Transaction, params};
use serde::Serialize;

const COPIED: &[&str] = &[
    "agents",
    "agent_definitions",
    "threads",
    "thread_members",
    "messages",
    "events",
    "attachments",
    "media_index",
    "media_vectors",
    "search_entities",
    "jobs",
    "runs",
    "effects",
    "deliveries",
    "task_threads",
    "tasks",
    "open_work",
    "routines",
    "routine_failures",
    "routine_watches",
    "triggers",
    "trigger_events",
    "proactivity",
    "memory_reviews",
    "mcp_bindings",
    "project_members",
];
const KEPT: &[&str] = &["deleted_agents", "mcp_servers", "projects"];
const HANDLED: &[&str] = &["sections", "messages_fts", "plugin_chats"];
const SKIPPED: &[&str] = &[
    "channel_codes",
    "channel_jobs",
    "channel_links",
    "channel_media",
    "channel_misses",
    "channel_pending",
    "channel_reads",
    "cleanups",
    "credentials",
    "group_sessions",
    "notices",
    "plugin_layout",
    "plugins",
    "push_devices",
    "push_queue",
    "run_submissions",
    "sessions",
    "sidebar_audit",
    "sidebar_events",
    "sidebar_sources",
    "vault_items",
    "vault_meta",
];
const UNASSIGNED: &str = "__unassigned__";

pub fn merge_rules() -> impl Iterator<Item = &'static str> {
    [COPIED, KEPT, HANDLED, SKIPPED]
        .into_iter()
        .flat_map(|tables| tables.iter().copied())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Merged {
    pub bots: i64,
    pub chats: i64,
}

#[derive(Debug)]
pub enum MergeError {
    Database(rusqlite::Error),
    Table(&'static str, rusqlite::Error),
    Transform(rusqlite::Error),
    SectionTaken(String),
}

impl From<rusqlite::Error> for MergeError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl std::fmt::Display for MergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => error.fmt(f),
            Self::Table(table, error) => write!(f, "merge {table}: {error}"),
            Self::Transform(error) => write!(f, "merge: {error}"),
            Self::SectionTaken(name) => write!(f, "the section name {name:?} is taken"),
        }
    }
}

impl std::error::Error for MergeError {}

impl Store {
    /// Imports the SQLite rows from an existing server, without moving its files or secrets.
    pub fn merge(
        &mut self,
        source: &str,
        name: &str,
        from: &str,
        to: &str,
    ) -> Result<Merged, MergeError> {
        self.0.execute("ATTACH DATABASE ? AS src", [source])?;
        let merged = (|| {
            let tx = self.0.transaction()?;
            let result = merge(&tx, name, from, to)?;
            tx.commit()?;
            Ok(result)
        })();
        let _ = self.0.execute("DETACH DATABASE src", []);
        merged
    }

    pub fn rebase(&self, from: &str, to: &str) -> rusqlite::Result<()> {
        rebase(&self.0, from, to, false)
    }

    /// The receipt and the path changes commit together, even when the new root
    /// is nested under the old one and a second rewrite would corrupt the paths.
    pub fn rebase_move(&mut self, id: &str, from: &str, to: &str) -> rusqlite::Result<()> {
        let tx = self.0.transaction()?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS main.move_receipt(id TEXT PRIMARY KEY)")?;
        if tx.execute("INSERT OR IGNORE INTO main.move_receipt VALUES(?)", [id])? != 0 {
            rebase(&tx, from, to, false)?;
        }
        tx.commit()
    }

    pub fn finish_rebase(&self) -> rusqlite::Result<()> {
        self.0
            .execute_batch("DROP TABLE IF EXISTS main.move_receipt")
    }
}

fn merge(tx: &Transaction<'_>, name: &str, from: &str, to: &str) -> Result<Merged, MergeError> {
    let section = merge_sections(tx, name)?;
    // An untouched default bot from there would only duplicate this server's.
    let dropped = crate::default_bot::untouched_defaults(tx, "src")?;
    for (tables, mode, skip) in [(COPIED, "", &dropped[..]), (KEPT, "OR IGNORE", &[][..])] {
        for &table in tables {
            copy_rows(tx, table, mode, skip).map_err(|error| MergeError::Table(table, error))?;
        }
    }
    for step in [
        "INSERT INTO main.messages_fts(message_id,thread_id,body) SELECT message_id,thread_id,body FROM src.messages_fts",
        "INSERT INTO main.plugin_chats(name,thread_id) SELECT name,thread_id FROM src.plugin_chats WHERE name IN (SELECT name FROM main.plugins)",
        "UPDATE main.routines SET next_at=NULL,data=json_set(data,'$.status','paused')
         WHERE id IN (SELECT id FROM src.routines) AND json_extract(data,'$.status') IN ('pending','active')",
        "UPDATE main.triggers SET data=json_set(data,'$.enabled',json('false')) WHERE id IN (SELECT id FROM src.triggers)",
        "UPDATE main.proactivity SET next_at=NULL,data=json_set(data,'$.enabled',json('false')) WHERE agent_id IN (SELECT agent_id FROM src.proactivity)",
        "UPDATE main.tasks SET status='parked',next_at=NULL,data=json_set(data,'$.status','parked')
         WHERE id IN (SELECT id FROM src.tasks) AND status='sleeping'",
    ] {
        tx.execute(step, []).map_err(MergeError::Transform)?;
    }
    tx.execute(
        "UPDATE main.threads SET section_id=? WHERE id IN (SELECT id FROM src.threads) AND (section_id IS NULL OR section_id=?)",
        params![section, UNASSIGNED],
    )?;
    rebase(tx, from, to, true)?;
    tag_bots(tx, name)?;
    let dropped = dropped.len() as i64;
    Ok(tx.query_row(
        "SELECT (SELECT count(*) FROM src.agents),(SELECT count(*) FROM src.threads)",
        [],
        |row| {
            Ok(Merged {
                bots: row.get::<_, i64>(0)? - dropped,
                chats: row.get::<_, i64>(1)? - dropped,
            })
        },
    )?)
}

// Rows of the skipped bots stay behind.
fn copy_rows(
    tx: &Transaction<'_>,
    table: &str,
    mode: &str,
    skip: &[String],
) -> rusqlite::Result<()> {
    let names = {
        let mut query = tx.prepare("SELECT name FROM pragma_table_info(?,'main')")?;
        query
            .query_map([table], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut keys = vec!["agent_id", "thread_id", "source_agent", "target_agent"];
    if matches!(table, "agents" | "threads") {
        keys.push("id");
    }
    let marks = vec!["?"; skip.len()].join(",");
    let filter = if skip.is_empty() {
        String::new()
    } else {
        names
            .iter()
            .filter(|name| keys.contains(&name.as_str()))
            .map(|name| format!("coalesce(s.\"{name}\",'') NOT IN ({marks})"))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let filter = if filter.is_empty() {
        String::new()
    } else {
        format!(" WHERE {filter}")
    };
    let repeats = filter.matches(" NOT IN ").count();
    let args: Vec<&String> = (0..repeats).flat_map(|_| skip.iter()).collect();
    let columns: Vec<String> = names
        .iter()
        .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
        .collect();
    let selected = columns
        .iter()
        .map(|name| format!("s.{name}"))
        .collect::<Vec<_>>()
        .join(",");
    let columns = columns.join(",");
    tx.execute(
        &format!(
            "INSERT {mode} INTO main.{table}({columns}) SELECT {selected} FROM src.{table} s{filter}"
        ),
        rusqlite::params_from_iter(args),
    )?;
    Ok(())
}

fn merge_sections(tx: &Transaction<'_>, name: &str) -> Result<String, MergeError> {
    let mut position: f64 = tx.query_row(
        "SELECT coalesce(max(position),0) FROM main.sections",
        [],
        |row| row.get(0),
    )?;
    let sections = {
        let mut query = tx.prepare("SELECT id,name,collapsed,created_at,updated_at FROM src.sections WHERE id!=? ORDER BY position")?;
        query
            .query_map([UNASSIGNED], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, label, collapsed, created, updated) in sections {
        let label = free_section(tx, &label, name)?;
        position += 1.0;
        tx.execute(
            "INSERT INTO main.sections(id,name,position,collapsed,created_at,updated_at) VALUES(?,?,?,?,?,?)",
            params![id, label, position, collapsed, created, updated],
        )?;
    }
    let label = free_section(tx, name, name)?;
    let (id, now): (String, String) = tx.query_row(
        "SELECT 'merged-'||lower(hex(randomblob(12))),strftime('%Y-%m-%dT%H:%M:%SZ','now')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    tx.execute(
        "INSERT INTO main.sections(id,name,position,collapsed,created_at,updated_at) VALUES(?,?,?,0,?,?)",
        params![id, label, position + 1.0, now, now],
    )?;
    Ok(id)
}

fn free_section(tx: &Transaction<'_>, wanted: &str, source: &str) -> Result<String, MergeError> {
    for candidate in [wanted.to_owned(), format!("{wanted} ({source})")] {
        let taken: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sections WHERE name=? COLLATE NOCASE)",
            [&candidate],
            |row| row.get(0),
        )?;
        if !taken {
            return Ok(candidate);
        }
    }
    Err(MergeError::SectionTaken(wanted.to_owned()))
}

fn tag_bots(tx: &Transaction<'_>, name: &str) -> rusqlite::Result<()> {
    let clashes = {
        let mut query = tx.prepare(
            "SELECT s.id,json_extract(s.data,'$.name') FROM src.agents s
             WHERE EXISTS(SELECT 1 FROM main.agents a WHERE a.id NOT IN (SELECT id FROM src.agents)
             AND json_extract(a.data,'$.name')=json_extract(s.data,'$.name') COLLATE NOCASE)",
        )?;
        query
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, label) in clashes {
        let label = format!("{label} ({name})");
        tx.execute(
            "UPDATE main.agents SET data=json_set(data,'$.name',?) WHERE id=?",
            params![label, id],
        )?;
        tx.execute("UPDATE main.agent_definitions SET data=json_set(data,'$.agent.name',?) WHERE agent_id=?", params![label, id])?;
    }
    Ok(())
}

fn rebase(db: &Connection, from: &str, to: &str, imported: bool) -> rusqlite::Result<()> {
    if !from.is_empty() && from != to {
        let source = format!("{}/", from.trim_end_matches('/'));
        let target = format!("{}/", to.trim_end_matches('/'));
        let filter = if imported {
            " AND id IN (SELECT id FROM src.attachments)"
        } else {
            ""
        };
        db.execute(
            &format!(
                "UPDATE main.attachments SET path=?2||substr(path,length(?1)+1)
                WHERE substr(path,1,length(?1))=?1{filter}"
            ),
            params![source, target],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebase_retries_once_per_move_and_only_below_the_source() {
        let mut store = Store::new(Connection::open_in_memory().unwrap());
        store.0.execute_batch(
            "CREATE TABLE attachments(id INTEGER PRIMARY KEY, path TEXT);
             INSERT INTO attachments VALUES(1,'/É/a/图'),(2,'/É-old/a'),(3,'/É/new/b');
             CREATE TRIGGER fail BEFORE UPDATE ON attachments BEGIN SELECT RAISE(ABORT,'busy'); END;"
        ).unwrap();
        assert!(store.rebase_move("move", "/É", "/É/new").is_err());
        store.0.execute_batch("DROP TRIGGER fail").unwrap();
        for _ in 0..2 {
            store.rebase_move("move", "/É", "/É/new").unwrap();
        }
        let paths: String = store
            .0
            .query_row(
                "SELECT group_concat(path,',' ORDER BY id) FROM attachments",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(paths, "/É/new/a/图,/É-old/a,/É/new/new/b");
    }

    #[test]
    fn merge_leaves_local_attachments_under_the_same_prefix_alone() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE attachments(id INTEGER PRIMARY KEY, path TEXT);
             INSERT INTO attachments VALUES(1,'/old/here'),(2,'/old/there');
             ATTACH DATABASE ':memory:' AS src;
             CREATE TABLE src.attachments(id INTEGER PRIMARY KEY);
             INSERT INTO src.attachments VALUES(2);",
        )
        .unwrap();
        rebase(&db, "/old", "/new", true).unwrap();
        let paths: String = db
            .query_row(
                "SELECT group_concat(path,',' ORDER BY id) FROM attachments",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(paths, "/old/here,/new/there");
    }
}
