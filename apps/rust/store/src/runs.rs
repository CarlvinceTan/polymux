use crate::{ChatError, JournalError, Message, Store};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Run {
    #[serde(rename = "jobID")]
    pub job_id: String,
    pub id: String,
    #[serde(rename = "conversationID")]
    pub conversation_id: String,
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
    pub attempt: i64,
    pub seq: i64,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub activity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ChatError>,
    #[serde(rename = "agentID")]
    pub agent_id: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalAgent>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ExternalAgent {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub agent: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_default"
    )]
    pub args: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ToolActivity {
    pub id: String,
    #[serde(rename = "runID")]
    pub run_id: String,
    pub name: String,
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

impl Store {
    pub fn run(&self, id: &str) -> Result<Run, JournalError> {
        let data: String = self
            .0
            .query_row("SELECT data FROM runs WHERE id=?", [id], |row| row.get(0))?;
        serde_json::from_str(&data).map_err(JournalError::Decode)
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
