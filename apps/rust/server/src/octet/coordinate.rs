//! The coordination tools a roster turn declares: `task`, `message_agent` /
//! `handoff_agent`, `manage_tasks`, and the task-thread trio. Copy from Go's
//! `child.go`, `coordination.go`, `task.go` and `task_thread.go`; regenerate
//! rather than edit.
use serde_json::{Value, json};

pub(super) const TASK: &str = "task";
pub(super) const MESSAGE: &str = "message_agent";
pub(super) const HANDOFF: &str = "handoff_agent";
pub(super) const MANAGE_TASKS: &str = "manage_tasks";
pub(super) const CREATE_TASK: &str = "create_task";
pub(super) const READ_TASK: &str = "read_task";
pub(super) const UPDATE_TASK: &str = "update_task";

/// The tools a roster turn offers beyond chat and the core set.
pub(super) const HANDLED: [&str; 7] = [
    TASK,
    MESSAGE,
    HANDOFF,
    MANAGE_TASKS,
    CREATE_TASK,
    READ_TASK,
    UPDATE_TASK,
];

/// Go's at-least-one-of-six earlier tools.
pub(super) fn schemas(
    tools: &[&str],
    group: bool,
    private: bool,
    installed: &[String],
) -> Vec<Value> {
    let mut out = Vec::new();
    for name in tools {
        match *name {
            TASK => out.push(task_schema(installed)),
            MESSAGE if !group => out.push(peer_schema(false, private)),
            HANDOFF if group => out.push(peer_schema(true, private)),
            MANAGE_TASKS => out.push(tasks_schema()),
            CREATE_TASK => out.push(thread_schema("create")),
            READ_TASK => out.push(thread_schema("read")),
            UPDATE_TASK => out.push(thread_schema("update")),
            _ => {}
        }
    }
    out
}

/// Go's `delegateTool.Description`: the external hint names what is installed.
pub(super) fn task_description(enabled: bool, installed: &[String]) -> String {
    if !enabled {
        return "List or stop previously delegated tasks. New task delegation is disabled by the user."
            .to_owned();
    }
    let hint = "External agents: set external to run the task on an Agent Client Protocol agent instead of a Polymux bot. Polymux is for operational automation, so do that work yourself. Hand specialised work, above all coding (writing, changing, reviewing or debugging code in a repository), to an external agent built for it when one is installed, unless the user or your instructions say otherwise. Use one the user or your instructions name even if it isn't installed: external.agent takes any ACP registry ID (action agents lists them), or external.command and external.args launch any ACP command. The task's working directory is your workspace when you have one; otherwise name the absolute path to work in.";
    format!(
        "Delegate a bounded task to a subagent in a fresh session. Run returns a task ID immediately; the result returns automatically when finished. Give a self-contained prompt with relevant context and the expected result, never unrelated private history or secrets. Omit agent_id to use your own agent; set it to select an available agent. Children cannot delegate. Use list to inspect tasks and their latest output, or stop with id to cancel one.\n\n{hint} {}",
        match installed {
            [] => "None are installed on this server.".to_owned(),
            names => format!("Installed on this server: {}.", names.join(", ")),
        }
    )
}

fn task_schema(installed: &[String]) -> Value {
    json!({
        "name": TASK,
        "description": task_description(true, installed),
        "parameters": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": {"type": "string", "enum": ["run", "list", "stop", "agents"]},
                "prompt": {"type": "string", "minLength": 1, "maxLength": 8192, "description": "Self-contained instructions for run"},
                "agent_id": {"type": "string", "maxLength": 128},
                "id": {"type": "string", "maxLength": 256, "description": "Task ID for stop"},
                "external": {
                    "type": "object",
                    "additionalProperties": false,
                    "description": "Run on an external agent: agent, or command with args",
                    "properties": {
                        "agent": {"type": "string", "maxLength": 128, "description": "ACP registry ID, such as claude-acp"},
                        "command": {"type": "string", "maxLength": 4096, "description": "ACP executable, when no registry agent fits"},
                        "args": {"type": "array", "maxItems": 64, "items": {"type": "string", "maxLength": 4096}}
                    }
                }
            },
            "required": ["action"]
        }
    })
}

fn peer_schema(handoff: bool, private: bool) -> Value {
    let mut properties = json!({
        "agent_id": {"type": "string", "description": "Stable target agent ID, not its name"},
        "message": {"type": "string", "maxLength": 8192}
    });
    let mut required = vec![json!("agent_id"), json!("message")];
    if !handoff {
        let mut intents = vec!["request", "question", "result", "status"];
        if !private {
            intents.push("fyi");
        }
        properties["intent"] = json!({"type": "string", "enum": intents});
        required.push(json!("intent"));
    }
    json!({
        "name": if handoff { HANDOFF } else { MESSAGE },
        "description": peer_description(handoff, private),
        "parameters": {
            "type": "object",
            "additionalProperties": false,
            "properties": properties,
            "required": required
        }
    })
}

fn peer_description(handoff: bool, private: bool) -> &'static str {
    if private {
        return "Message a bot privately by stable ID during this voice consultation. request/question start a private consultation with its scoped memory and typed history; result/status add private notes for the spokesperson. Peer consultations cannot recursively request other peers. Findings return to the spokesperson; these exchanges do not appear in typed chats. Share relevant task context without copying unrelated private history. Write the clear ask, the context they need and the result you expect, with no chatter.";
    }
    if handoff {
        return "Pass a task to a group member by stable ID and end your stage. State the task, the context they need and the result you expect, with no chatter. Members can speak again when invited; do not hand straight back to the sender. Group delegation limits apply. An @Name in your final reply also invites that member to respond.";
    }
    "Message a bot by stable ID. request/question/result/status wake it in its own chat with its existing history; fyi only records a note. Messages appear in both chats. Results are returned automatically; chains allow up to six hops. Share relevant task context without copying unrelated private history. Write the clear ask or info, the context they need and the result you expect, with no greetings, thanks or chatter. Message a bot only when it helps the user's goal, and contact several about one effort only if the user asked. Paraphrase the user rather than relaying their words."
}

fn tasks_schema() -> Value {
    json!({
        "name": MANAGE_TASKS,
        "description": "List/cancel scoped multi-step tasks, or checkpoint this stage for a fresh automatic continuation after_seconds later. Call checkpoint alone at the end of a successful stage; no further tools can run. Save the established goal, next step and concrete evidence, never tool calls to replay or secrets. Set wait_for_user only when you need the user's answer; a dependency that may clear on its own is better served by after_seconds, which re-checks automatically. Resume a parked task when its answer or dependency is available, and verify any ambiguous effects before retrying. To monitor work that runs on its own, checkpoint with after_seconds of 60 or more (up to 288 checks) until everything watched is finished or blocked. Immediate continuations are bounded to 8 stages and all of them to 256 KiB output.",
        "parameters": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": {"type": "string", "enum": ["list", "checkpoint", "cancel", "resume"]},
                "id": {"type": "string"},
                "goal": {"type": "string", "maxLength": 4096},
                "next": {"type": "string", "maxLength": 8192},
                "evidence": {"type": "string", "maxLength": 8192},
                "after_seconds": {"type": "integer", "minimum": 0, "maximum": 604800},
                "wait_for_user": {"type": "boolean"}
            },
            "required": ["action"]
        }
    })
}

fn thread_schema(action: &str) -> Value {
    let id = json!({"type": "string", "maxLength": 128});
    let name = json!({"type": "string", "maxLength": 128});
    let description = json!({"type": "string", "maxLength": 8192});
    let (description_text, properties, required) = match action {
        "create" => (
            "Start a task in its own thread, which you work on there while this chat stays free. The user can follow it and message you in it. Use it for work that will take a while or that the user will want to follow on its own, not for quick answers. The thread starts without this conversation, so the description must be self-contained: the goal, the specifics, relevant context and what done looks like.",
            json!({"name": name, "description": description}),
            Some(vec!["name", "description"]),
        ),
        "read" => (
            "List your unfinished and recently finished tasks, or set id to read one task and its latest messages.",
            json!({"id": id}),
            None,
        ),
        _ => {
            let mut properties = json!({
                "id": id,
                "name": name,
                "description": description,
                "status": {"type": "string", "enum": ["open", "done"]}
            });
            properties["id"] = id;
            (
                "Change a task's name, description or status. Omit id to change the task of this thread. Set status to done once its result is delivered, or open to resume it.",
                properties,
                None,
            )
        }
    };
    let mut parameters = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": properties
    });
    if let Some(required) = required {
        parameters["required"] = json!(required);
    }
    json!({
        "name": format!("{action}_task"),
        "description": description_text,
        "parameters": parameters
    })
}

/// Encodes one tool result the way Go's `toolResult` marshals it.
pub(super) fn encode(value: &impl serde::Serialize) -> super::Result<String> {
    polymux_settings::to_json(value).ok_or_else(|| "could not encode tool result".into())
}
