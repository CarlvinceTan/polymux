use crate::{JournalError, Message, Run, Store};
use rusqlite::OptionalExtension;
use rusqlite::Row;
use serde::Serialize;
use std::collections::BTreeMap;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    runs: Vec<Run>,
    id: String,
    #[serde(rename = "agentID")]
    agent_id: String,
    last_read_seq: i64,
    last_seq: i64,
    unread_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_message: Option<Message>,
    title: String,
    #[serde(rename = "agentIDs")]
    agent_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pinned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pin_order: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<TaskInfo>,
    #[serde(rename = "sectionID", skip_serializing_if = "Option::is_none")]
    section_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    section_order: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskInfo {
    description: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pinned_at: Option<String>,
    updated_at: String,
    workers: i64,
}

const THREAD_COLUMNS: &str = "t.id,t.agent_id,t.last_read_seq,t.last_seq,
 COALESCE(NULLIF(t.title,''),json_extract(a.data,'$.name')),
 (SELECT json_group_array(agent_id) FROM (SELECT agent_id FROM thread_members WHERE thread_id=t.id ORDER BY position)),
 t.pinned,t.pin_order,t.section_id,t.section_order";

fn scan_thread(row: &Row<'_>) -> Result<Thread, JournalError> {
    let members: String = row.get(5)?;
    Ok(Thread {
        runs: Vec::new(),
        id: row.get(0)?,
        agent_id: row.get(1)?,
        last_read_seq: row.get(2)?,
        last_seq: row.get(3)?,
        unread_count: 0,
        last_message: None,
        title: row.get(4)?,
        agent_ids: serde_json::from_str(&members).map_err(JournalError::Decode)?,
        pinned: row.get(6)?,
        pin_order: row.get(7)?,
        task: None,
        section_id: row.get(8)?,
        section_order: row.get(9)?,
    })
}

impl Store {
    pub fn thread(&self, id: &str) -> Result<Option<Thread>, JournalError> {
        let mut thread = {
            let mut query = self.0.prepare_cached(&format!(
                "SELECT {THREAD_COLUMNS} FROM threads t JOIN agents a ON a.id=t.agent_id WHERE t.id=?"
            ))?;
            let mut rows = query.query([id])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            scan_thread(row)?
        };
        thread.runs = self.runs(id)?;
        thread.task = self.task_infos(id)?.remove(id);
        Ok(Some(thread))
    }

    // Mirrors Store.Events: the data JSON of the first event after a sequence.
    pub fn event_after(&self, thread: &str, after: i64) -> Result<Option<String>, JournalError> {
        Ok(self
            .0
            .query_row(
                "SELECT data FROM events WHERE thread_id=? AND seq>? ORDER BY seq LIMIT 1",
                (thread, after),
                |row| row.get(0),
            )
            .optional()?)
    }

    // Mirrors Store.ChildMessages: the data JSON of a run's messages, in order.
    pub fn child_messages(&self, run: &str) -> Result<Vec<String>, JournalError> {
        let mut query = self.0.prepare(
            "SELECT data FROM messages WHERE json_extract(data,'$.runID')=? ORDER BY seq LIMIT 1000",
        )?;
        Ok(query
            .query_map([run], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?)
    }

    pub fn chats(&self) -> Result<Vec<Thread>, JournalError> {
        let mut threads = self.chat_rows()?;
        let mut runs = self.thread_runs("")?;
        let mut tasks = self.task_infos("")?;
        let cutoff = OffsetDateTime::now_utc() - Duration::hours(72);
        threads.retain_mut(|thread| {
            thread.runs = runs.remove(&thread.id).unwrap_or_default();
            thread.task = tasks.remove(&thread.id);
            !thread.task.as_ref().is_some_and(|task| {
                task.status == "done"
                    && task.pinned_at.is_none()
                    && OffsetDateTime::parse(&task.updated_at, &Rfc3339)
                        .is_ok_and(|updated| updated < cutoff)
            })
        });
        Ok(threads)
    }

    fn chat_rows(&self) -> Result<Vec<Thread>, JournalError> {
        let mut query = self.0.prepare(&format!(
            "SELECT {THREAD_COLUMNS},
             (SELECT count(*) FROM messages m WHERE m.thread_id=t.id AND m.status!='silent' AND m.role='assistant' AND m.seq>t.last_read_seq)
             + (SELECT count(*) FROM events e WHERE e.thread_id=t.id AND e.seq>t.last_read_seq
                AND json_extract(e.data,'$.type')='activity'
                AND json_extract(e.data,'$.payload.kind') IN ('agent.messaged','subagent.finished')),
             (SELECT data FROM messages m WHERE m.thread_id=t.id AND m.status!='silent' ORDER BY seq DESC LIMIT 1)
             FROM threads t JOIN agents a ON a.id=t.agent_id
             ORDER BY t.pinned DESC,t.pin_order,CASE t.id WHEN 'assistant' THEN 0 ELSE 1 END,t.id",
        ))?;
        let mut rows = query.query([])?;
        let mut threads = Vec::new();
        while let Some(row) = rows.next()? {
            let mut thread = scan_thread(row)?;
            thread.unread_count = row.get(10)?;
            let last: Option<String> = row.get(11)?;
            thread.last_message = last
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(JournalError::Decode)?;
            threads.push(thread);
        }
        Ok(threads)
    }

    fn task_infos(&self, id: &str) -> Result<BTreeMap<String, TaskInfo>, JournalError> {
        let mut query = self.0.prepare(
            "SELECT k.thread_id,k.description,k.status,k.pinned_at,k.updated_at,COALESCE(w.count,0)
             FROM task_threads k LEFT JOIN (
               SELECT p.thread_id,count(*) count FROM runs c JOIN runs p ON p.id=json_extract(c.data,'$.parentRunID')
               WHERE c.status IN('queued','running','waiting_peer','resuming')
                 AND json_extract(c.data,'$.trigger')='child' GROUP BY p.thread_id
             ) w ON w.thread_id=k.thread_id WHERE ?1='' OR k.thread_id=?1",
        )?;
        Ok(query
            .query_map([id], |row| {
                Ok((
                    row.get(0)?,
                    TaskInfo {
                        description: row.get(1)?,
                        status: row.get(2)?,
                        pinned_at: row.get(3)?,
                        updated_at: row.get(4)?,
                        workers: row.get(5)?,
                    },
                ))
            })?
            .collect::<Result<_, _>>()?)
    }
}
