use crate::{Attachment, Run, Store, clock};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Message {
    #[serde(rename = "runID", skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ChatError>,
    pub id: String,
    #[serde(rename = "threadID")]
    pub thread_id: String,
    pub role: String,
    pub parts: Option<Vec<Part>>,
    pub created_at: String,
    pub status: String,
    pub seq: i64,
    #[serde(rename = "replyToID", skip_serializing_if = "Option::is_none")]
    pub reply_to_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<ReplyContext>,
    #[serde(rename = "agentID", skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "empty_list")]
    pub mentions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "empty_list")]
    pub reactions: Option<Vec<Reaction>>,
    /// The channel plugin a user message came in through, such as `imessage`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Part {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<Attachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    #[serde(skip_serializing_if = "empty_list")]
    pub options: Option<Vec<ChoiceOption>>,
    #[serde(rename = "answerID", skip_serializing_if = "Option::is_none")]
    pub answer_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_text: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<CredentialRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vault: Option<VaultCard>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<Approval>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Approval {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub status: String,
    #[serde(rename = "answerID", skip_serializing_if = "Option::is_none")]
    pub answer_id: Option<String>,
    #[serde(skip_serializing_if = "empty_list")]
    pub options: Option<Vec<ApprovalOption>>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ApprovalOption {
    pub id: String,
    pub label: String,
    pub outcome: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ChatError {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReplyContext {
    #[serde(rename = "messageID")]
    pub message_id: String,
    pub role: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<Attachment>,
    #[serde(rename = "agentID", skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part_index: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Reaction {
    pub emoji: String,
    #[serde(rename = "agentID", skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ChoiceOption {
    #[serde(deserialize_with = "null_default")]
    pub id: String,
    #[serde(deserialize_with = "null_default")]
    pub label: String,
}

fn null_default<'de, D: serde::Deserializer<'de>, T: Default + Deserialize<'de>>(
    input: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(input)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CredentialRequest {
    pub name: String,
    pub label: String,
    pub kind: String,
    pub origin: String,
    #[serde(skip_serializing_if = "empty_list")]
    pub origins: Option<Vec<String>>,
    pub header: String,
    pub scheme: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ephemeral: Option<bool>,
    pub status: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VaultCard {
    pub action: String,
    #[serde(rename = "itemID")]
    pub item_id: String,
    pub title: String,
    pub kind: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
    pub status: String,
}

fn empty_list<T>(value: &Option<Vec<T>>) -> bool {
    value.as_ref().is_none_or(Vec::is_empty)
}

/// Journal envelope for message events, including those linked to a run.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct MessageEvent {
    pub seq: i64,
    #[serde(rename = "conversationID")]
    pub conversation_id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "messageID", skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(rename = "agentID", skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<Attachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ChatError>,
    pub created_at: String,
    #[serde(rename = "runID", skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<Run>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input_tokens: i64,
    pub output_tokens: i64,
}

#[derive(Debug)]
pub enum JournalError {
    Database(rusqlite::Error),
    Decode(serde_json::Error),
    Encode,
    Cancelled,
    InvalidRun,
    ReopenRun,
    Conflict(String),
}

impl From<rusqlite::Error> for JournalError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => error.fmt(f),
            Self::Decode(error) => error.fmt(f),
            Self::Encode => f.write_str("encode journal record"),
            Self::Cancelled => f.write_str("context canceled"),
            Self::InvalidRun => f.write_str("message id already used for different content"),
            Self::ReopenRun => f.write_str("cannot reopen a terminal run"),
            Self::Conflict(id) => write!(f, "message {id} belongs to another chat"),
        }
    }
}

impl std::error::Error for JournalError {}

impl Store {
    /// Atomically publishes an attachment and its conversation event.
    pub fn publish_attachment(
        &mut self,
        attachment: &Attachment,
        path: &str,
        event: MessageEvent,
        message: Option<Message>,
    ) -> Result<MessageEvent, JournalError> {
        let data = encoded(attachment)?;
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO attachments(id,data,path) VALUES(?,?,?) ON CONFLICT(id) DO NOTHING",
            params![attachment.id, data, path],
        )?;
        let event = append_waking(&tx, event, message, Some(&self.2.events))?;
        tx.commit()?;
        Ok(event)
    }

    /// Go's `Store.PostMessage`: publishes a tool's visible message once, answering
    /// the stored row on a retry. A row owned by another chat is a conflict.
    pub fn post_message(&mut self, message: Message) -> Result<Message, JournalError> {
        let tx = self.0.transaction()?;
        let stored = tx
            .query_row(
                "SELECT data FROM messages WHERE id=?",
                [&message.id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(data) = stored {
            let old: Message = serde_json::from_str(&data).map_err(JournalError::Decode)?;
            tx.commit()?;
            if old.thread_id != message.thread_id
                || old.agent_id.as_deref().unwrap_or_default()
                    != message.agent_id.as_deref().unwrap_or_default()
            {
                return Err(JournalError::Conflict(message.id));
            }
            return Ok(old);
        }
        let event = MessageEvent {
            conversation_id: message.thread_id.clone(),
            kind: "message.start".to_owned(),
            agent_id: message.agent_id.clone(),
            run_id: message.run_id.clone(),
            ..Default::default()
        };
        let event = append_waking(&tx, event, Some(message), Some(&self.2.events))?;
        tx.commit()?;
        Ok(event.message.unwrap_or_default())
    }

    /// Go's `Store.SettleApproval`: closes a pending gate approval card as allowed, denied or expired, with the
    /// option a person chose, and shows it in every client. A card already closed the same way comes back as it is;
    /// any other settled card, or a message that is no card, is refused.
    pub fn settle_approval(
        &mut self,
        thread: &str,
        id: &str,
        status: &str,
        answer: &str,
    ) -> Result<Message, JournalError> {
        if !matches!(status, "allowed" | "denied" | "expired") {
            return Err(JournalError::Conflict(id.to_owned()));
        }
        let tx = self.0.transaction()?;
        let data = tx
            .query_row(
                "SELECT data FROM messages WHERE id=? AND thread_id=? AND role='assistant'",
                params![id, thread],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| JournalError::Conflict(id.to_owned()))?;
        let mut card: Message = serde_json::from_str(&data).map_err(JournalError::Decode)?;
        let shaped = card.agent_id.is_some()
            && card.parts.as_ref().is_some_and(|parts| {
                parts.len() == 1 && parts[0].kind == "approval" && parts[0].approval.is_some()
            });
        if !shaped {
            return Err(JournalError::Conflict(id.to_owned()));
        }
        let approval = card.parts.as_mut().unwrap()[0].approval.as_mut().unwrap();
        if approval.status != "pending" {
            if approval.status == status {
                return Ok(card);
            }
            return Err(JournalError::Conflict(id.to_owned()));
        }
        approval.status = status.to_owned();
        if !answer.is_empty() {
            approval.answer_id = Some(answer.to_owned());
        }
        let event = MessageEvent {
            conversation_id: thread.to_owned(),
            kind: "message.done".to_owned(),
            agent_id: card.agent_id.clone(),
            ..Default::default()
        };
        let event = append_waking(&tx, event, Some(card), Some(&self.2.events))?;
        tx.commit()?;
        Ok(event.message.unwrap_or_default())
    }

    /// Go's `Store.ApprovalNotice`: tells the person a gate is waiting, devices that are not in the chat included.
    pub fn approval_notice(&mut self, card: &Message) -> Result<(), JournalError> {
        let tx = self.0.transaction()?;
        let agent = card.agent_id.clone().unwrap_or_default();
        let notice = Notice {
            body: "Needs your approval",
            outcome: "waiting_input",
            seq: 0,
            conversation_id: &card.thread_id,
            message_id: &card.id,
            agent_id: &agent,
            title: notice_title(&tx, card.agent_id.as_deref()),
            created_at: clock::utc(&tx)?,
        };
        persist_notice(
            &tx,
            notice,
            Some(&card.id),
            &format!("approval:{}", card.id),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Go's `Store.Text`: every text part and attachment name joined, one per line.
    pub fn message_text(message: &Message) -> String {
        let mut parts = Vec::new();
        for part in message.parts.iter().flatten() {
            if let Some(text) = &part.text {
                parts.push(text.clone());
            }
            if let Some(file) = &part.attachment {
                parts.push(file.name.clone());
                if let Some(text) = &file.extracted_text {
                    parts.push(text.clone());
                }
            }
        }
        parts.join("\n")
    }
}

pub(crate) fn encoded(value: &impl Serialize) -> Result<String, JournalError> {
    polymux_settings::to_json(value).ok_or(JournalError::Encode)
}

pub(crate) fn append(
    tx: &Transaction<'_>,
    event: MessageEvent,
    message: Option<Message>,
) -> Result<MessageEvent, JournalError> {
    append_waking(tx, event, message, None)
}

// append_activity mirrors Store.routineActivityTx: an agent-thread event
// carrying a ready-made activity payload.
pub(crate) fn append_activity(
    tx: &Transaction<'_>,
    wake: Option<&crate::wake::WakeHub>,
    agent: &str,
    activity: &Activity,
) -> Result<(), JournalError> {
    let seq = next_seq(tx, agent)?;
    let event = ActivityEvent {
        seq,
        conversation_id: agent,
        kind: "activity",
        agent_id: Some(agent),
        created_at: activity.at,
        payload: activity,
    };
    tx.execute(
        "INSERT INTO events(thread_id,seq,data) VALUES(?,?,?)",
        params![agent, seq, encoded(&event)?],
    )?;
    if let Some(wake) = wake {
        wake.notify(agent);
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Activity<'a> {
    pub(crate) kind: &'a str,
    pub(crate) verb: &'a str,
    #[serde(rename = "objectID")]
    pub(crate) object_id: &'a str,
    #[serde(rename = "objectLabel")]
    pub(crate) object_label: &'a str,
    #[serde(rename = "iconOrAgentID")]
    pub(crate) icon_or_agent_id: &'a str,
    pub(crate) at: &'a str,
}

// Field order mirrors contract.Event for an activity payload.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ActivityEvent<'a> {
    seq: i64,
    #[serde(rename = "conversationID")]
    conversation_id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(rename = "agentID", skip_serializing_if = "Option::is_none")]
    agent_id: Option<&'a str>,
    created_at: &'a str,
    payload: &'a Activity<'a>,
}

pub(crate) fn append_waking(
    tx: &Transaction<'_>,
    mut event: MessageEvent,
    message: Option<Message>,
    wake: Option<&crate::wake::WakeHub>,
) -> Result<MessageEvent, JournalError> {
    if message.as_ref().is_some_and(|m| m.status == "streaming")
        && let Some(run_id) = &event.run_id
    {
        let status = tx
            .query_row("SELECT status FROM runs WHERE id=?", [run_id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        if status.as_deref().is_some_and(crate::runs::terminal) {
            return Err(JournalError::Cancelled);
        }
    }
    if event.created_at.is_empty() {
        event.created_at = clock::utc(tx)?;
    }
    event.seq = next_seq(tx, &event.conversation_id)?;
    let has_message = message.is_some();
    if let Some(mut message) = message {
        message.seq = tx
            .query_row(
                "SELECT seq FROM messages WHERE id=?",
                [&message.id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(event.seq);
        let count = tx.execute(
            "INSERT INTO messages(id,thread_id,seq,role,status,data) VALUES(?,?,?,?,?,?)
             ON CONFLICT(id) DO UPDATE SET status=excluded.status,data=excluded.data,indexing_state='pending'
             WHERE messages.thread_id=excluded.thread_id AND messages.role=excluded.role",
            params![
                message.id,
                message.thread_id,
                message.seq,
                message.role,
                message.status,
                encoded(&message)?,
            ],
        )?;
        if count == 0 {
            return Err(JournalError::Conflict(message.id));
        }
        event.message = Some(message);
    }
    tx.execute(
        "INSERT INTO events(thread_id,seq,data) VALUES(?,?,?)",
        params![event.conversation_id, event.seq, encoded(&event)?],
    )?;
    if let Some(wake) = wake {
        wake.notify(&event.conversation_id);
    }
    if let (true, Some(message)) = (has_message, &event.message) {
        save_notice(tx, &event.kind, message)?;
    }
    Ok(event)
}

pub(crate) fn next_seq(tx: &Transaction<'_>, thread: &str) -> rusqlite::Result<i64> {
    tx.query_row(
        "UPDATE threads SET last_seq=last_seq+1 WHERE id=? RETURNING last_seq",
        [thread],
        |row| row.get(0),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Notice<'a> {
    body: &'a str,
    outcome: &'static str,
    seq: i64,
    #[serde(rename = "conversationID")]
    conversation_id: &'a str,
    #[serde(rename = "messageID")]
    message_id: &'a str,
    #[serde(rename = "agentID")]
    agent_id: &'a str,
    title: String,
    created_at: String,
}

fn save_notice(tx: &Transaction<'_>, kind: &str, message: &Message) -> Result<(), JournalError> {
    if message.role != "assistant"
        || message.status != "done"
        || !matches!(kind, "message.start" | "message.done")
        || !has_content(message)
    {
        return Ok(());
    }
    if let Some(run) = &message.run_id {
        let trigger = tx
            .query_row(
                "SELECT json_extract(data,'$.trigger') FROM runs WHERE id=?",
                [run],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if matches!(trigger.as_deref(), Some("created" | "peer" | "message")) {
            return Ok(());
        }
    }
    let notice = Notice {
        body: "New message in Polymux",
        outcome: "done",
        seq: 0,
        conversation_id: &message.thread_id,
        message_id: &message.id,
        agent_id: message.agent_id.as_deref().unwrap_or_default(),
        title: notice_title(tx, message.agent_id.as_deref()),
        created_at: clock::utc(tx)?,
    };
    persist_notice(tx, notice, Some(&message.id), &message.id)
}

fn notice_title(tx: &Transaction<'_>, agent: Option<&str>) -> String {
    agent
        .and_then(|id| {
            tx.query_row(
                "SELECT json_extract(data,'$.name') FROM agents WHERE id=?",
                [id],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Polymux".to_owned())
}

pub(crate) fn turn_notice(tx: &Transaction<'_>, run: &Run) -> Result<(), JournalError> {
    if run.outcome.as_deref() == Some("silent") {
        return Ok(());
    }
    let (outcome, mut body) = match run.status.as_str() {
        "completed" => ("done", "Finished".to_owned()),
        "failed" => (
            "failed",
            run.error.as_ref().map_or_else(
                || "Failed".to_owned(),
                |err| format!("Failed: {}", err.message),
            ),
        ),
        "waiting_input" => ("waiting_input", "Needs your input".to_owned()),
        _ => return Ok(()),
    };
    let data: Option<String> = tx
        .query_row(
            "SELECT data FROM messages WHERE thread_id=? AND role='assistant' AND status='done'
         AND json_extract(data,'$.runID')=? ORDER BY seq DESC LIMIT 1",
            params![run.conversation_id, run.id],
            |row| row.get(0),
        )
        .optional()?;
    let mut message_id = None;
    if let Some(data) = data {
        let message = serde_json::from_str::<Option<Message>>(&data)
            .map_err(JournalError::Decode)?
            .unwrap_or_default();
        let text = message_text(&message);
        if outcome == "done" && !text.trim().is_empty() {
            body = text;
        }
        message_id = Some(message.id);
    }
    let trimmed = body.trim();
    let first = trimmed.split_once('\n').map_or(trimmed, |(first, _)| first);
    let body: String = first.trim().chars().take(140).collect();
    let notice = Notice {
        body: &body,
        outcome,
        seq: 0,
        conversation_id: &run.conversation_id,
        message_id: message_id.as_deref().unwrap_or_default(),
        agent_id: &run.agent_id,
        title: notice_title(tx, Some(&run.agent_id)),
        created_at: clock::utc(tx)?,
    };
    persist_notice(
        tx,
        notice,
        message_id.as_deref(),
        &format!("{}:{outcome}", run.id),
    )
}

fn persist_notice(
    tx: &Transaction<'_>,
    mut notice: Notice<'_>,
    message_id: Option<&str>,
    key: &str,
) -> Result<(), JournalError> {
    let count = tx.execute(
        "INSERT OR IGNORE INTO notices(thread_id,message_id,notice_key,data)VALUES(?,?,?,?)",
        params![notice.conversation_id, message_id, key, encoded(&notice)?],
    )?;
    if count == 0 {
        return Ok(());
    }
    notice.seq = tx.last_insert_rowid();
    tx.execute(
        "UPDATE notices SET data=? WHERE seq=?",
        params![encoded(&notice)?, notice.seq],
    )?;
    tx.execute(
        "INSERT INTO push_queue(notice_seq,device_id)
         SELECT ?,id FROM push_devices d WHERE enabled=1 AND NOT EXISTS(SELECT 1 FROM json_each(d.muted) WHERE value=?)",
        params![notice.seq, notice.agent_id],
    )?;
    Ok(())
}

fn has_content(message: &Message) -> bool {
    if message.parts.iter().flatten().any(|part| {
        part.attachment
            .as_ref()
            .is_some_and(|item| item.kind == "html")
    }) {
        return true;
    }
    let pieces = text_parts(message);
    pieces.len() >= 2 || pieces.first().is_some_and(|text| !text.is_empty())
}

pub(crate) fn message_text(message: &Message) -> String {
    text_parts(message).join("\n")
}

fn text_parts(message: &Message) -> Vec<&str> {
    let mut pieces = Vec::new();
    for part in message.parts.iter().flatten() {
        pieces.extend(part.text.as_deref());
        if let Some(attachment) = &part.attachment {
            pieces.push(attachment.name.as_str());
            pieces.extend(attachment.extracted_text.as_deref());
        }
    }
    pieces
}

#[cfg(test)]
mod approval_tests {
    use super::*;
    use std::path::Path;

    fn card(status: &str) -> Message {
        Message {
            id: "approval:run:call".to_owned(),
            thread_id: "a".to_owned(),
            role: "assistant".to_owned(),
            status: "done".to_owned(),
            agent_id: Some("a".to_owned()),
            parts: Some(vec![Part {
                kind: "approval".to_owned(),
                approval: Some(Approval {
                    title: "Run it?".to_owned(),
                    status: status.to_owned(),
                    options: Some(vec![ApprovalOption {
                        id: "yes".to_owned(),
                        label: "Yes".to_owned(),
                        outcome: "allow".to_owned(),
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    #[test]
    fn settles_a_card_once_like_go() {
        let db = crate::migrate::open_schema(Path::new(":memory:")).unwrap();
        db.execute_batch(
            "INSERT INTO agents(id,data) VALUES('a','{\"name\":\"Orchard\"}');
             INSERT INTO threads(id,agent_id) VALUES('a','a');
             INSERT INTO thread_members(thread_id,agent_id,position) VALUES('a','a',0);",
        )
        .unwrap();
        let mut store = Store::new(db);
        let stored = store.post_message(card("pending")).unwrap();
        // A resumed run finds its card again rather than posting a second.
        assert_eq!(store.post_message(card("pending")).unwrap().id, stored.id);
        store.approval_notice(&stored).unwrap();
        store.approval_notice(&stored).unwrap();
        let notices: i64 = store
            .0
            .query_row(
                "SELECT count(*) FROM notices WHERE notice_key='approval:approval:run:call'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(notices, 1);
        assert!(
            store
                .settle_approval("a", &stored.id, "pending", "")
                .is_err()
        );
        let settled = store
            .settle_approval("a", &stored.id, "allowed", "yes")
            .unwrap();
        let approval = settled.parts.unwrap()[0].approval.clone().unwrap();
        assert_eq!(
            (approval.status.as_str(), approval.answer_id.as_deref()),
            ("allowed", Some("yes"))
        );
        // The same close again changes nothing; a different one is refused.
        store
            .settle_approval("a", &stored.id, "allowed", "yes")
            .unwrap();
        assert!(
            store
                .settle_approval("a", &stored.id, "expired", "")
                .is_err()
        );
        assert!(
            store
                .settle_approval("b", &stored.id, "allowed", "")
                .is_err()
        );
    }
}
