//! Go's live voice consultation (`apps/server/internal/server/voice.go`): a
//! private Octet turn for the chat's bot, or for a peer it consults, whose only
//! voice into the typed chat is `send_to_user`.
use super::Http;
use super::body;
use crate::octet::private::{self, Publish};
use crate::{Body, State, fail, read};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use polymux_store::{ChatError, Message, MessageEvent};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// Go's `s.voices`: the private consultations in flight, so a deleted bot takes
/// its consultations with it.
#[derive(Default)]
pub(crate) struct Voices(Mutex<HashMap<String, Arc<Voice>>>);

/// Go's `voiceWork`: one consultation's tasks, private notes and budget.
struct Voice {
    id: String,
    thread: String,
    /// Bots this work consults, which `stopVoices` matches on.
    targets: Mutex<HashSet<String>>,
    tasks: Mutex<Vec<Task>>,
    notes: Mutex<Vec<Reply>>,
    /// Fingerprints of what this work published, by message id.
    published: Mutex<HashMap<String, String>>,
    /// Go's `chainState.output`: one budget for the whole work.
    output: AtomicUsize,
    stop: watch::Sender<bool>,
    done: watch::Sender<bool>,
}

/// One consultation task: what to say, to whom, and how it was triggered.
#[derive(Clone)]
struct Task {
    target: String,
    text: String,
    trigger: String,
}

/// One consultation's answer, as Go's `voiceReply`.
#[derive(Serialize)]
struct Reply {
    #[serde(rename = "agentID")]
    agent_id: String,
    name: String,
    text: String,
}

impl Voice {
    fn new(thread: &str) -> Self {
        Self {
            id: polymux_store::new_id(),
            thread: thread.to_owned(),
            targets: Mutex::new(HashSet::new()),
            tasks: Mutex::new(Vec::new()),
            notes: Mutex::new(Vec::new()),
            published: Mutex::new(HashMap::new()),
            output: AtomicUsize::new(0),
            stop: watch::channel(false).0,
            done: watch::channel(false).0,
        }
    }

    fn cancelled(&self) -> bool {
        *self.stop.borrow()
    }

    /// Go's `work.cancel`: every task observes it and stops.
    fn cancel(&self) {
        self.stop.send_replace(true);
    }

    async fn finished(&self) {
        let mut done = self.done.subscribe();
        let _ = done.wait_for(|finished| *finished).await;
    }
}

/// Go's `stopVoices`: cancel every consultation this bot is part of, then wait
/// for each to finish. The wait is bounded so a stuck worker cannot block a
/// deletion forever.
pub(crate) async fn stop_agent(voices: &Voices, agent: &str) {
    let pending: Vec<Arc<Voice>> = {
        let active = voices.0.lock().unwrap();
        active
            .values()
            .filter(|work| work.targets.lock().unwrap().contains(agent))
            .cloned()
            .collect()
    };
    for work in &pending {
        work.cancel();
    }
    for work in pending {
        let _ = tokio::time::timeout(Duration::from_secs(30), work.finished()).await;
    }
}

// contract.VoiceRequest.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceRequest {
    #[serde(default, deserialize_with = "body::nul")]
    id: String,
    #[serde(default, deserialize_with = "body::nul")]
    text: String,
}

/// Go's `Server.voice` (POST /threads/{id}/voice).
pub(crate) async fn handle(
    http: &Http,
    device: &str,
    thread_id: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    let thread = match http.state.lock().unwrap().thread(thread_id) {
        Ok(Some(thread)) => thread,
        Ok(None) => {
            return fail(
                StatusCode::NOT_FOUND,
                "not_found",
                "Conversation not found.",
            );
        }
        Err(_) => return server_error(),
    };
    // Speech is one to one: a direct chat, or one of its bot's task threads.
    if !thread.is_direct_or_task() {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Speech conversations are only available in direct chats.",
        );
    }
    let input = match body::object::<VoiceRequest>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    if input.id.is_empty()
        || input.id.len() > 128
        || input.text.trim().is_empty()
        || input.text.len() > 65_536
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Voice tasks require a bounded identity and text.",
        );
    }
    http.clients.touch(device);
    let work = Arc::new(Voice::new(thread.id()));
    work.targets
        .lock()
        .unwrap()
        .insert(thread.agent_id().to_owned());
    work.tasks.lock().unwrap().push(Task {
        target: thread.agent_id().to_owned(),
        text: input.text,
        trigger: "voice".to_owned(),
    });
    {
        let mut seen = http.voice_seen.lock().unwrap();
        let mut active = http.voices.0.lock().unwrap();
        if *http.admission.borrow()
            || seen.contains(&input.id)
            || seen.len() >= 4096
            || active.len() >= 16
        {
            return fail(
                StatusCode::CONFLICT,
                "voice_unavailable",
                "This voice task was already submitted, or the private voice channel is full. Tasks are never automatically replayed.",
            );
        }
        seen.insert(input.id);
        active.insert(work.id.clone(), work.clone());
    }
    // Go's defer: the work leaves the channel and reports itself done even when
    // the request fails.
    struct Leave<'a> {
        voices: &'a Voices,
        work: &'a Arc<Voice>,
    }
    impl Drop for Leave<'_> {
        fn drop(&mut self) {
            self.voices.0.lock().unwrap().remove(&self.work.id);
            self.work.done.send_replace(true);
        }
    }
    let _leave = Leave {
        voices: &http.voices,
        work: &work,
    };
    let reply =
        tokio::time::timeout(Duration::from_secs(600), consult(http, &work, thread.id())).await;
    match reply {
        Ok(reply) => reply,
        Err(_) => task_failed(),
    }
}

/// Runs every task this consultation queued, including the ones a consulted bot
/// forwards while it runs.
async fn consult(http: &Http, work: &Arc<Voice>, thread_id: &str) -> Response<Body> {
    let mut replies: Vec<Reply> = Vec::new();
    let mut index = 0;
    loop {
        let task = {
            let tasks = work.tasks.lock().unwrap();
            tasks.get(index).cloned()
        };
        let Some(task) = task else { break };
        index += 1;
        match one(http, work, thread_id, &task).await {
            Ok(reply) => replies.push(reply),
            Err(reply) => return reply,
        }
    }
    if replies.is_empty() {
        return fail(
            StatusCode::CONFLICT,
            "voice_unavailable",
            "No selected agent is available.",
        );
    }
    replies.extend(work.notes.lock().unwrap().drain(..));
    let Ok(text) = serde_json::to_string(&replies) else {
        return server_error();
    };
    read::json_reply(serde_json::json!({ "text": text }).to_string())
}

/// Go's `voiceWork.run`: one task's private turn and its private run row.
async fn one(
    http: &Http,
    work: &Arc<Voice>,
    thread_id: &str,
    task: &Task,
) -> Result<Reply, Response<Body>> {
    let target = task.target.as_str();
    if work.cancelled() {
        return Err(task_failed());
    }
    let definition = {
        let store = http.state.lock().unwrap();
        match store.thread(thread_id) {
            Ok(Some(_)) => {}
            _ => return Err(task_failed()),
        }
        match store.stored_definition(target) {
            Ok(Some(definition)) => definition,
            _ => return Err(task_failed()),
        }
    };
    let Some(roster) = &http.roster else {
        return Err(task_failed());
    };
    let mut runtime = {
        let store = http.state.lock().unwrap();
        roster
            .runtime(&http.settings, &store, target, &http.shell_env())
            .map_err(|_| task_failed())?
    };
    runtime.turns = http.turns.clone();
    // A consulted peer keeps its own chat's scope; the thread's bot keeps this
    // thread's.
    let scope = if target == definition.agent.id() {
        thread_id.to_owned()
    } else {
        target.to_owned()
    };
    let job = format!("voice-job:{}:{target}", work.id);
    let mut run = {
        let store = http.state.lock().unwrap();
        match store.new_run(&job, &scope, target, &task.trigger) {
            Ok(run) => run,
            Err(_) => return Err(task_failed()),
        }
    };
    run.status = "running".to_owned();
    run.started_at = Some(
        http.state
            .lock()
            .unwrap()
            .timestamp()
            .map_err(|_| server_error())?,
    );
    if http.state.lock().unwrap().put_private_run(&run).is_err() {
        return Err(task_failed());
    }
    let speaker = Speaker {
        state: http.state.clone(),
        work: work.clone(),
        agent: target.to_owned(),
    };
    let mut stop = work.stop.subscribe();
    let outcome = tokio::select! {
        biased;
        _ = stop.wait_for(|stopped| *stopped) => {
            settle(http, &mut run, Settlement::Cancelled);
            return Err(task_failed());
        }
        outcome = runtime.private_turn(
            &http.state,
            &mut run,
            thread_id,
            target,
            &task.trigger,
            &task.text,
            &speaker,
        ) => outcome,
    };
    let (answer, _usage) = match outcome {
        Ok(outcome) => {
            settle(http, &mut run, Settlement::Completed);
            outcome
        }
        Err(_) => {
            settle(http, &mut run, Settlement::Failed);
            return Err(task_failed());
        }
    };
    Ok(Reply {
        agent_id: target.to_owned(),
        name: definition.agent.name().to_owned(),
        text: answer,
    })
}

/// How Go's deferred `voiceWork.run` settles its private run.
enum Settlement {
    Completed,
    Failed,
    /// Go answers `context.Canceled` with the cancelled status.
    Cancelled,
}

/// Answers Go's deferred run settlement, keeping the private run out of the
/// chat journal.
fn settle(http: &Http, run: &mut polymux_store::Run, settlement: Settlement) {
    let mut store = http.state.lock().unwrap();
    let finished = store.timestamp().unwrap_or_default();
    match settlement {
        Settlement::Completed => {
            run.status = "completed".to_owned();
            run.summary = "Private consultation complete".to_owned();
            run.outcome = Some("reply".to_owned());
        }
        Settlement::Failed | Settlement::Cancelled => {
            run.status = match settlement {
                Settlement::Cancelled => "cancelled",
                _ => "failed",
            }
            .to_owned();
            run.summary = "Private consultation failed".to_owned();
            run.error = Some(ChatError {
                code: "voice_task".to_owned(),
                message: "The private consultation failed; its outcome may be uncertain."
                    .to_owned(),
                ..Default::default()
            });
        }
    }
    run.finished_at = Some(finished);
    let _ = store.put_private_run(run);
}

fn task_failed() -> Response<Body> {
    fail(
        StatusCode::BAD_GATEWAY,
        "voice_task",
        "The private consultation failed; its outcome may be uncertain. Do not retry automatically.",
    )
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}

/// One consultation's handle on the chat: Go's `voiceWork` publish and peer.
struct Speaker {
    state: State,
    work: Arc<Voice>,
    agent: String,
}

impl Publish for Speaker {
    fn send(&self, call_id: &str, text: &str) -> private::Reply<String> {
        self.announce(call_id, text)?;
        Ok("Message sent to the user's typed conversation.".to_owned())
    }

    fn peer(
        &self,
        trigger: &str,
        target: &str,
        text: &str,
        intent: &str,
    ) -> private::Reply<String> {
        if target == self.agent {
            return Err("invalid private dispatch".into());
        }
        if trigger == "peer" && matches!(intent, "request" | "question") {
            return Err("peer requests cannot recursively wake peers".into());
        }
        if !matches!(intent, "request" | "question" | "result" | "status") {
            return Err("invalid private delivery intent".into());
        }
        {
            let store = self.state.lock().unwrap();
            if !matches!(store.thread(&self.work.thread), Ok(Some(_))) {
                return Err("peer is unavailable".into());
            }
            if !matches!(store.stored_definition(target), Ok(Some(_))) {
                return Err("peer is unavailable".into());
            }
        }
        let mut tasks = self.work.tasks.lock().unwrap();
        if tasks.len() >= 64 {
            return Err("voice delegation budget exhausted".into());
        }
        if matches!(intent, "request" | "question") {
            self.work.targets.lock().unwrap().insert(target.to_owned());
            tasks.push(Task {
                target: target.to_owned(),
                text: text.to_owned(),
                trigger: "peer".to_owned(),
            });
        } else {
            if private::spend(&self.work.output, text.len()).is_err() {
                return Err("voice message budget exhausted".into());
            }
            let mut notes = self.work.notes.lock().unwrap();
            if notes.len() >= 64 {
                return Err("voice message budget exhausted".into());
            }
            notes.push(Reply {
                agent_id: self.agent.clone(),
                name: String::new(),
                text: format!("Private {intent} to {target}: {text}"),
            });
        }
        Ok(
            "Private message accepted; results return to the spokesperson, not the user's chat."
                .to_owned(),
        )
    }

    fn charge(&self, bytes: usize) -> private::Reply<()> {
        private::spend(&self.work.output, bytes)
    }
}

impl Speaker {
    /// Go's `voiceWork.publish`: one message per tool call identity, published
    /// into the typed chat and never repeated.
    fn announce(&self, call_id: &str, text: &str) -> private::Reply<()> {
        let key = format!("{}\x00{}\x00{call_id}", self.work.id, self.agent);
        let id = format!(
            "voice-publish-{}",
            hex(
                ring::digest::digest(&ring::digest::SHA256, key.as_bytes()).as_ref(),
                16
            )
        );
        let fingerprint = hex(
            ring::digest::digest(&ring::digest::SHA256, text.as_bytes()).as_ref(),
            32,
        );
        let mut published = self.work.published.lock().unwrap();
        if let Some(previous) = published.get(&id) {
            if *previous != fingerprint {
                return Err("publication identity reused with different content".into());
            }
            return Ok(());
        }
        let mut store = self.state.lock().unwrap();
        let thread = match store.thread(&self.work.thread) {
            Ok(Some(thread)) => thread,
            _ => return Err("publication target is unavailable".into()),
        };
        if !store.is_member(&self.agent, thread.id()).unwrap_or(false) {
            return Err("publication target is unavailable".into());
        }
        let message = Message {
            id: id.clone(),
            thread_id: thread.id().to_owned(),
            role: "assistant".to_owned(),
            agent_id: Some(self.agent.clone()),
            status: "done".to_owned(),
            created_at: store.timestamp()?,
            parts: Some(vec![polymux_store::Part {
                kind: "text".to_owned(),
                text: Some(text.to_owned()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let event = MessageEvent {
            conversation_id: thread.id().to_owned(),
            kind: "message.done".to_owned(),
            message_id: Some(id.clone()),
            agent_id: Some(self.agent.clone()),
            ..Default::default()
        };
        store
            .append_message(event, message)
            .map_err(|_| "publish user-facing message")?;
        published.insert(id, fingerprint);
        Ok(())
    }
}

fn hex(bytes: &[u8], limit: usize) -> String {
    bytes
        .iter()
        .take(limit)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
