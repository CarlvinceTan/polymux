use crate::{ChatError, JournalError, Message, Store, clock, sqlite};
use rusqlite::{Transaction, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Run {
    #[serde(rename = "jobID", deserialize_with = "null_default")]
    pub job_id: String,
    #[serde(deserialize_with = "null_default")]
    pub id: String,
    #[serde(rename = "conversationID", deserialize_with = "null_default")]
    pub conversation_id: String,
    #[serde(deserialize_with = "null_default")]
    pub trigger: String,
    #[serde(rename = "taskID", skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(rename = "sourceMessageID", skip_serializing_if = "Option::is_none")]
    pub source_message_id: Option<String>,
    #[serde(rename = "parentRunID", skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    #[serde(rename = "routineID", skip_serializing_if = "Option::is_none")]
    pub routine_id: Option<String>,
    #[serde(rename = "messageID", skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(rename = "toolID", skip_serializing_if = "Option::is_none")]
    pub tool_id: Option<String>,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_default"
    )]
    pub tools: Vec<ToolActivity>,
    #[serde(deserialize_with = "null_default")]
    pub attempt: i64,
    #[serde(deserialize_with = "null_default")]
    pub seq: i64,
    #[serde(deserialize_with = "null_default")]
    pub created_at: String,
    #[serde(deserialize_with = "null_default")]
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(deserialize_with = "null_default")]
    pub activity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ChatError>,
    #[serde(rename = "agentID", deserialize_with = "null_default")]
    pub agent_id: String,
    #[serde(deserialize_with = "null_default")]
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(deserialize_with = "null_default")]
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalAgent>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ExternalAgent {
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub agent: String,
    #[serde(deserialize_with = "null_default")]
    pub name: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub command: String,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "decode_args"
    )]
    pub args: Vec<String>,
}

fn decode_args<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<String>, D::Error> {
    let args: Vec<Option<String>> = null_default(input)?;
    Ok(args.into_iter().map(Option::unwrap_or_default).collect())
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ToolActivity {
    #[serde(deserialize_with = "null_default")]
    pub id: String,
    #[serde(rename = "runID", deserialize_with = "null_default")]
    pub run_id: String,
    #[serde(deserialize_with = "null_default")]
    pub name: String,
    #[serde(deserialize_with = "null_default")]
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

fn null_default<'de, D: serde::Deserializer<'de>, T: Default + Deserialize<'de>>(
    input: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(input)?.unwrap_or_default())
}

impl Run {
    /// Go's `store.Terminal`: a run that has ended.
    pub fn terminal(status: &str) -> bool {
        terminal(status)
    }
}

impl Store {
    pub fn new_run(
        &self,
        job: &str,
        thread: &str,
        agent: &str,
        trigger: &str,
    ) -> Result<Run, JournalError> {
        new_run(&self.0, job, thread, agent, trigger)
    }

    /// Stores a voice run without advancing the conversation journal.
    pub fn put_private_run(&mut self, run: &Run) -> Result<(), JournalError> {
        if run.id.is_empty() || run.job_id.is_empty() || run.conversation_id.is_empty() {
            return Err(JournalError::InvalidRun);
        }
        let data = polymux_settings::to_json(run).ok_or(JournalError::Encode)?;
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO jobs(id,thread_id,request,state,input) VALUES(?,?,'{}','done','{}')
             ON CONFLICT(id) DO UPDATE SET state='done'",
            params![run.job_id, run.conversation_id],
        )?;
        put_run(&tx, run, &data)?;
        tx.commit()?;
        Ok(())
    }

    pub fn save_submission(&self, run_id: &str, id: i64) -> rusqlite::Result<()> {
        self.0.execute(
            "INSERT INTO run_submissions(run_id,submission_id) VALUES(?,?)
             ON CONFLICT(run_id) DO UPDATE SET submission_id=excluded.submission_id",
            params![run_id, id],
        )?;
        Ok(())
    }

    pub fn submission(&self, run_id: &str) -> Option<i64> {
        self.0
            .query_row(
                "SELECT submission_id FROM run_submissions WHERE run_id=?",
                [run_id],
                |row| Ok(sqlite::scan_int(row.get_ref(0)?)),
            )
            .ok()
            .flatten()
    }

    pub fn run(&self, id: &str) -> Result<Run, JournalError> {
        let data: String = self
            .0
            .query_row("SELECT data FROM runs WHERE id=?", [id], |row| row.get(0))?;
        serde_json::from_str(&data).map_err(JournalError::Decode)
    }

    /// Whether the newest run before `current` for this thread and agent was cancelled,
    /// which is how a stopped turn's unresolved tool calls are told from a crash's.
    pub fn previous_run_cancelled(
        &self,
        thread: &str,
        agent: &str,
        current: &str,
    ) -> Result<bool, JournalError> {
        use rusqlite::OptionalExtension;
        let status: Option<String> = self
            .0
            .query_row(
                "SELECT status FROM runs WHERE thread_id=?1 AND agent_id=?2 AND id<>?3
                 ORDER BY json_extract(data,'$.createdAt') DESC, json_extract(data,'$.seq') DESC LIMIT 1",
                rusqlite::params![thread, agent, current],
                |row| row.get(0),
            )
            .optional()?;
        Ok(status.as_deref() == Some("cancelled"))
    }

    pub fn runs(&self, thread: &str) -> Result<Vec<Run>, JournalError> {
        Ok(self.thread_runs(thread)?.remove(thread).unwrap_or_default())
    }

    pub fn thread_runs(&self, thread: &str) -> Result<BTreeMap<String, Vec<Run>>, JournalError> {
        let scope = if thread.is_empty() {
            ""
        } else {
            "WHERE thread_id=?"
        };
        let mut query = self.0.prepare(&format!(
            "SELECT thread_id,data FROM (SELECT thread_id,data,status,json_extract(data,'$.createdAt') created,
            row_number() OVER(PARTITION BY thread_id,agent_id ORDER BY json_extract(data,'$.createdAt') DESC,json_extract(data,'$.seq') DESC) latest
            FROM runs {scope}) WHERE latest=1 OR status IN('queued','running','waiting_input','waiting_peer')
            ORDER BY CASE status WHEN 'running' THEN 0 WHEN 'waiting_input' THEN 0 WHEN 'waiting_peer' THEN 0
            WHEN 'queued' THEN 1 ELSE 2 END,created DESC"
        ))?;
        let mut rows = if thread.is_empty() {
            query.query([])?
        } else {
            query.query([thread])?
        };
        let mut result: BTreeMap<String, Vec<Run>> = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let thread: String = row.get(0)?;
            let data: String = row.get(1)?;
            let mut run: Run = serde_json::from_str(&data).map_err(JournalError::Decode)?;
            run.tools.clear();
            result.entry(thread).or_default().push(run);
        }
        Ok(result)
    }

    pub fn page_runs(
        &self,
        thread: &str,
        before: i64,
        limit: i64,
    ) -> Result<Vec<Run>, JournalError> {
        let mut seen = HashSet::new();
        let mut runs = Vec::new();
        for message in self.message_page::<Message>(thread, before, limit)? {
            if let Some(id) = message.run_id
                && seen.insert(id.clone())
            {
                runs.push(self.run(&id)?);
            }
        }
        Ok(runs)
    }
}

pub(crate) fn new_run(
    db: &rusqlite::Connection,
    job: &str,
    thread: &str,
    agent: &str,
    trigger: &str,
) -> Result<Run, JournalError> {
    let key = polymux_settings::to_json(&[job, thread, agent]).ok_or(JournalError::Encode)?;
    let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
    let mut id = "run:".to_owned();
    for byte in digest.as_ref() {
        use std::fmt::Write;
        write!(id, "{byte:02x}").expect("writing to a string cannot fail");
    }
    let now = clock::utc_nanos(db)?;
    Ok(Run {
        id,
        job_id: job.to_owned(),
        conversation_id: thread.to_owned(),
        agent_id: agent.to_owned(),
        trigger: trigger.to_owned(),
        status: "queued".to_owned(),
        attempt: 1,
        created_at: now.clone(),
        updated_at: now,
        summary: "Queued".to_owned(),
        ..Default::default()
    })
}

pub(crate) fn terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

pub(crate) fn put_run(tx: &Transaction<'_>, run: &Run, data: &str) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO runs(id,job_id,thread_id,agent_id,status,data) VALUES(?,?,?,?,?,?)
         ON CONFLICT(id) DO UPDATE SET status=excluded.status,data=excluded.data",
        params![
            run.id,
            run.job_id,
            run.conversation_id,
            run.agent_id,
            run.status,
            data
        ],
    )?;
    Ok(())
}
