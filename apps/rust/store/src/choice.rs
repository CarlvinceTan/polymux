use crate::inbox::Work;
use crate::journal::{self, Message, MessageEvent, Part, ReplyContext};
use crate::runs::{new_run, put_run};
use crate::{Store, clock};
use rusqlite::{OptionalExtension, params};

const DISMISSED: &str = "_dismissed";

// ChoiceError sorts Store.AnswerChoice failures: Go's ErrChoice answers 409,
// and every other error becomes a 500.
#[derive(Debug)]
pub enum ChoiceError {
    Choice,
    Failed,
}

impl From<rusqlite::Error> for ChoiceError {
    fn from(_: rusqlite::Error) -> Self {
        ChoiceError::Failed
    }
}

impl From<crate::JournalError> for ChoiceError {
    fn from(_: crate::JournalError) -> Self {
        ChoiceError::Failed
    }
}

impl Store {
    /// Commits the answer and its continuation together, as Go's AnswerChoice
    /// does: the question card closes with a message.done event, and unless
    /// the answer was a dismissal the chosen label arrives as a user message
    /// that queues a run for the asking bot.
    pub fn answer_choice(
        &mut self,
        thread: &str,
        id: &str,
        option_id: &str,
        text: Option<&str>,
    ) -> Result<Message, ChoiceError> {
        let text = text.unwrap_or("").trim().to_owned();
        if text.len() > 8192 || option_id.len() > 64 {
            return Err(ChoiceError::Choice);
        }
        let tx = self.0.transaction()?;
        let data: Option<String> = tx
            .query_row(
                "SELECT data FROM messages WHERE id=? AND thread_id=? AND role='assistant'",
                params![id, thread],
                |row| row.get(0),
            )
            .optional()?;
        let data = data.ok_or(ChoiceError::Choice)?;
        let mut card: Message = serde_json::from_str(&data).map_err(|_| ChoiceError::Failed)?;
        let shaped = card.agent_id.is_some()
            && card
                .parts
                .as_ref()
                .is_some_and(|parts| parts.len() == 1 && parts[0].kind == "choice");
        if !shaped {
            return Err(ChoiceError::Choice);
        }
        {
            let part = &card.parts.as_ref().unwrap()[0];
            if let Some(answer_id) = &part.answer_id {
                let stored = part.answer_text.as_deref().unwrap_or("");
                return if answer_id == option_id && stored == text {
                    Ok(card)
                } else {
                    Err(ChoiceError::Choice)
                };
            }
        }
        let mut label = String::new();
        {
            let part = &card.parts.as_ref().unwrap()[0];
            match option_id {
                DISMISSED if !text.is_empty() => return Err(ChoiceError::Choice),
                "_text" => {
                    if !part.allow_text.unwrap_or(false) || text.is_empty() {
                        return Err(ChoiceError::Choice);
                    }
                    label = text.clone();
                }
                DISMISSED => {}
                _ => {
                    if !text.is_empty() {
                        return Err(ChoiceError::Choice);
                    }
                    if let Some(options) = &part.options
                        && let Some(option) = options.iter().find(|option| option.id == option_id)
                    {
                        label = option.label.clone();
                    }
                    if label.is_empty() {
                        return Err(ChoiceError::Choice);
                    }
                }
            }
        }
        {
            let part = &mut card.parts.as_mut().unwrap()[0];
            part.answer_id = Some(option_id.to_owned());
            if !text.is_empty() {
                part.answer_text = Some(text.clone());
            }
        }
        let agent = card.agent_id.clone().unwrap_or_default();
        let question = card.parts.as_ref().unwrap()[0]
            .question
            .clone()
            .unwrap_or_default();
        let event = journal::append(
            &tx,
            MessageEvent {
                conversation_id: thread.to_owned(),
                kind: "message.done".to_owned(),
                agent_id: card.agent_id.clone(),
                ..Default::default()
            },
            Some(card),
        )?;
        let card = event.message.unwrap_or_default();
        if option_id != DISMISSED {
            let member: i64 = tx.query_row(
                "SELECT count(*) FROM thread_members WHERE thread_id=? AND agent_id=?",
                params![thread, agent],
                |row| row.get(0),
            )?;
            if member != 1 {
                return Err(ChoiceError::Choice);
            }
            let created_at = clock::utc(&tx)?;
            // Message is not Clone, so the append and the queued work each
            // get their own copy of the same fields.
            let build = || Message {
                id: format!("answer:{id}"),
                thread_id: thread.to_owned(),
                role: "user".to_owned(),
                parts: Some(vec![Part {
                    kind: "text".to_owned(),
                    text: Some(label.clone()),
                    ..Default::default()
                }]),
                created_at: created_at.clone(),
                status: "done".to_owned(),
                reply_to_id: Some(card.id.clone()),
                reply: Some(ReplyContext {
                    message_id: card.id.clone(),
                    role: "assistant".to_owned(),
                    text: question.clone(),
                    agent_id: card.agent_id.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let start = journal::append(
                &tx,
                MessageEvent {
                    conversation_id: thread.to_owned(),
                    kind: "message.start".to_owned(),
                    ..Default::default()
                },
                Some(build()),
            )?;
            // Go's appendTx stamps the new message with the event's seq, and
            // queueTx marshals that same value into the queued work.
            let seq = start.message.as_ref().unwrap().seq;
            let job = format!("answer:{id}");
            let sequence: i64 = tx.query_row(
                "SELECT COALESCE(MAX(enqueued_seq),0)+1 FROM jobs WHERE thread_id=?",
                [thread],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO jobs(id,thread_id,request,input,state,delivery,enqueued_seq) VALUES(?,?,?,?,?,?,?)",
                params![
                    job,
                    thread,
                    "{}",
                    journal::encoded(&Work {
                        trigger: "message".to_owned(),
                        message: Message { seq, ..build() },
                        targets: Some(vec![agent.clone()]),
                        routing: "explicit".to_owned(),
                        ..Default::default()
                    })?,
                    "queued",
                    "queue",
                    sequence
                ],
            )?;
            let mut run = new_run(&tx, &job, thread, &agent, "message")?;
            run.source_message_id = Some(job);
            let created_at = clock::utc(&tx)?;
            run.seq = journal::next_seq(&tx, thread)?;
            run.updated_at = created_at.clone();
            put_run(&tx, &run, &journal::encoded(&run)?)?;
            let start = MessageEvent {
                seq: run.seq,
                conversation_id: thread.to_owned(),
                kind: "run.start".to_owned(),
                agent_id: Some(agent),
                created_at,
                run_id: Some(run.id.clone()),
                run: Some(run),
                ..Default::default()
            };
            tx.execute(
                "INSERT INTO events(thread_id,seq,data) VALUES(?,?,?)",
                params![start.conversation_id, start.seq, journal::encoded(&start)?],
            )?;
        }
        tx.commit()?;
        Ok(card)
    }

    /// Reads the approval card Go's ApprovalCard accepts: an assistant
    /// message in this chat, carrying exactly one approval part. Every
    /// failure folds into the route's one answer, so this only distinguishes
    /// accept from refuse.
    pub fn approval_card(&self, thread: &str, id: &str) -> Option<Message> {
        let data: String = self
            .0
            .query_row("SELECT data FROM messages WHERE id=?", [id], |row| {
                row.get(0)
            })
            .ok()?;
        let card: Message = serde_json::from_str(&data).ok()?;
        let shaped = card.thread_id == thread
            && card.agent_id.is_some()
            && card.role == "assistant"
            && card.parts.as_ref().is_some_and(|parts| {
                parts.len() == 1 && parts[0].kind == "approval" && parts[0].approval.is_some()
            });
        shaped.then_some(card)
    }

    /// Reads the credential request card Go's CredentialCard accepts.
    pub fn credential_card(&self, thread: &str, id: &str) -> Option<Message> {
        let data: String = self
            .0
            .query_row("SELECT data FROM messages WHERE id=?", [id], |row| {
                row.get(0)
            })
            .ok()?;
        let card: Message = serde_json::from_str(&data).ok()?;
        let shaped = card.thread_id == thread
            && card.agent_id.is_some()
            && card.role == "assistant"
            && card.parts.as_ref().is_some_and(|parts| {
                parts.len() == 1 && parts[0].kind == "credential" && parts[0].credential.is_some()
            });
        shaped.then_some(card)
    }

    /// Reports whether agent belongs to thread, matching Go's Store.Member.
    pub fn is_member(&self, agent: &str, thread: &str) -> rusqlite::Result<bool> {
        let count: i64 = self.0.query_row(
            "SELECT count(*) FROM thread_members WHERE thread_id=? AND agent_id=?",
            params![thread, agent],
            |row| row.get(0),
        )?;
        Ok(count == 1)
    }

    /// Completes a credential request card, matching Go's Store.CompleteCredential.
    pub fn complete_credential(
        &mut self,
        thread: &str,
        id: &str,
        skip: bool,
        sealed: &[u8],
    ) -> Result<Message, ChoiceError> {
        let tx = self.0.transaction()?;
        let data: Option<String> = tx
            .query_row(
                "SELECT data FROM messages WHERE id=? AND thread_id=? AND role='assistant'",
                params![id, thread],
                |row| row.get(0),
            )
            .optional()?;
        let data = data.ok_or(ChoiceError::Choice)?;
        let mut card: Message = serde_json::from_str(&data).map_err(|_| ChoiceError::Failed)?;
        let shaped = card.agent_id.is_some()
            && card.parts.as_ref().is_some_and(|parts| {
                parts.len() == 1 && parts[0].kind == "credential" && parts[0].credential.is_some()
            });
        if !shaped {
            return Err(ChoiceError::Choice);
        }
        let status = if skip { "skipped" } else { "saved" };
        {
            let req = card.parts.as_ref().unwrap()[0].credential.as_ref().unwrap();
            if req.status != "pending" {
                return if req.status == status {
                    Ok(card)
                } else {
                    Err(ChoiceError::Choice)
                };
            }
        }
        let agent = card.agent_id.clone().unwrap_or_default();
        let member: i64 = tx.query_row(
            "SELECT count(*) FROM thread_members WHERE thread_id=? AND agent_id=?",
            params![thread, agent],
            |row| row.get(0),
        )?;
        if member != 1 {
            return Err(ChoiceError::Choice);
        }
        let (name, origin, ephemeral) = {
            let req = card.parts.as_ref().unwrap()[0].credential.as_ref().unwrap();
            (
                req.name.clone(),
                req.origin.clone(),
                req.ephemeral.unwrap_or(false),
            )
        };
        if !skip && !ephemeral {
            if sealed.is_empty() {
                return Err(ChoiceError::Choice);
            }
            tx.execute(
                "INSERT INTO credentials(owner,name,data) VALUES(?,?,?) ON CONFLICT(owner,name) DO UPDATE SET data=excluded.data",
                params![agent, name, sealed],
            )?;
        }
        card.parts.as_mut().unwrap()[0]
            .credential
            .as_mut()
            .unwrap()
            .status = status.to_owned();
        let event = journal::append(
            &tx,
            MessageEvent {
                conversation_id: thread.to_owned(),
                kind: "message.done".to_owned(),
                agent_id: card.agent_id.clone(),
                ..Default::default()
            },
            Some(card),
        )?;
        let card = event.message.unwrap_or_default();
        if !skip {
            let text = format!(
                "Credential {name} was saved for {origin}. Continue the task using its named reference; never expose the value."
            );
            let created_at = clock::utc(&tx)?;
            let build = || Message {
                id: format!("credential-answer:{id}"),
                thread_id: thread.to_owned(),
                role: "user".to_owned(),
                parts: Some(vec![Part {
                    kind: "text".to_owned(),
                    text: Some(text.clone()),
                    ..Default::default()
                }]),
                created_at: created_at.clone(),
                status: "done".to_owned(),
                reply_to_id: Some(card.id.clone()),
                ..Default::default()
            };
            let start = journal::append(
                &tx,
                MessageEvent {
                    conversation_id: thread.to_owned(),
                    kind: "message.start".to_owned(),
                    ..Default::default()
                },
                Some(build()),
            )?;
            let seq = start.message.as_ref().unwrap().seq;
            let job = format!("credential-answer:{id}");
            let sequence: i64 = tx.query_row(
                "SELECT COALESCE(MAX(enqueued_seq),0)+1 FROM jobs WHERE thread_id=?",
                [thread],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO jobs(id,thread_id,request,input,state,delivery,enqueued_seq) VALUES(?,?,?,?,?,?,?)",
                params![
                    job,
                    thread,
                    "{}",
                    journal::encoded(&Work {
                        trigger: "message".to_owned(),
                        message: Message { seq, ..build() },
                        targets: Some(vec![agent.clone()]),
                        routing: "explicit".to_owned(),
                        ..Default::default()
                    })?,
                    "queued",
                    "queue",
                    sequence
                ],
            )?;
            let mut run = new_run(&tx, &job, thread, &agent, "message")?;
            run.source_message_id = Some(job);
            let created_at = clock::utc(&tx)?;
            run.seq = journal::next_seq(&tx, thread)?;
            run.updated_at = created_at.clone();
            put_run(&tx, &run, &journal::encoded(&run)?)?;
            let run_event = MessageEvent {
                seq: run.seq,
                conversation_id: thread.to_owned(),
                kind: "run.start".to_owned(),
                agent_id: Some(agent),
                created_at,
                run_id: Some(run.id.clone()),
                run: Some(run),
                ..Default::default()
            };
            tx.execute(
                "INSERT INTO events(thread_id,seq,data) VALUES(?,?,?)",
                params![
                    run_event.conversation_id,
                    run_event.seq,
                    journal::encoded(&run_event)?
                ],
            )?;
        }
        tx.commit()?;
        self.2.events.notify(thread);
        if !skip {
            self.2.jobs.notify(thread);
        }
        Ok(card)
    }
}
