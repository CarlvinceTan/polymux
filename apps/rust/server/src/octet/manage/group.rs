//! Go's `create_group_chat` and `update_group_chat`.
use super::{Manage, Result};
use polymux_store::ThreadError;
use serde::Deserialize;
use serde_json::{json, value::RawValue};

pub(super) fn create(manage: &mut Manage<'_>, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        agent_ids: Vec<String>,
        title: String,
    }
    let input: Input = serde_json::from_str(args.get())?;
    let mut members = vec![manage.run.agent_id.clone()];
    for id in input.agent_ids {
        if !members.contains(&id) {
            members.push(id);
        }
    }
    let title = input.title.trim();
    if title.len() > 128 {
        return Err("keep the chat name within 128 characters".into());
    }
    // Go checks every member against its live bots before the store sees them.
    for member in &members {
        if manage.store.profile(member)?.is_none() {
            return Err("choose existing agents from the peer roster".into());
        }
    }
    let created = manage.store.create_thread(
        &polymux_store::new_id(),
        &members,
        (!title.is_empty()).then_some(title),
        None,
    );
    match created {
        // Go marshals a map, so its keys come out sorted.
        Ok(thread) => super::emit(&json!({
            "agent_ids": thread.agent_ids(),
            "chat_id": thread.id(),
            "title": thread.title(),
        })),
        Err(ThreadError::Members) => Err("invalid group members".into()),
        Err(_) => Err("the server could not create the group chat".into()),
    }
}

pub(super) fn update(manage: &mut Manage<'_>, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        chat_id: String,
        title: Option<String>,
        agent_ids: Option<Vec<String>>,
    }
    let input: Input = serde_json::from_str(args.get())?;
    let chat = if input.chat_id.is_empty() {
        manage.run.conversation_id.clone()
    } else {
        input.chat_id.clone()
    };
    if input.title.is_none() && input.agent_ids.is_none() {
        return Err("choose a group field to update".into());
    }
    let mut title = None;
    if let Some(raw) = &input.title {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return Err("invalid group title".into());
        }
        title = Some(trimmed.to_owned());
    }
    // Go keeps a live group per chat that is not a bot's own.
    if manage
        .store
        .thread(&chat)?
        .is_none_or(|thread| thread.is_main())
    {
        return Err("choose a group chat".into());
    }
    for member in input.agent_ids.iter().flatten() {
        if manage.store.profile(member)?.is_none() {
            return Err("unknown group member".into());
        }
    }
    manage
        .store
        .update_thread(
            &chat,
            title.as_deref(),
            None,
            None,
            input.agent_ids.as_deref(),
        )
        .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
            match error {
                ThreadError::Members => "invalid group members".into(),
                _ => "the server could not update the group chat".into(),
            }
        })?;
    let thread = manage.store.thread(&chat)?.ok_or("choose a group chat")?;
    super::emit(&thread)
}
