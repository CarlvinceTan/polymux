use polymux_store::Store;
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const MAX_TEXT: usize = 256 << 10;
const UNSUPPORTED: &str =
    "unsupported PiG transcript; only completed, linear direct text can be imported";

#[derive(Serialize)]
struct Message {
    role: &'static str,
    parts: Vec<String>,
    model: Option<String>,
}

pub(crate) struct Staged {
    source: String,
    path: PathBuf,
    destination: String,
    committed: bool,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Staged {
    pub(crate) async fn open(worker: &Path, sessions: &Path, source: String) -> Result<Self> {
        let id = source.strip_prefix("durable:").ok_or(UNSUPPORTED)?;
        let conversation = id.parse::<i64>()?;
        if conversation <= 0 || conversation.to_string() != id {
            return Err(UNSUPPORTED.into());
        }
        let data = sessions.parent().ok_or("missing PiG data directory")?;
        let payload = serde_json::to_vec(&history(&data.join("durable.db"), conversation)?)?;
        if payload.len() > 512 << 10 {
            return Err("PiG transcript exceeds import budget".into());
        }
        match DirBuilder::new().mode(0o700).create(sessions) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        if sessions.canonicalize()? != sessions {
            return Err("PiG import refuses a linked transcript directory".into());
        }
        // A previous process may have created octet/ without syncing its parent.
        File::open(data)?.sync_all()?;
        let mut nonce = [0; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "PiG import randomness unavailable")?;
        let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        let name = format!("pig-{nonce}.jsonl");
        let path = sessions.join(&name);
        let destination = format!(
            "octet:{}",
            path.to_str().ok_or("non-UTF-8 transcript path")?
        );
        let staged = Self {
            source,
            path,
            destination,
            committed: false,
        };
        let mut child = Command::new(worker)
            .current_dir(sessions)
            .arg("--import-pig")
            .arg(name)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        timeout(Duration::from_secs(20), async {
            let mut input = child.stdin.take().ok_or("missing PiG import input")?;
            input.write_all(&payload).await?;
            drop(input);
            if !child.wait().await?.success() {
                return Err("Octet worker could not import PiG history".into());
            }
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        })
        .await??;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&staged.path)?;
        if !file.metadata()?.is_file() {
            return Err("Octet import did not create a regular file".into());
        }
        file.sync_all()?;
        File::open(sessions)?.sync_all()?;
        Ok(staged)
    }

    pub(crate) fn commit(&mut self, store: &Store, agent: &str) -> rusqlite::Result<()> {
        // Preserve the staged file if the SQLite write outcome is uncertain.
        self.committed = true;
        store.migrate_pig_session(agent, &self.source, &self.destination)?;
        Ok(())
    }
}

fn history(file: &Path, id: i64) -> Result<Vec<Message>> {
    let db = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    read_history(&db, id)
}

fn read_history(db: &Connection, id: i64) -> Result<Vec<Message>> {
    let tx = db.unchecked_transaction()?;
    let valid: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM conversations WHERE id=?1 AND owner_conversation_id IS NULL
          AND owner_task_id IS NULL AND record=json_object('id',id))
         AND NOT EXISTS(SELECT 1 FROM tasks WHERE conversation_id=?1 AND status!='terminal')
         AND NOT EXISTS(SELECT 1 FROM submissions WHERE conversation_id=?1 AND status!='done')",
        [id],
        |row| row.get(0),
    )?;
    if !valid {
        return Err(UNSUPPORTED.into());
    }
    let mut query = tx.prepare(
        "SELECT head, CASE WHEN length(CAST(record AS BLOB)) <= ?2 THEN record END
         FROM entries WHERE conversation_id=?1 ORDER BY id LIMIT 1025",
    )?;
    let mut rows = query.query((id, MAX_TEXT as i64))?;
    let mut messages = Vec::new();
    let mut bytes = 0;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        count += 1;
        let head: Option<i64> = row.get(0)?;
        let raw: Option<String> = row.get(1)?;
        let raw = raw.ok_or(UNSUPPORTED)?;
        bytes += raw.len();
        if head.is_some() || count > 1024 || bytes > MAX_TEXT {
            return Err(UNSUPPORTED.into());
        }
        let entry: Value = serde_json::from_str(&raw)?;
        if !entry["edits"].is_null() || !entry["head"].is_null() {
            return Err(UNSUPPORTED.into());
        }
        let [message] = entry["model"].as_array().ok_or(UNSUPPORTED)?.as_slice() else {
            return Err(UNSUPPORTED.into());
        };
        let (role, model) = match (entry["kind"].as_str(), message["role"].as_str()) {
            // Historical policies are not allowed to override the Rust host's system prompt.
            (Some("pi.system"), Some("system")) => continue,
            (Some("pi.user"), Some("user")) if messages.len() % 2 == 0 => ("user", None),
            (Some("pi.assistant"), Some("assistant"))
                if messages.len() % 2 == 1
                    && message["api"] == "openai-completions"
                    && message["stopReason"] == "stop" =>
            {
                (
                    "assistant",
                    Some(
                        message["model"]
                            .as_str()
                            .filter(|m| !m.is_empty())
                            .ok_or(UNSUPPORTED)?
                            .to_owned(),
                    ),
                )
            }
            _ => return Err(UNSUPPORTED.into()),
        };
        let parts = message["content"]
            .as_array()
            .filter(|parts| !parts.is_empty())
            .ok_or(UNSUPPORTED)?;
        let parts = parts
            .iter()
            .map(|part| {
                if part["type"] != "text" {
                    return Err(UNSUPPORTED);
                }
                part["text"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
                    .ok_or(UNSUPPORTED)
            })
            .collect::<std::result::Result<_, _>>()?;
        messages.push(Message { role, parts, model });
    }
    if messages.is_empty() || messages.len() % 2 != 0 {
        return Err(UNSUPPORTED.into());
    }
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_refuses_non_linear_or_unsettled_history() {
        let fixture = || {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(
            r#"
            CREATE TABLE conversations(id, owner_conversation_id, owner_task_id, record);
            CREATE TABLE tasks(conversation_id, status);
            CREATE TABLE submissions(conversation_id, status);
            CREATE TABLE entries(id, conversation_id, head, record);
            INSERT INTO conversations VALUES (2,NULL,NULL,'{"id":2}');
            INSERT INTO entries VALUES
            (8,2,NULL,'{"kind":"pi.user","model":[{"role":"user","content":[{"type":"text","text":"old question"}]}]}'),
            (12,2,NULL,'{"kind":"pi.assistant","model":[{"role":"assistant","api":"openai-completions","model":"test","stopReason":"stop","content":[{"type":"text","text":"old answer"}]}]}');
            "#,
            ).unwrap();
            db
        };
        let messages = read_history(&fixture(), 2).unwrap();
        assert_eq!(messages[0].parts, ["old question"]);
        assert_eq!(messages[1].parts, ["old answer"]);
        for statement in [
            "UPDATE conversations SET owner_conversation_id=1",
            "UPDATE entries SET head=8 WHERE id=12",
            "UPDATE entries SET record=json_set(record,'$.edits',json('[1]')) WHERE id=12",
            "UPDATE entries SET record=json_set(record,'$.kind','pi.compaction') WHERE id=12",
            "UPDATE entries SET record=json_set(record,'$.model[0].content[0].type','toolCall') WHERE id=12",
            "INSERT INTO submissions VALUES(2,'placed')",
            "INSERT INTO tasks VALUES(2,'running')",
            "DELETE FROM entries WHERE id=12",
        ] {
            let db = fixture();
            db.execute_batch(statement).unwrap();
            assert!(read_history(&db, 2).is_err(), "{statement}");
        }
    }
}
