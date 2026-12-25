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
         CREATE TEMP TABLE IF NOT EXISTS plugin_rev(n INTEGER NOT NULL, seen INTEGER NOT NULL);
         DELETE FROM temp.plugin_rev;
         INSERT INTO temp.plugin_rev(n,seen) VALUES({base},-1);"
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

/// Queues what plugins may subscribe to as it commits: a message reaching `done` and a run ending. Rows name the
/// thing, never its content. A connection that can't install this queues nothing.
pub(crate) fn watch_events(db: &rusqlite::Connection) {
    const ENDED: &str = "('completed','failed','cancelled','interrupted')";
    let sql = format!(
        "SAVEPOINT plugin_events;
         CREATE TEMP TABLE IF NOT EXISTS plugin_events(kind TEXT NOT NULL, thread TEXT NOT NULL, item TEXT NOT NULL,
             agent TEXT NOT NULL DEFAULT '', role TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT '');
         CREATE TEMP TRIGGER IF NOT EXISTS plugin_events_message_new AFTER INSERT ON main.messages
             WHEN new.status='done'
             BEGIN INSERT INTO temp.plugin_events(kind,thread,item,role) VALUES('message.created',new.thread_id,new.id,new.role); END;
         CREATE TEMP TRIGGER IF NOT EXISTS plugin_events_message_done AFTER UPDATE OF status ON main.messages
             WHEN new.status='done' AND old.status<>'done'
             BEGIN INSERT INTO temp.plugin_events(kind,thread,item,role) VALUES('message.created',new.thread_id,new.id,new.role); END;
         CREATE TEMP TRIGGER IF NOT EXISTS plugin_events_run_new AFTER INSERT ON main.runs
             WHEN new.status IN {ENDED}
             BEGIN INSERT INTO temp.plugin_events(kind,thread,item,agent,status) VALUES('turn.finished',new.thread_id,new.id,new.agent_id,new.status); END;
         CREATE TEMP TRIGGER IF NOT EXISTS plugin_events_run_end AFTER UPDATE OF status ON main.runs
             WHEN new.status IN {ENDED} AND old.status NOT IN {ENDED}
             BEGIN INSERT INTO temp.plugin_events(kind,thread,item,agent,status) VALUES('turn.finished',new.thread_id,new.id,new.agent_id,new.status); END;
         RELEASE plugin_events;"
    );
    if db.execute_batch(&sql).is_err() {
        let _ = db.execute_batch("ROLLBACK TO plugin_events; RELEASE plugin_events;");
    }
}

/// A queued plugin event: what happened, in which thread, to which message or run.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginEvent {
    pub kind: String,
    pub thread: String,
    pub item: String,
    pub agent: String,
    pub role: String,
    pub status: String,
}

impl Store {
    /// Takes the queued plugin events, oldest first. `keep` false discards them.
    pub fn take_plugin_events(&self, keep: bool) -> rusqlite::Result<Vec<PluginEvent>> {
        let Ok(last) = self
            .0
            .prepare_cached("SELECT max(rowid) FROM temp.plugin_events")
            .and_then(|mut query| query.query_row([], |row| row.get::<_, Option<i64>>(0)))
        else {
            return Ok(Vec::new());
        };
        let Some(last) = last else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        if keep {
            let mut query = self.0.prepare_cached(
                "SELECT kind,thread,item,agent,role,status FROM temp.plugin_events WHERE rowid<=? ORDER BY rowid",
            )?;
            let rows = query.query_map([last], |row| {
                Ok(PluginEvent {
                    kind: row.get(0)?,
                    thread: row.get(1)?,
                    item: row.get(2)?,
                    agent: row.get(3)?,
                    role: row.get(4)?,
                    status: row.get(5)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        self.0
            .prepare_cached("DELETE FROM temp.plugin_events WHERE rowid<=?")?
            .execute([last])?;
        Ok(out)
    }

    /// The plugin rows' revision: equal revisions mean equal `plugins()`. A commit from another connection, which
    /// this one's triggers don't see, moves it too.
    pub fn plugin_rev(&self) -> rusqlite::Result<u64> {
        let (n, seen, version) = self
            .0
            .prepare_cached(
                "SELECT n,seen,(SELECT data_version FROM pragma_data_version()) FROM temp.plugin_rev",
            )?
            .query_row([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))
            })?;
        if version == seen {
            return Ok(n as u64);
        }
        self.0
            .prepare_cached("UPDATE temp.plugin_rev SET n=n+1, seen=?")?
            .execute([version])?;
        Ok(n as u64 + 1)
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
        self.0
            .execute("DELETE FROM channel_links WHERE plugin=?", params![name])?;
        self.0
            .execute("DELETE FROM channel_reads WHERE plugin=?", params![name])?;
        self.0
            .execute("DELETE FROM channel_jobs WHERE plugin=?", params![name])?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> (Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("polymux-plugin-events-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("polymux.db")).expect("open");
        store
            .0
            .execute_batch(
                "INSERT INTO agents(id,data) VALUES('bot','{\"id\":\"bot\"}');
                 INSERT INTO threads(id,agent_id) VALUES('bot','bot');",
            )
            .unwrap();
        (store, dir)
    }

    #[test]
    fn messages_reaching_done_and_runs_ending_are_queued_once_without_content() {
        let (store, dir) = store("queue");
        store
            .0
            .execute_batch(
                "INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m1','bot',1,'user','done','{\"text\":\"secret\"}');
                 INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m2','bot',2,'assistant','streaming','{}');
                 UPDATE messages SET data='{\"text\":\"more\"}' WHERE id='m2';
                 UPDATE messages SET status='done' WHERE id='m2';
                 UPDATE messages SET status='done', data='{}' WHERE id='m2';
                 INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES('r1','j','bot','bot','running','{}');
                 UPDATE runs SET status='completed' WHERE id='r1';
                 UPDATE runs SET status='failed' WHERE id='r1';",
            )
            .unwrap();
        let events = store.take_plugin_events(true).unwrap();
        let kinds: Vec<(&str, &str, &str)> = events
            .iter()
            .map(|event| (event.kind.as_str(), event.item.as_str(), event.status.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("message.created", "m1", ""),
                ("message.created", "m2", ""),
                ("turn.finished", "r1", "completed"),
            ]
        );
        assert_eq!(events[0].role, "user");
        assert_eq!(events[2].agent, "bot");
        // Taken events are gone; discarding takes the rest without reading them.
        assert!(store.take_plugin_events(true).unwrap().is_empty());
        store
            .0
            .execute("INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES('m3','bot',3,'user','done','{}')", [])
            .unwrap();
        assert!(store.take_plugin_events(false).unwrap().is_empty());
        assert!(store.take_plugin_events(true).unwrap().is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_revision_moves_with_cascades_and_other_connections() {
        let (store, dir) = store("revision");
        let start = store.plugin_rev().unwrap();
        assert_eq!(store.plugin_rev().unwrap(), start, "a read alone leaves it");
        store.save_plugin("p", "{}").unwrap();
        store.0.execute("INSERT INTO plugin_chats(name,thread_id) VALUES('p','bot')", []).unwrap();
        let bound = store.plugin_rev().unwrap();
        assert!(bound > start);
        // Deleting the chat drops its plugin row by cascade.
        store.0.execute_batch("DELETE FROM threads WHERE id='bot'").unwrap();
        let cascaded = store.plugin_rev().unwrap();
        assert!(cascaded > bound);
        // Another connection's write isn't seen by this one's triggers, but still moves the revision.
        let other = Store::open_existing(&dir.join("polymux.db")).unwrap();
        other.save_plugin("q", "{}").unwrap();
        assert!(store.plugin_rev().unwrap() > cascaded);
        drop((store, other));
        let _ = std::fs::remove_dir_all(dir);
    }
}
