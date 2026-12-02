use crate::{ChatError, JournalError, Message, MessageEvent, Run, Store, journal, sqlite};
use rusqlite::{Connection, OpenFlags};
use std::{collections::BTreeSet, fs, path::Path, time::Duration};

impl Store {
    /// Parks interrupted tasks for review and records uncertain tool outcomes.
    pub fn recover_tasks(&self) -> rusqlite::Result<()> {
        // Go commits the task update before attempting the effects update.
        self.0.execute_batch(
            "UPDATE tasks SET status='needs_review',next_at=NULL WHERE status='running';
             UPDATE effects SET status='unknown' WHERE status='started';",
        )
    }

    /// Repairs streaming replies before recovering tasks and runs.
    pub fn recover_replies(&mut self) -> Result<(), JournalError> {
        let replies: Vec<Message> = recovery_rows(
            &self.0,
            "SELECT data FROM messages WHERE status='streaming'",
        )?;
        let resuming = self.resuming_runs()?;
        for mut reply in replies {
            if reply
                .run_id
                .as_ref()
                .is_some_and(|id| resuming.contains(id))
            {
                continue;
            }
            reply.status = "error".to_owned();
            let event = MessageEvent {
                conversation_id: reply.thread_id.clone(),
                kind: "message.error".to_owned(),
                message_id: Some(reply.id.clone()),
                error: Some(ChatError {
                    code: "interrupted".to_owned(),
                    message:
                        "The server restarted during this reply. Send another message to continue."
                            .to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let tx = self.0.transaction()?;
            journal::append(&tx, event, Some(reply))?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Reports whether a saved turn can resume without replaying a tool call.
    pub fn resume_ready(&self, run: &Run) -> bool {
        if run.attempt > 1
            || run.tool_id.is_some()
            || run.tools.iter().any(|tool| tool.status == "running")
        {
            return false;
        }
        let path = if run.conversation_id == run.agent_id {
            self.session(&run.agent_id)
        } else {
            self.group_session(&run.conversation_id, &run.agent_id)
        };
        let Ok(path) = path else { return false };
        if let Some(file) = path.strip_prefix("octet:") {
            return fs::metadata(file).is_ok_and(|info| info.len() > 0);
        }
        let Some(id) = path
            .strip_prefix("durable:")
            .and_then(|id| id.parse::<i64>().ok())
        else {
            return false;
        };
        self.durable_ready(id, run.tools.is_empty())
            .unwrap_or(false)
    }

    pub fn resuming_runs(&self) -> Result<BTreeSet<String>, JournalError> {
        let runs: Vec<Run> =
            recovery_rows(&self.0, "SELECT data FROM runs WHERE status='running'")?;
        Ok(runs
            .into_iter()
            .filter(|run| run.trigger != "routine" && self.resume_ready(run))
            .map(|run| run.id)
            .collect())
    }

    fn durable_ready(&self, id: i64, no_tools: bool) -> rusqlite::Result<bool> {
        let file: String = self.0.query_row(
            "SELECT file FROM pragma_database_list WHERE name='main'",
            [],
            |row| row.get(0),
        )?;
        let file = file.strip_prefix("file:").unwrap_or(&file);
        let file = file.split_once('?').map_or(file, |(file, _)| file);
        if file.is_empty() {
            return Ok(false);
        }
        let parent = Path::new(file).parent().unwrap_or_else(|| Path::new("."));
        let db = Connection::open_with_flags(
            parent.join("durable.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        let (kind, is_error): (String, Option<i64>) = db.query_row(
            "SELECT json_extract(record,'$.kind'), ifnull(json_extract(record,'$.model[0].isError'),0)
             FROM entries WHERE conversation_id=? ORDER BY id DESC LIMIT 1",
            [id],
            |row| Ok((row.get(0)?, sqlite::scan_int(row.get_ref(1)?))),
        )?;
        let Some(is_error) = is_error else {
            return Ok(false);
        };
        if !(kind == "pi.tool-result" && is_error == 0 || kind == "pi.user" && no_tools) {
            return Ok(false);
        }
        let live: i64 = db.query_row(
            "SELECT count(*) FROM tasks WHERE conversation_id=? AND kind='pi.tool' AND status!='terminal'",
            [id],
            |row| row.get(0),
        )?;
        Ok(live == 0)
    }
}

fn recovery_rows<T: serde::de::DeserializeOwned + Default>(
    db: &Connection,
    sql: &str,
) -> Result<Vec<T>, JournalError> {
    let mut query = db.prepare(sql)?;
    let mut rows = query.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let value = row.get_ref(0)?;
        let data = value.as_bytes().map_err(|_| {
            rusqlite::Error::InvalidColumnType(0, "data".to_owned(), value.data_type())
        })?;
        records.push(
            serde_json::from_slice::<Option<T>>(data)
                .map_err(JournalError::Decode)?
                .unwrap_or_default(),
        );
    }
    Ok(records)
}
