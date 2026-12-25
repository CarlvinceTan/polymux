use crate::{ExternalAgent, JournalError, Message, Store};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub(crate) struct DirectRequest<'a> {
    pub id: &'a str,
    pub text: &'a str,
    #[serde(rename = "attachmentIDs")]
    pub attachments: Option<&'a [String]>,
    #[serde(rename = "replyToID", skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<&'a str>,
    #[serde(rename = "replyPart", skip_serializing_if = "Option::is_none")]
    pub reply_part: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mentions: Option<&'a [String]>,
}

pub enum DirectAdmission {
    Accepted(String),
    Replayed(String),
    Conflict,
    Collision,
    QueueFull,
    /// The quoted message or part is not in this conversation.
    ReplyTarget,
    /// An attachment the message names doesn't exist.
    Attachment,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Work {
    #[serde(deserialize_with = "null_default")]
    pub trigger: String,
    #[serde(deserialize_with = "null_default")]
    pub message: Message,
    #[serde(rename = "parentRunID", skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    #[serde(
        rename = "deliveryID",
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub delivery_id: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub task: String,
    #[serde(skip_serializing_if = "empty_list")]
    pub targets: Option<Vec<String>>,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub routing: String,
    #[serde(rename = "routineID", skip_serializing_if = "Option::is_none")]
    pub routine_id: Option<String>,
    #[serde(
        rename = "taskID",
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub task_id: String,
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "null_default")]
    pub generation: i64,
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "null_default")]
    pub hops: i64,
    #[serde(
        rename = "fromAgentID",
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub from_agent_id: String,
    #[serde(
        rename = "deviceID",
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalAgent>,
    /// A guest turn's session key, one per linked handle.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_default")]
    pub channel: String,
}

fn null_default<'de, D: serde::Deserializer<'de>, T: Default + Deserialize<'de>>(
    input: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(input)?.unwrap_or_default())
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

fn empty_list(value: &Option<Vec<String>>) -> bool {
    value.as_ref().is_none_or(Vec::is_empty)
}

pub(crate) fn read_work(db: &rusqlite::Connection, id: &str) -> Result<Work, JournalError> {
    let input: Option<String> =
        db.query_row("SELECT input FROM jobs WHERE id=?", [id], |row| row.get(0))?;
    if let Some(input) = input {
        return serde_json::from_str::<Option<Work>>(&input)
            .map(Option::unwrap_or_default)
            .map_err(JournalError::Decode);
    }
    let data: String = db.query_row("SELECT data FROM messages WHERE id=?", [id], |row| {
        row.get(0)
    })?;
    Ok(Work {
        trigger: "message".to_owned(),
        message: serde_json::from_str::<Option<Message>>(&data)
            .map(Option::unwrap_or_default)
            .map_err(JournalError::Decode)?,
        ..Default::default()
    })
}

impl Store {
    pub fn work(&self, id: &str) -> Result<Work, JournalError> {
        read_work(&self.0, id)
    }

    /// Whether `job` would claim something.
    pub fn has_queued_job(&self, thread: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE thread_id=? AND state='queued'
             AND json_extract(input,'$.trigger') IS NOT 'child')",
            [thread],
            |row| row.get(0),
        )
    }

    pub fn job(&self, thread: &str) -> rusqlite::Result<String> {
        self.claim_job(thread, false)
    }

    /// Whether a child job is queued alongside the bot's own turns.
    pub fn has_queued_child(&self, thread: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE thread_id=? AND state='queued'
             AND json_extract(input,'$.trigger')='child')",
            [thread],
            |row| row.get(0),
        )
    }

    pub fn child_job(&self, thread: &str) -> rusqlite::Result<String> {
        self.claim_job(thread, true)
    }

    fn claim_job(&self, thread: &str, child: bool) -> rusqlite::Result<String> {
        let filter = if child { "= 'child'" } else { "IS NOT 'child'" };
        self.0.query_row(
            &format!(
                "UPDATE jobs SET state='running' WHERE id=(
                SELECT id FROM jobs WHERE thread_id=? AND state='queued'
                AND json_extract(input,'$.trigger') {filter} ORDER BY enqueued_seq,rowid LIMIT 1
            ) RETURNING id"
            ),
            [thread],
            |row| row.get(0),
        )
    }
}
