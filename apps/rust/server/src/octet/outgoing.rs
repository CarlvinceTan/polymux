//! The `message.outgoing` hook: plugins may reword what a bot sends the user before it is posted. A hook that fails or
//! answers badly leaves the message as it was.

use super::*;
use crate::serve::{plugin_service::PluginHost, plugins_api};

const WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// The arguments of a `send_to_user` or `ask_user` call with its text reworded by each hook in turn, or `None` when no
/// hook changed it.
pub(super) async fn reword(state: &State, run: &Run, tool: &str, args: &RawValue) -> Option<Box<RawValue>> {
    let (field, limit) = match tool {
        chat::SEND => ("text", 8192),
        chat::ASK => ("question", 4096),
        _ => return None,
    };
    let hooks = plugins_api::ready_hooks(state, plugins_api::HOOK_MESSAGE_OUTGOING, &run.conversation_id, false);
    if hooks.is_empty() {
        return None;
    }
    let host = PluginHost::current()?;
    let mut input: serde_json::Map<String, Value> = serde_json::from_str(args.get()).ok()?;
    let original = input.get(field)?.as_str()?.to_owned();
    let mut text = original.clone();
    for hook in hooks {
        let body = json!({ "chat": run.conversation_id, "agent": run.agent_id, "text": text }).to_string();
        let Some(reply) = host.post_hook(&hook.plugin, "/hooks/message.outgoing", body, WAIT).await else {
            continue;
        };
        if let Ok(Value::Object(answer)) = serde_json::from_slice::<Value>(&reply)
            && let Some(Value::String(next)) = answer.get("text")
            && !next.trim().is_empty()
            && next.len() <= limit
        {
            text.clone_from(next);
        }
    }
    if text == original {
        return None;
    }
    input.insert(field.to_owned(), Value::String(text));
    RawValue::from_string(Value::Object(input).to_string()).ok()
}
