//! Go's `child.go`: spawning a bounded child task on a sibling worker loop.
use super::*;
use crate::runs;
use ring::digest::{SHA256, digest};
use rusqlite::{OptionalExtension, params};

impl Store {
    /// Go's `Spawn`: queues a child turn on a sibling worker and returns its run.
    pub fn spawn(
        &mut self,
        parent: &str,
        call: &str,
        target: &str,
        task: &str,
        external: Option<crate::ExternalAgent>,
    ) -> Result<Run, JournalError> {
        if parent.is_empty()
            || call.is_empty()
            || call.len() > 128
            || target.is_empty()
            || target.len() > 128
            || task.trim().is_empty()
            || task.len() > 8192
        {
            return Err(JournalError::InvalidRun);
        }
        let mut key = String::with_capacity(64);
        for byte in digest(&SHA256, format!("[\"{parent}\",\"{call}\"]").as_bytes()).as_ref() {
            use std::fmt::Write;
            let _ = write!(key, "{byte:02x}");
        }
        let id = format!("child:{key}");
        let work = Work {
            trigger: "child".to_owned(),
            parent_run_id: Some(parent.to_owned()),
            task: task.to_owned(),
            external,
            message: Message {
                id: id.clone(),
                thread_id: target.to_owned(),
                role: "user".to_owned(),
                created_at: clock::utc(&self.0)?,
                parts: Some(vec![Part {
                    kind: "text".to_owned(),
                    text: Some(task.to_owned()),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut run = runs::new_run(&self.0, &id, target, target, "child")?;
        let tx = self.recovery_tx()?;
        if let Some(input) = tx
            .query_row("SELECT input FROM jobs WHERE id=?", [&id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
        {
            let previous: Work = decode(&input)?;
            let mut retry = work.clone();
            retry.message.created_at = previous.message.created_at;
            if journal::encoded(&retry)? != input {
                return Err(JournalError::Conflict(id));
            }
            match run_data(&tx, &run.id)? {
                Some(data) => run = decode(&data)?,
                None => return Err(JournalError::InvalidRun),
            }
            return Ok(run);
        }
        let source = required_run(&tx, parent)?;
        if source.status != "running" || matches!(source.trigger.as_str(), "child" | "created") {
            return Err(JournalError::InvalidRun);
        }
        let members: i64 = tx.query_row(
            "SELECT count(*) FROM thread_members WHERE thread_id=? AND agent_id=?",
            [target, target],
            |row| row.get(0),
        )?;
        if members != 1 {
            return Err(JournalError::InvalidRun);
        }
        let queued: i64 = tx.query_row(
            "SELECT count(*) FROM jobs WHERE thread_id=? AND state='queued'",
            [target],
            |row| row.get(0),
        )?;
        if queued >= 64 {
            return Err(JournalError::Conflict(target.to_owned()));
        }
        let children: i64 = tx.query_row(
            "SELECT count(*) FROM runs WHERE json_extract(data,'$.parentRunID')=? AND json_extract(data,'$.trigger')='child'",
            [parent],
            |row| row.get(0),
        )?;
        if children >= 8 {
            return Err(JournalError::Conflict(parent.to_owned()));
        }
        super::peer::queue(&tx, &work, target)?;
        tx.commit()?;
        Ok(self.run(&run.id)?)
    }

    /// Go's `Children`: the newest child tasks an agent's runs spawned.
    pub fn children(&self, agent: &str) -> Result<Vec<Run>, JournalError> {
        recovery_rows_with(
            &self.0,
            "SELECT c.data FROM runs c JOIN runs p ON p.id=json_extract(c.data,'$.parentRunID')
             WHERE json_extract(c.data,'$.trigger')='child' AND p.agent_id=?
             ORDER BY json_extract(c.data,'$.createdAt') DESC LIMIT 20",
            [agent],
        )
    }

    /// Go's `StopChild`: withdraws a queued child task, or stops a running one with its tree.
    pub fn stop_child(&mut self, agent: &str, id: &str) -> Result<Vec<String>, JournalError> {
        let tx = self.recovery_tx()?;
        let found: Option<(String, String)> = tx
            .query_row(
                "SELECT c.status,c.job_id FROM runs c
                 JOIN runs p ON p.id=json_extract(c.data,'$.parentRunID')
                 WHERE json_extract(c.data,'$.trigger')='child' AND p.agent_id=? AND c.id=?",
                params![agent, id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((status, job)) = found else {
            return Err(JournalError::InvalidRun);
        };
        let mut ids = Vec::new();
        if status == "queued" {
            tx.execute(
                "UPDATE jobs SET state='done' WHERE id=? AND state='queued'",
                [&job],
            )?;
            finish_runs(&tx, &job)?;
        } else if !runs::terminal(&status) {
            ids = super::peer::stop_tree(&tx, "id", id)?;
        }
        tx.commit()?;
        Ok(ids)
    }
}
