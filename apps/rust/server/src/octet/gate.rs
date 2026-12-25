//! Go's gate: the gate plugins bound to a run's chats are asked about every tool call before it runs, and a stage that
//! has ended refuses the rest (`beforeTool` in coordination.go, `bindGate` and `boundChats` in gate.go).

use super::*;
use crate::serve::{
    approval_api,
    plugin_service::{GateAsk, PluginHost},
    plugins_api,
};
use polymux_store::{Approval, ApprovalOption};

/// Go's state.status text while a gate's question waits.
const WAITING: &str = "Waiting for your approval";

/// What the gate plugins decided about one call.
pub(super) enum Verdict {
    Allow,
    /// The call is refused, with the reason the model reads.
    Block(String),
}

/// What the gate needs to know of a run: its chat, what started it and its bot.
pub(super) struct Origin {
    pub(super) run: String,
    pub(super) chat: String,
    pub(super) parent: Option<String>,
    pub(super) agent: String,
}

impl Origin {
    pub(super) fn of(run: &Run) -> Self {
        Self {
            run: run.id.clone(),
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

/// The arguments as gates read them: reserialised once per call, `null` when they aren't JSON.
fn canonical_args(args: &str) -> String {
    serde_json::from_str::<Value>(args)
        .and_then(|value| serde_json::to_string(&value))
        .unwrap_or_else(|_| "null".to_owned())
}

/// What Go's Manager.Check answers: an allow, a refusal with its reason, or a question for the person.
enum Raw {
    Allow,
    Block(String),
    Ask(GateAsk),
}

/// Go's Manager.Check: every gate plugin has to allow the call, and one that can't answer blocks it, so stopping a gate
/// never lifts its rules. A plugin may instead ask the person; the answer comes back on a second post.
async fn check(
    state: &State,
    origin: &Origin,
    dir: &str,
    tool: &str,
    args: &(&str, std::sync::OnceLock<String>),
    answer: &str,
) -> Raw {
    let chats = bound_chats(state, origin);
    let Ok(gates) = plugins_api::chat_gates(state, &chats) else {
        return Raw::Block(
            "This chat's plugins could not be read, so the call was blocked.".to_owned(),
        );
    };
    if gates.is_empty() {
        return Raw::Allow;
    }
    let host = PluginHost::current();
    let args = args.1.get_or_init(|| canonical_args(args.0));
    // Everything but the chat is the same for each gate.
    let mut tail = format!(
        ",\"agent\":{},\"dir\":{},\"tool\":{},\"args\":{args}",
        json!(origin.agent),
        json!(dir),
        json!(tool),
    );
    if !answer.is_empty() {
        tail.push_str(&format!(",\"answer\":{}", json!(answer)));
    }
    tail.push('}');
    let mut asked = None;
    for gate in gates {
        let body = format!("{{\"chat\":{}{tail}", json!(gate.chat));
        let reply = match &host {
            Some(host) => host.post_gate(&gate.plugin, body).await,
            None => None,
        };
        let Some(reply) = reply else {
            return Raw::Block(format!(
                "{} isn't running, so the call was blocked.",
                gate.title
            ));
        };
        if let Some(ask) = reply.ask {
            if asked.is_some() {
                return Raw::Block(
                    "More than one plugin asked for approval. The call was blocked.".to_owned(),
                );
            }
            asked = Some(ask);
            continue;
        }
        if !reply.allow {
            return Raw::Block(if reply.reason.is_empty() {
                format!("{} blocked this call.", gate.title)
            } else {
                reply.reason
            });
        }
    }
    match asked {
        Some(ask) => Raw::Ask(ask),
        None => Raw::Allow,
    }
}

/// Go's beforeTool gate: the plugins are asked about the call and, when one asks the person, the question goes to the
/// chat as a card and waits for an answer, which the plugins see on a second post. `call` names the tool call, so a
/// resumed run finds the card it already posted.
pub(super) async fn decide(
    state: &State,
    origin: &Origin,
    dir: &str,
    tool: &str,
    args: &str,
    call: &str,
) -> Verdict {
    let args = (args, std::sync::OnceLock::new());
    let ask = match check(state, origin, dir, tool, &args, "").await {
        Raw::Allow => return Verdict::Allow,
        Raw::Block(reason) => return Verdict::Block(reason),
        Raw::Ask(ask) => ask,
    };
    let (answer, card) = match ask_approval(state, origin, call, ask).await {
        Ok(asked) => asked,
        Err(reason) => return Verdict::Block(reason),
    };
    let raw = check(state, origin, dir, tool, &args, &answer).await;
    // Go's settleApproval after the plugins' second answer.
    let status = if matches!(raw, Raw::Allow) {
        "allowed"
    } else {
        "denied"
    };
    settle(state, &origin.chat, &card, status, &answer);
    match raw {
        Raw::Allow => Verdict::Allow,
        Raw::Block(reason) => Verdict::Block(reason),
        // A plugin may ask once per call. Asking again would hold the turn with no way out.
        Raw::Ask(_) => Verdict::Block(
            "This chat's rules asked for another approval that can't be answered.".to_owned(),
        ),
    }
}

/// How long a gate's question waits for a person before the call is declined. Go fixes ten minutes;
/// POLYMUX_APPROVAL_TIMEOUT_MS shortens it for tests, in both servers.
fn approval_timeout() -> Duration {
    std::env::var("POLYMUX_APPROVAL_TIMEOUT_MS")
        .ok()
        .and_then(|text| text.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map_or(Duration::from_secs(600), Duration::from_millis)
}

/// Go keeps one run record, so the line a gate's question left on it stays until another replaces it. Rust's turn holds
/// its own copy of the run, so what the question wrote to the store is read back into it.
pub(super) fn keep_waiting_status(state: &State, run: &mut Run) {
    let Ok(fresh) = state.lock().unwrap().run(&run.id) else {
        return;
    };
    if fresh.status_text.as_deref() == Some(WAITING) && run.status_text != fresh.status_text {
        run.status_text = fresh.status_text;
        run.summary = fresh.summary;
    }
}

/// Go's clip: shortens text to a number of runes, leaving what already fits in that many bytes whole.
fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    text.chars().take(limit).collect()
}

/// Go's approvalID: nested calls use slash-separated ids, and approval ids are one URL segment.
fn approval_id(run: &str, call: &str) -> String {
    if call.contains('/') {
        return format!("approval:{run}:nested:{}", super::core::sha256_hex(call));
    }
    format!("approval:{run}:{call}")
}

/// Closes a card as Go's settleApproval does, logging a refusal rather than failing the call.
fn settle(state: &State, thread: &str, card: &str, status: &str, answer: &str) {
    let _ = state
        .lock()
        .unwrap()
        .settle_approval(thread, card, status, answer);
}

/// Settles a card as expired if the wait ends any way but an answer: a stop drops the call, as Go's context cancels.
struct Expiry<'a> {
    state: &'a State,
    thread: &'a str,
    card: &'a str,
    done: bool,
}

impl Drop for Expiry<'_> {
    fn drop(&mut self) {
        if !self.done {
            settle(self.state, self.thread, self.card, "expired", "");
        }
    }
}

/// Go's askApproval: carries a gate's question to the chat and waits for an answer, returning the answer and the card.
/// The question, its options and what an answer means belong to the plugin.
async fn ask_approval(
    state: &State,
    origin: &Origin,
    call: &str,
    ask: GateAsk,
) -> std::result::Result<(String, String), String> {
    let title = clip(ask.title.trim(), 256);
    if title.is_empty() {
        return Err("This chat's rules asked for an approval without a question.".to_owned());
    }
    if ask.options.is_empty() || ask.options.len() > 8 {
        return Err("This chat's rules asked for an approval with no answers.".to_owned());
    }
    let detail = clip(ask.detail.trim(), 4096);
    let mut options = Vec::with_capacity(ask.options.len());
    for option in &ask.options {
        let (id, label) = (option.id.trim(), option.label.trim());
        if !matches!(option.outcome.as_str(), "allow" | "deny") {
            return Err(
                "This chat's rules offered an approval answer without an outcome.".to_owned(),
            );
        }
        if id.is_empty()
            || label.is_empty()
            || id.len() > 64
            || label.len() > 128
            || options.iter().any(|seen: &ApprovalOption| seen.id == id)
        {
            return Err("This chat's rules offered an invalid approval answer.".to_owned());
        }
        options.push(ApprovalOption {
            id: id.to_owned(),
            label: label.to_owned(),
            outcome: option.outcome.clone(),
        });
    }
    let id = approval_id(&origin.run, call);
    let stored = {
        let mut store = state.lock().unwrap();
        let message = Message {
            id,
            thread_id: origin.chat.clone(),
            role: "assistant".into(),
            parts: Some(vec![Part {
                kind: "approval".into(),
                approval: Some(Approval {
                    title,
                    detail: (!detail.is_empty()).then_some(detail),
                    status: "pending".into(),
                    options: Some(options),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            status: "done".into(),
            created_at: store.timestamp().map_err(|error| error.to_string())?,
            agent_id: Some(origin.agent.clone()),
            run_id: Some(origin.run.clone()),
            ..Default::default()
        };
        store
            .post_message(message)
            .map_err(|error| error.to_string())?
    };
    // A resumed run can find the card it already answered.
    if let Some(approval) = stored
        .parts
        .as_ref()
        .and_then(|parts| parts.first())
        .and_then(|part| part.approval.as_ref())
        && approval.status != "pending"
    {
        return match &approval.answer_id {
            Some(answer) => Ok((answer.clone(), stored.id)),
            None => Err("This approval was already closed.".to_owned()),
        };
    }
    // Go's state.status: the run shows what it waits for.
    {
        let mut store = state.lock().unwrap();
        if let Ok(mut run) = store.run(&origin.run)
            && run.status_text.as_deref() != Some(WAITING)
        {
            run.status_text = Some(WAITING.to_owned());
            run.summary = WAITING.to_owned();
            let _ = store.run_event(&mut run, "run.update");
        }
        let _ = store.approval_notice(&stored);
    }
    let mut waiter = approval_api::Waiter::new(&stored.id);
    let mut expiry = Expiry {
        state,
        thread: &origin.chat,
        card: &stored.id,
        done: false,
    };
    match tokio::time::timeout(approval_timeout(), waiter.answer.recv()).await {
        Ok(Some(answer)) => {
            expiry.done = true;
            Ok((answer, stored.id.clone()))
        }
        Ok(None) | Err(_) => {
            Err("This approval wasn't answered in time, so the call was declined.".to_owned())
        }
    }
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
        if let Verdict::Block(reason) = decide(
            state,
            &Origin::of(run),
            &dir,
            &call.name,
            call.args.get(),
            &call.call_id,
        )
        .await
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_bytes_then_runes_like_go() {
        // Text that fits in the limit's bytes stays whole; longer text is cut to the limit's runes.
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("abcd", 3), "abc");
        let wide = "é".repeat(200);
        assert_eq!(clip(&wide, 256), wide);
        assert_eq!(clip(&"é".repeat(300), 256).chars().count(), 256);
    }

    #[test]
    fn nested_calls_get_one_url_segment() {
        assert_eq!(approval_id("run:1", "call-1"), "approval:run:1:call-1");
        let nested = approval_id("run:1", "call-1/inner");
        assert!(nested.starts_with("approval:run:1:nested:") && !nested.contains('/'));
        assert_eq!(nested.len(), "approval:run:1:nested:".len() + 64);
    }
}
