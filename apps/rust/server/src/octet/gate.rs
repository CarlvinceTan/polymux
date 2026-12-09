//! Go's gate: the gate plugins bound to a run's chats are asked about every tool call before it runs, and a stage that
//! has ended refuses the rest (`beforeTool` in coordination.go, `bindGate` and `boundChats` in gate.go).

use super::*;
use crate::serve::{plugin_service::PluginHost, plugins_api};

/// What the gate plugins decided about one call.
pub(super) enum Verdict {
    Allow,
    /// The call is refused, with the reason the model reads.
    Block(String),
}

/// What the gate needs to know of a run: its chat, what started it and its bot.
pub(super) struct Origin {
    pub(super) chat: String,
    pub(super) parent: Option<String>,
    pub(super) agent: String,
}

impl Origin {
    pub(super) fn of(run: &Run) -> Self {
        Self {
            chat: run.conversation_id.clone(),
            parent: run.parent_run_id.clone(),
            agent: run.agent_id.clone(),
        }
    }
}

/// Go's boundChats: a run's chat, its task's owner and the chats of what started it, so delegating work doesn't escape
/// their rules.
pub(super) fn bound_chats(state: &State, origin: &Origin) -> Vec<String> {
    let store = state.lock().unwrap();
    let mut chats = Vec::new();
    let (mut chat, mut parent) = (origin.chat.clone(), origin.parent.clone());
    loop {
        if let Ok(Some(owner)) = store.task_owner(&chat)
            && !owner.is_empty()
        {
            chats.push(chat);
            chats.push(owner);
        } else {
            chats.push(chat);
        }
        let Some(next) = parent else {
            return chats;
        };
        match store.run(&next) {
            Ok(run) => (chat, parent) = (run.conversation_id, run.parent_run_id),
            Err(_) => return chats,
        }
    }
}

/// Go's Manager.Check: every gate plugin has to allow the call, and one that can't answer blocks it, so stopping a gate
/// never lifts its rules.
pub(super) async fn check(
    state: &State,
    origin: &Origin,
    dir: &str,
    tool: &str,
    args: &str,
) -> Verdict {
    let chats = bound_chats(state, origin);
    let Ok(gates) = plugins_api::chat_gates(state, &chats) else {
        return Verdict::Block(
            "This chat's plugins could not be read, so the call was blocked.".to_owned(),
        );
    };
    let host = PluginHost::current();
    let args = serde_json::from_str::<Value>(args)
        .and_then(|value| serde_json::to_string(&value))
        .unwrap_or_else(|_| "null".to_owned());
    let mut asked = false;
    for gate in gates {
        let body = format!(
            "{{\"chat\":{},\"agent\":{},\"dir\":{},\"tool\":{},\"args\":{args}}}",
            json!(gate.chat),
            json!(origin.agent),
            json!(dir),
            json!(tool),
        );
        let answer = match &host {
            Some(host) => host.post_gate(&gate.plugin, body).await,
            None => None,
        };
        let Some(answer) = answer else {
            return Verdict::Block(format!(
                "{} isn't running, so the call was blocked.",
                gate.title
            ));
        };
        if answer.ask.is_some() {
            if asked {
                return Verdict::Block(
                    "More than one plugin asked for approval. The call was blocked.".to_owned(),
                );
            }
            asked = true;
            continue;
        }
        if !answer.allow {
            return Verdict::Block(if answer.reason.is_empty() {
                format!("{} blocked this call.", gate.title)
            } else {
                answer.reason
            });
        }
    }
    if asked {
        // Go carries the question to the person and waits for the answer; this port has no approval card yet.
        return Verdict::Block(
            "This chat's rules need an approval, but no one can answer it.".to_owned(),
        );
    }
    Verdict::Allow
}

/// A receipt for an external tool's intent, settled when the call ends. A call cut off by a stop settles as failed,
/// as Go's tool context cancels and its result reaches toolDone.
pub(super) struct Effect {
    state: State,
    run: String,
    call: String,
    settled: bool,
}

impl Effect {
    pub(super) fn settle(mut self, failed: bool) {
        self.settled = true;
        let _ = self
            .state
            .lock()
            .unwrap()
            .end_effect(&self.run, &self.call, failed);
    }
}

impl Drop for Effect {
    fn drop(&mut self) {
        if !self.settled {
            let _ = self
                .state
                .lock()
                .unwrap()
                .end_effect(&self.run, &self.call, true);
        }
    }
}

impl Runtime {
    /// The folder the gate tells plugins relative paths start from: the bot's working directory.
    pub(super) fn gate_dir(&self) -> String {
        let Some(definition) = self.definition.as_ref() else {
            return String::new();
        };
        match (&self.worktree, definition.workspace.is_empty()) {
            (Some(worktree), _) => worktree.clone(),
            (None, false) => PathBuf::from(&definition.workspace),
            (None, true) => self.data.join("agents").join(definition.agent.id()),
        }
        .to_string_lossy()
        .into_owned()
    }

    /// Whether the run's stage has ended, as Go's beforeTool reads it: a handoff, a checkpoint or a review notice was
    /// recorded, a hook failed, or an introduction runs anything but `ask_user`.
    pub(super) fn stage_ended(&self, run: &Run, coord: &coord::State, name: &str) -> bool {
        coord.handoff.is_some()
            || coord.checkpoint.is_some()
            || self.review_notice.is_some()
            || self.hook_failed
            || run.trigger == "created" && name != chat::ASK
    }

    /// Go's beforeTool for a tool the model called: the gate plugins first, then the ended stage. A blocked call leaves
    /// no tool row and no effect; an ended stage also ends the turn.
    pub(super) async fn before_tool(
        &mut self,
        state: &State,
        run: &Run,
        coord: &coord::State,
        call: &ToolCall<'_>,
    ) -> std::result::Result<Option<Effect>, Value> {
        let dir = self.gate_dir();
        if let Verdict::Block(reason) =
            check(state, &Origin::of(run), &dir, &call.name, call.args.get()).await
        {
            return Err(tool_result_with(
                &call.call_id,
                Err(format!("Tool call blocked: {reason}").into()),
                false,
            ));
        }
        if self.stage_ended(run, coord, &call.name) {
            return Err(tool_result_with(
                &call.call_id,
                Err("This stage cannot execute tools".into()),
                true,
            ));
        }
        if !self.external_tool(run, &call.name) {
            return Ok(None);
        }
        // An external tool records its intent before it runs, so a crash leaves a receipt to settle.
        let begun = state.lock().unwrap().begin_effect(
            &run.id,
            &call.call_id,
            &call.name,
            call.args.get().as_bytes(),
        );
        if begun.is_err() {
            self.hook_failed = true;
            return Err(tool_result_with(
                &call.call_id,
                Err("Could not record tool intent".into()),
                true,
            ));
        }
        Ok(Some(Effect {
            state: state.clone(),
            run: run.id.clone(),
            call: call.call_id.clone(),
            settled: false,
        }))
    }

    /// Go's externalTool for the tools whose effects this port does not record itself: the bot's own tools and the
    /// fixed list of tools that reach outside.
    fn external_tool(&self, _run: &Run, name: &str) -> bool {
        // These record their own receipts: pictures and video, device tools and the scripted fixture.
        if self.request.fixture_effect_ledger
            || matches!(name, "generate_image" | "generate_video")
            || tools::device::external(name)
        {
            return false;
        }
        const FIXED: [&str; 3] = ["http_request", "control_home", "manage_alarms"];
        FIXED.contains(&name)
            || self
                .definition
                .as_ref()
                .is_some_and(|definition| definition.tools.iter().any(|tool| tool == name))
    }
}
