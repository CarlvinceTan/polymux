use crate::Store;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

// A plugin's stored row: its record JSON and the chats a scoped plugin is active in.
#[derive(Clone, Debug)]
pub struct PluginRecord {
    pub name: String,
    pub data: String,
    pub chats: Vec<String>,
}

// store.PluginActivity: coordination metadata only, in Go's document order.
#[derive(Serialize)]
struct ActivityBot<'a> {
    id: &'a str,
    name: &'a str,
}

#[derive(Serialize)]
struct ActivityRun<'a> {
    id: &'a str,
    #[serde(rename = "agentID")]
    agent_id: &'a str,
    #[serde(rename = "conversationID")]
    conversation_id: &'a str,
    #[serde(rename = "parentRunID", skip_serializing_if = "Option::is_none")]
    parent_run_id: Option<&'a str>,
    status: &'a str,
    activity: &'a str,
}

#[derive(Serialize)]
struct ActivityDelivery<'a> {
    id: &'a str,
    #[serde(rename = "sourceAgentID")]
    source_agent_id: &'a str,
    #[serde(rename = "targetAgentID")]
    target_agent_id: &'a str,
    #[serde(rename = "conversationID")]
    conversation_id: &'a str,
    #[serde(rename = "parentRunID")]
    parent_run_id: &'a str,
    intent: &'a str,
    status: &'a str,
}

#[derive(Deserialize)]
struct RawText {
    #[serde(default, rename = "id")]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "agentID")]
    agent_id: String,
    #[serde(default, rename = "conversationID")]
    conversation_id: String,
    #[serde(default, rename = "parentRunID")]
    parent_run_id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    activity: String,
    #[serde(default, rename = "sourceAgentID")]
    source_agent_id: String,
    #[serde(default, rename = "targetAgentID")]
    target_agent_id: String,
    #[serde(default)]
    intent: String,
}

/// Each connection's revisions start in their own range, so a revision names one store's plugin rows across the process.
static EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts every change to `plugins` and `plugin_chats` on this connection, cascades included. The count moves inside
/// the writing statement, so a reader holding the store sees rows and revision agree. A connection that can't install
/// it has no revision, and readers fall back to the rows.
pub(crate) fn watch_revision(db: &rusqlite::Connection) {
    let base = (EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1) << 32;
    let mut sql = format!(
        "SAVEPOINT plugin_rev;
         CREATE TEMP TABLE IF NOT EXISTS plugin_rev(n INTEGER NOT NULL);
         DELETE FROM temp.plugin_rev;
         INSERT INTO temp.plugin_rev(n) VALUES({base});"
    );
    for table in ["plugins", "plugin_chats"] {
        for event in ["INSERT", "UPDATE", "DELETE"] {
            sql.push_str(&format!(
                "CREATE TEMP TRIGGER IF NOT EXISTS plugin_rev_{table}_{event} AFTER {event} ON main.{table}
                 BEGIN UPDATE temp.plugin_rev SET n=n+1; END;"
            ));
        }
    }
    sql.push_str("RELEASE plugin_rev;");
    if db.execute_batch(&sql).is_err() {
        let _ = db.execute_batch("ROLLBACK TO plugin_rev; RELEASE plugin_rev;");
    }
}

impl Store {
    /// The plugin rows' revision: equal revisions mean equal `plugins()`.
    pub fn plugin_rev(&self) -> rusqlite::Result<u64> {
        self.0
            .prepare_cached("SELECT n FROM temp.plugin_rev")?
            .query_row([], |row| row.get::<_, i64>(0))
            .map(|n| n as u64)
    }

    pub fn plugins(&self) -> rusqlite::Result<Vec<PluginRecord>> {
        let mut records = {
            let mut query = self
                .0
                .prepare("SELECT name,data FROM plugins ORDER BY name")?;
            let rows = query.query_map([], |row| {
                Ok(PluginRecord {
                    name: row.get(0)?,
                    data: row.get(1)?,
                    chats: Vec::new(),
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        {
            let mut query = self
                .0
                .prepare("SELECT name,thread_id FROM plugin_chats ORDER BY name,thread_id")?;
            let rows = query.query_map([], |row| {
                let (name, thread): (String, String) = (row.get(0)?, row.get(1)?);
                Ok((name, thread))
            })?;
            for row in rows {
                let (name, thread) = row?;
                if let Some(plugin) = records.iter_mut().find(|plugin| plugin.name == name) {
                    plugin.chats.push(thread);
                }
            }
        }
        Ok(records)
    }

    pub fn save_plugin(&self, name: &str, data: &str) -> rusqlite::Result<()> {
        self.0.execute(
            "INSERT INTO plugins(name,data) VALUES(?,?)
             ON CONFLICT(name) DO UPDATE SET data=excluded.data",
            params![name, data],
        )?;
        Ok(())
    }

    // Removing a plugin also clears the chats it was active in.
    pub fn remove_plugin(&self, name: &str) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM plugins WHERE name=?", params![name])?;
        Ok(())
    }

    pub fn set_plugin_chats(&mut self, name: &str, chats: &[String]) -> rusqlite::Result<()> {
        let tx = self.0.transaction()?;
        tx.execute("DELETE FROM plugin_chats WHERE name=?", params![name])?;
        for chat in chats {
            tx.execute(
                "INSERT OR IGNORE INTO plugin_chats(name,thread_id) VALUES(?,?)",
                params![name, chat],
            )?;
        }
        tx.commit()
    }

    pub fn plugin_layout(&self) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row("SELECT data FROM plugin_layout WHERE id=1", [], |row| {
                row.get(0)
            })
            .optional()
    }

    pub fn save_plugin_layout(&self, data: &str) -> rusqlite::Result<()> {
        self.0.execute(
            "INSERT INTO plugin_layout(id,data) VALUES(1,?)
             ON CONFLICT(id) DO UPDATE SET data=excluded.data",
            params![data],
        )?;
        Ok(())
    }

    // plugin_activity exposes bots, runs and deliveries as coordination metadata.
    pub fn plugin_activity(&self) -> rusqlite::Result<String> {
        let bots = activity_rows(&self.0, "SELECT data FROM agents ORDER BY id", |raw| {
            let value: RawText = serde_json::from_str(&raw).map_err(unreadable)?;
            polymux_settings::to_json(&ActivityBot {
                id: &value.id,
                name: &value.name,
            })
            .ok_or_else(|| unreadable("no activity document"))
        })?;
        let runs = activity_rows(
            &self.0,
            "SELECT data FROM runs ORDER BY rowid DESC LIMIT 120",
            |raw| {
                let value: RawText = serde_json::from_str(&raw).map_err(unreadable)?;
                let parent =
                    (!value.parent_run_id.is_empty()).then_some(value.parent_run_id.as_str());
                polymux_settings::to_json(&ActivityRun {
                    id: &value.id,
                    agent_id: &value.agent_id,
                    conversation_id: &value.conversation_id,
                    parent_run_id: parent,
                    status: &value.status,
                    activity: &value.activity,
                })
                .ok_or_else(|| unreadable("no activity document"))
            },
        )?;
        let deliveries = activity_rows(
            &self.0,
            "SELECT data FROM deliveries ORDER BY rowid DESC LIMIT 120",
            |raw| {
                let value: RawText = serde_json::from_str(&raw).map_err(unreadable)?;
                polymux_settings::to_json(&ActivityDelivery {
                    id: &value.id,
                    source_agent_id: &value.source_agent_id,
                    target_agent_id: &value.target_agent_id,
                    conversation_id: &value.conversation_id,
                    parent_run_id: &value.parent_run_id,
                    intent: &value.intent,
                    status: &value.status,
                })
                .ok_or_else(|| unreadable("no activity document"))
            },
        )?;
        Ok(format!(
            "{{\"bots\":{bots},\"runs\":{runs},\"deliveries\":{deliveries}}}"
        ))
    }
}

fn unreadable(reason: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        Some(reason.into().to_string()),
    )
}

// activity_rows rebuilds each stored document with only the listed fields, and an
// unreadable row fails the read as Go's generic helper does.
fn activity_rows<T: Fn(String) -> Result<String, rusqlite::Error>>(
    db: &rusqlite::Connection,
    query: &str,
    present: T,
) -> rusqlite::Result<String> {
    let mut statement = db.prepare(query)?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut items = Vec::new();
    for row in rows {
        items.push(present(row?)?);
    }
    Ok(format!("[{}]", items.join(",")))
}
