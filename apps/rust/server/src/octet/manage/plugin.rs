//! Go's `install_plugin`: checks a plugin a bot built and asks the user to install it.
use super::{Manage, Result};
use crate::serve::plugins_api;
use polymux_store::{ChoiceOption, Message, Part};
use serde::Deserialize;
use serde_json::{json, value::RawValue};

#[derive(Default, Deserialize)]
#[serde(default)]
struct Input {
    path: String,
}

pub(super) fn execute(manage: &mut Manage<'_>, call_id: &str, args: &RawValue) -> Result<String> {
    let run = manage.run;
    // Go's scopedTurn: an introduction has no private context, and the bot must sit in its chat.
    if run.trigger == "created" {
        return Err("private context is unavailable in this turn".into());
    }
    if !manage.store.member(&run.agent_id, &run.conversation_id)? {
        return Err("invalid group members".into());
    }
    if run.agent_id != run.conversation_id {
        return Err("plugins are installed from a direct chat".into());
    }
    // A plugin runs outside its chat's rules, so it can't come from a chat that has any.
    if plugins_api::gated(manage.store, std::slice::from_ref(&run.conversation_id)) {
        return Err("this chat's rules don't allow installing plugins".into());
    }
    let input: Input = serde_json::from_str(args.get())?;
    if !std::path::Path::new(&input.path).is_absolute() {
        return Err("use the absolute path of the plugin's folder".into());
    }
    let staged = plugins_api::stage(
        manage.store,
        &manage.data.join("plugins"),
        std::path::Path::new(&input.path),
    )?;
    let mut question = format!("Install {}? {}", staged.title, staged.description)
        .trim()
        .to_owned();
    if staged.service {
        question.push_str(" It runs a program on this server with the server's access.");
    }
    let created_at = manage.store.timestamp()?;
    let message = Message {
        id: format!("install_plugin:{}:{}:{call_id}", staged.name, run.id),
        thread_id: run.conversation_id.clone(),
        role: "assistant".to_owned(),
        status: "done".to_owned(),
        created_at,
        agent_id: Some(run.agent_id.clone()),
        run_id: Some(run.id.clone()),
        parts: Some(vec![Part {
            kind: "choice".to_owned(),
            question: Some(question),
            allow_text: Some(false),
            options: Some(vec![
                ChoiceOption {
                    id: "_install".to_owned(),
                    label: "Install".to_owned(),
                },
                ChoiceOption {
                    id: "_skip".to_owned(),
                    label: "Not now".to_owned(),
                },
            ]),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let card = manage.store.post_message(message)?;
    *manage.posted += 1;
    super::emit_sorted(json!({
        "message_id": card.id,
        "waiting": "The user decides; their answer starts a new turn.",
    }))
}
