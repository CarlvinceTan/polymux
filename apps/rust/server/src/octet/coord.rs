//! The coordination tools a roster turn runs: `task`, `message_agent` /
//! `handoff_agent`, `manage_tasks`, and the task-thread trio. Behaviour mirrors
//! `apps/server/internal/server/{child,coordination,task,task_thread}.go`.
use super::{Result, Run, Store, coordinate, json};
use polymux_store::{Checkpoint, ExternalAgent, Message, Part, PeerDelivery, Task, Work};
use serde::Deserialize;
use serde_json::value::RawValue;

const MAX_HOPS: i64 = 6;
const GROUP_DEPTH: i64 = 6;
const GROUP_FANOUT: i64 = 3;

/// Go's `turnState` fields these tools read and set.
#[derive(Default)]
pub(super) struct State {
    /// The group member a handoff ended this stage with.
    pub(super) handoff: Option<String>,
    /// Set while this stage's continuation is staged.
    pub(super) checkpoint: Option<Checkpoint>,
    /// The durable task this turn advances, once `start_task` has run.
    #[allow(dead_code)]
    pub(super) task: Option<Task>,
}

/// Runs one coordination tool, answering the JSON its result carries or the
/// message Go's tool returns as its error.
pub(super) fn execute(
    store: &mut Store,
    run: &mut Run,
    state: &mut State,
    call_id: &str,
    name: &str,
    args: &RawValue,
    registry: &super::external::Prepared,
) -> Result<String> {
    if run.trigger == "child"
        && matches!(
            name,
            coordinate::TASK | coordinate::MESSAGE | coordinate::HANDOFF | coordinate::MANAGE_TASKS
        )
    {
        return Err("Child tasks cannot delegate or schedule continuations".into());
    }
    match name {
        coordinate::TASK => delegate(store, run, call_id, args, registry),
        coordinate::MESSAGE => peer(store, run, state, call_id, args, false),
        coordinate::HANDOFF => peer(store, run, state, call_id, args, true),
        coordinate::MANAGE_TASKS => manage_tasks(store, run, state, args),
        coordinate::CREATE_TASK => create_task(store, run, call_id, args),
        coordinate::READ_TASK => read_task(store, run, args),
        coordinate::UPDATE_TASK => update_task(store, run, args),
        _ => Err("unsupported coordination tool".into()),
    }
}

/// Go's `task` tool arguments.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Input {
    pub(super) action: String,
    pub(super) prompt: String,
    pub(super) agent_id: String,
    pub(super) external: Option<External>,
}

/// Go's `contract.ExternalAgent`: the ACP registry ID, or a command to launch.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct External {
    pub(super) agent: String,
    pub(super) command: String,
    pub(super) args: Vec<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn bounded(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn delegate(
    store: &mut Store,
    run: &Run,
    call_id: &str,
    args: &RawValue,
    registry: &super::external::Prepared,
) -> Result<String> {
    let input: Input = serde_json::from_str(args.get())?;
    match input.action.as_str() {
        "list" => {
            let runs = store.children(&run.agent_id)?;
            #[derive(serde::Serialize)]
            struct Child {
                id: String,
                #[serde(rename = "agentID")]
                agent_id: String,
                status: String,
                summary: String,
                #[serde(rename = "createdAt")]
                created_at: String,
                #[serde(skip_serializing_if = "String::is_empty")]
                output: String,
            }
            let mut out = Vec::new();
            for child in runs {
                let output = store
                    .child_messages(&child.id)?
                    .last()
                    .map(|data| {
                        bounded(
                            &Store::message_text(
                                &serde_json::from_str::<Message>(data).unwrap_or_default(),
                            ),
                            2048,
                        )
                    })
                    .unwrap_or_default();
                out.push(Child {
                    id: child.id,
                    agent_id: child.agent_id,
                    status: child.status,
                    summary: child.summary,
                    created_at: child.created_at,
                    output,
                });
            }
            coordinate::encode(&out)
        }
        "stop" => {
            #[derive(Default, Deserialize)]
            #[serde(default)]
            struct Stop {
                id: String,
            }
            let stop: Stop = serde_json::from_str(args.get())?;
            let ids = store.stop_child(&run.agent_id, &stop.id)?;
            let _ = ids;
            coordinate::encode(&json!({ "stopped": true }))
        }
        "agents" => {
            #[derive(serde::Serialize)]
            struct Entry {
                id: String,
                name: String,
                description: String,
                #[serde(skip_serializing_if = "is_false")]
                installed: bool,
            }
            let out: Vec<Entry> = registry
                .agents
                .iter()
                .map(|agent| Entry {
                    id: agent.id.clone(),
                    name: agent.name.clone(),
                    description: agent.description.clone(),
                    installed: registry.installed.contains(&agent.id),
                })
                .collect();
            if out.is_empty() {
                return Err("the ACP registry is unavailable; use external.command instead".into());
            }
            coordinate::encode(&out)
        }
        "run" => {
            if run.trigger == "created" || run.trigger == "child" || run.id.is_empty() {
                return Err("spawning requires an active bot turn".into());
            }
            let target = if input.agent_id.is_empty() {
                &run.agent_id
            } else {
                &input.agent_id
            };
            let external = external(registry, input.external.as_ref())?;
            let child = store.spawn(&run.id, call_id, target, &input.prompt, external)?;
            coordinate::encode(&child)
        }
        _ => Err("invalid task action".into()),
    }
}

/// Go's `delegateTool.external`: checks the agent a task should run on and
/// names it for display.
fn external(
    registry: &super::external::Prepared,
    input: Option<&External>,
) -> Result<Option<ExternalAgent>> {
    let Some(input) = input else {
        return Ok(None);
    };
    if input.agent.is_empty() && input.command.trim().is_empty() {
        return Ok(None);
    }
    if !input.agent.is_empty() {
        if !input.command.is_empty() || !input.args.is_empty() {
            return Err("set external.agent or external.command, not both".into());
        }
        let Some(agent) = registry
            .named
            .as_ref()
            .filter(|agent| agent.id == input.agent)
        else {
            return Err(format!(
                "{:?} is not in the ACP registry; use action agents to list it",
                input.agent
            )
            .into());
        };
        return Ok(Some(ExternalAgent {
            agent: agent.id.clone(),
            name: agent.name.clone(),
            ..ExternalAgent::default()
        }));
    }
    let command = input.command.trim().to_owned();
    if command.contains(['\0', '\r', '\n']) || input.args.iter().any(|arg| arg.contains('\0')) {
        return Err("invalid external command".into());
    }
    let name = command.rsplit('/').next().unwrap_or_default().to_owned();
    Ok(Some(ExternalAgent {
        name,
        command,
        args: input.args.clone(),
        ..ExternalAgent::default()
    }))
}

fn peer(
    store: &mut Store,
    run: &Run,
    state: &mut State,
    call_id: &str,
    args: &RawValue,
    handoff: bool,
) -> Result<String> {
    let hops = store
        .work(&run.job_id)
        .map(|work| work.hops)
        .unwrap_or_default();
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        agent_id: String,
        message: String,
        intent: String,
    }
    let input: Input = serde_json::from_str(args.get())?;
    if input.message.trim().is_empty() || input.message.len() > 8192 || input.agent_id.len() > 128 {
        return Err("invalid peer message".into());
    }
    if state.handoff.is_some() || run.trigger == "created" {
        return Err("stage has ended".into());
    }
    if input.agent_id == run.agent_id {
        return Err("cannot dispatch to yourself".into());
    }
    let thread = store
        .thread(&run.conversation_id)?
        .ok_or("missing conversation")?;
    let in_group = thread.is_shared();
    if handoff != in_group {
        return Err(
            "use a group handoff for group work; private peer delivery is direct-chat only".into(),
        );
    }
    let mut intent = input.intent.clone();
    if !in_group && hops >= MAX_HOPS && intent != "fyi" {
        return Err("peer chain reached six hops; use fyi for a final note".into());
    }
    if handoff {
        if hops >= GROUP_DEPTH || GROUP_FANOUT == 0 {
            return Err("group delegation limit reached; finish this stage in the group".into());
        }
        if !thread.agent_ids().iter().any(|id| id == &input.agent_id) {
            return Err("Agent is no longer a member of this chat.".into());
        }
        if Some(&input.agent_id) == run.parent_run_id.as_deref().and_then(|_| None).or(None) {
            // Placeholder; the sender check below uses the job's from-agent.
        }
        intent = "handoff".to_owned();
    } else if !matches!(
        intent.as_str(),
        "request" | "question" | "result" | "status" | "fyi"
    ) {
        return Err("invalid delivery intent".into());
    }
    let id = format!("delivery:{}:{}", run.id, call_id);
    let target_thread = if handoff {
        thread.id().to_owned()
    } else {
        input.agent_id.clone()
    };
    let text = input.message.clone();
    let work = Work {
        trigger: "peer".to_owned(),
        message: Message {
            id: id.clone(),
            thread_id: target_thread,
            role: "user".to_owned(),
            parts: Some(vec![Part {
                kind: "text".to_owned(),
                text: Some(text.clone()),
                ..Default::default()
            }]),
            created_at: store.timestamp()?,
            ..Default::default()
        },
        parent_run_id: Some(run.id.clone()),
        delivery_id: id.clone(),
        task: text.clone(),
        hops: (hops + 1).min(MAX_HOPS),
        from_agent_id: run.agent_id.clone(),
        ..Default::default()
    };
    if handoff {
        let mut work = work;
        work.trigger = "handoff".to_owned();
        work.routing = "explicit".to_owned();
        work.targets = Some(vec![input.agent_id.clone()]);
        work.parent_run_id = Some(run.id.clone());
        work.delivery_id = id.clone();
        work.task = text.clone();
        let root = work.message.id.clone();
        work.message.reply_to_id = Some(root);
        work.message.id = id.clone();
        work.hops = hops + 1;
        work.from_agent_id = run.agent_id.clone();
        deliver(store, run, state, work, input.agent_id.clone(), intent)?;
        return coordinate::encode(&json!({ "id": id }));
    }
    deliver(store, run, state, work, input.agent_id.clone(), intent)?;
    coordinate::encode(&json!({ "id": id }))
}

fn deliver(
    store: &mut Store,
    run: &Run,
    state: &mut State,
    mut work: Work,
    target: String,
    intent: String,
) -> Result<()> {
    let wake = work.trigger != "handoff" && intent != "fyi";
    let delivery = PeerDelivery {
        id: work.delivery_id.clone(),
        source_agent_id: run.agent_id.clone(),
        target_agent_id: target.clone(),
        conversation_id: work.message.thread_id.clone(),
        parent_run_id: run.id.clone(),
        intent: intent.clone(),
        status: if wake || work.trigger == "handoff" {
            "queued"
        } else {
            "delivered"
        }
        .to_owned(),
        created_at: store.timestamp()?,
        hops: Some(work.hops),
        ..Default::default()
    };
    store.deliver(delivery, &work, wake)?;
    if work.trigger == "handoff" {
        state.handoff = Some(target);
    }
    let _ = &mut work;
    Ok(())
}

fn manage_tasks(
    store: &mut Store,
    run: &Run,
    state: &mut State,
    args: &RawValue,
) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        action: String,
        id: String,
        goal: String,
        next: String,
        evidence: String,
        after_seconds: i64,
        wait_for_user: bool,
    }
    let input: Input = serde_json::from_str(args.get())?;
    if run.trigger == "created" {
        return Err("no task scope".into());
    }
    let checkpoint = Checkpoint {
        goal: input.goal.clone(),
        next: input.next.clone(),
        evidence: input.evidence.clone(),
        after: input.after_seconds,
        wait: input.wait_for_user,
    };
    match input.action.as_str() {
        "list" => coordinate::encode(&store.tasks(&run.agent_id, &run.conversation_id)?),
        "cancel" => {
            let id = store.cancel_task(&run.agent_id, &run.conversation_id, &input.id)?;
            let _ = id;
            coordinate::encode(&json!({ "cancelled": true }))
        }
        "resume" => {
            store.resume_task(&run.agent_id, &run.conversation_id, &input.id, &checkpoint)?;
            coordinate::encode(&json!({ "resumed": true }))
        }
        "checkpoint" => {
            let pending = store.pending_effects(&run.id)?;
            if pending > 0 {
                return Err(
                    "a tool effect is ambiguous; review it before creating a continuation".into(),
                );
            }
            if !checkpoint.valid() {
                return Err("task cannot continue".into());
            }
            if state.checkpoint.is_some() || state.handoff.is_some() {
                return Err("task cannot continue".into());
            }
            state.checkpoint = Some(checkpoint);
            Ok(
                "Checkpoint staged; it becomes durable only when this stage finishes successfully."
                    .to_owned(),
            )
        }
        _ => Err("invalid task action".into()),
    }
}

fn task_summary(thread: &polymux_store::Thread) -> Result<serde_json::Value> {
    let task = thread.task().ok_or("thread is not a task")?;
    Ok(json!({
        "id": thread.id(),
        "name": thread.title(),
        "description": task.description,
        "status": task.status,
        "working": task.workers > 0 || thread.runs().iter().any(|run| !polymux_store::Run::terminal(&run.status)),
        "updatedAt": task.updated_at,
    }))
}

fn create_task(store: &mut Store, run: &Run, call_id: &str, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        name: String,
        description: String,
    }
    let input: Input = serde_json::from_str(args.get())?;
    if run.conversation_id != run.agent_id {
        return Err("tasks start from your main chat".into());
    }
    if input.name.is_empty() || input.description.is_empty() {
        return Err("a task needs a name and description".into());
    }
    let digest = super::core::sha256_hex(&format!("{}:{}", run.id, call_id));
    let id = format!("task-{}", &digest[..21]);
    let (thread, _) = store.create_task(
        &id,
        &run.agent_id,
        &run.conversation_id,
        &input.name,
        &input.description,
    )?;
    coordinate::encode(&task_summary(&thread)?)
}

fn read_task(store: &mut Store, run: &Run, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        id: String,
    }
    let input: Input = serde_json::from_str(args.get())?;
    if input.id.is_empty() {
        let tasks = store.agent_tasks(&run.agent_id)?;
        let mut out = Vec::new();
        for task in &tasks {
            out.push(task_summary(task)?);
        }
        return coordinate::encode(&out);
    }
    let thread = store.thread(&input.id)?.ok_or("task not found")?;
    if thread.task().is_none() || thread.agent_id() != run.agent_id {
        return Err("task not found".into());
    }
    #[derive(serde::Serialize)]
    struct Entry {
        role: String,
        text: String,
    }
    let history: Vec<Entry> = store
        .task_messages(&input.id, 20)?
        .into_iter()
        .map(|message| Entry {
            role: message.role.clone(),
            text: bounded(&Store::message_text(&message), 2048),
        })
        .collect();
    let mut out = task_summary(&thread)?;
    out["messages"] = serde_json::from_str(&coordinate::encode(&history)?)?;
    coordinate::encode(&out)
}

fn update_task(store: &mut Store, run: &Run, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        id: String,
        name: Option<String>,
        description: Option<String>,
        status: Option<String>,
    }
    let input: Input = serde_json::from_str(args.get())?;
    let id = if input.id.is_empty() {
        run.conversation_id.clone()
    } else {
        input.id.clone()
    };
    let updated = store.edit_task(
        &id,
        &run.agent_id,
        polymux_store::TaskEdit {
            name: input.name.as_deref(),
            description: input.description.as_deref(),
            status: input.status.as_deref(),
            pinned: None,
        },
    )?;
    if id == run.conversation_id
        && run.conversation_id != run.agent_id
        && input.status.as_deref() == Some("done")
    {
        let mut report = String::new();
        if let Some(message) = store.task_messages(&id, 1)?.into_iter().next() {
            report = bounded(&Store::message_text(&message), 2048);
        }
        store.wake_owner(&run.agent_id, &id, updated.title(), &report)?;
    }
    coordinate::encode(&task_summary(&updated)?)
}
