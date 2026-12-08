//! The management and output tools a roster turn offers beyond chat: bot, group
//! chat, sidebar, model selection, HTML cards and attachments. Behaviour
//! mirrors `apps/server/internal/server`.
mod group;
mod html;
mod integrations;
mod plugin;
pub(super) mod schema;
mod section;
pub(super) mod team;
#[cfg(test)]
mod tests;

use super::{Result, Run, Store};
use serde_json::value::RawValue;

/// Go's `htmlText`: an HTML card's visible text, which the diff card shares.
pub(crate) use html::html_text;
pub(super) use schema::schemas as declared;

/// Whether a management or output tool of this name exists.
pub(super) fn handles(name: &str) -> bool {
    schema::HANDLED.contains(&name)
}

/// Encodes one tool result the way Go's `toolResult` marshals it.
pub(super) fn emit<T: serde::Serialize>(value: &T) -> Result<String> {
    polymorph_settings_to_json(value)
}

/// Sorts only the top-level keys, for a result whose nested values keep their struct order.
pub(super) fn emit_top_sorted(value: serde_json::Value) -> Result<String> {
    let serde_json::Value::Object(map) = value else {
        return emit(&value);
    };
    let mut entries: Vec<_> = map.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    emit(&serde_json::Value::Object(entries.into_iter().collect()))
}

/// What Go queues for a bot whose setup changed while it was running.
pub(crate) const RELOAD_NOTE: &str =
    "Your tools and skills were updated and are now loaded. Carry on with what you were doing.";

/// Encodes a built result with its keys sorted, as Go marshals a map.
pub(super) fn emit_sorted(value: serde_json::Value) -> Result<String> {
    emit(&sorted(value))
}

/// Go marshals maps with sorted keys; this puts a built object in the same order.
pub(super) fn sorted(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(entries.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

/// Go's `sidebarFailure`: an error tool result carrying the saved error code.
pub(super) fn failure(code: &str, message: &str) -> Result<String> {
    let value = emit(&sorted(serde_json::json!({
        "error": code,
        "message": message,
        "changed": false,
    })))?;
    Err(crate::octet::tools::output::Rendered(value).into())
}

fn polymorph_settings_to_json<T: serde::Serialize>(value: &T) -> Result<String> {
    polymux_settings::to_json(value).ok_or_else(|| "could not encode tool result".into())
}

/// Whether a management tool is deferred behind Go's `tool_search`. This slice
/// does not port `tool_search`; the turn declares only the non-deferred tools.
#[allow(dead_code)]
pub(super) fn deferred(name: &str) -> bool {
    matches!(
        name,
        schema::CREATE_AGENT
            | schema::DELETE_AGENT
            | schema::CREATE_GROUP_CHAT
            | schema::UPDATE_GROUP_CHAT
            | schema::ORGANIZE_CHATS
    )
}

/// One turn's management tools: the run they belong to, the store they write,
/// and the removals a delete schedules for after the turn finalises.
pub(super) struct Manage<'a> {
    pub(super) store: &'a mut Store,
    pub(super) run: &'a Run,
    /// The turn's reply message, which HTML cards and attachments publish onto.
    pub(super) reply: &'a mut polymux_store::Message,
    /// The bot's data directory, under which attachments are saved.
    pub(super) data: &'a std::path::Path,
    /// The bot's working directory, for a relative `attach_file` path.
    pub(super) cwd: &'a std::path::Path,
    /// Bots to erase once the turn finalises, as Go's `state.removals`.
    pub(super) removals: &'a mut Vec<String>,
    /// Whether this turn can start a group, i.e. not an introduction, handoff or checkpoint.
    pub(super) group_allowed: bool,
    /// Set when a setup change should continue the bot's turn once it ends.
    pub(super) reload: &'a mut bool,
    /// The cards this call posted, which count as the bot having spoken.
    pub(super) posted: &'a mut usize,
}

impl Manage<'_> {
    /// Runs one management or output tool call, answering Go's JSON, receipt or
    /// its error text.
    pub(super) fn execute(&mut self, call_id: &str, name: &str, args: &RawValue) -> Result<String> {
        match name {
            schema::UPDATE_AGENT => team::agent(self, "update", args),
            schema::CREATE_AGENT => team::agent(self, "create", args),
            schema::DELETE_AGENT => team::agent(self, "delete", args),
            schema::CREATE_GROUP_CHAT => self.create_group(args),
            schema::UPDATE_GROUP_CHAT => group::update(self, args),
            schema::ORGANIZE_CHATS => section::execute(self, args),
            schema::MANAGE_INTEGRATIONS => integrations::execute(self, args),
            schema::INSTALL_PLUGIN => plugin::execute(self, call_id, args),
            schema::SELECT_MODEL => team::select(self, args),
            schema::SHOW_HTML => html::execute(self, call_id, args),
            schema::ATTACH_FILE => super::output::execute(self, call_id, args),
            _ => Err("unsupported management tool".into()),
        }
    }

    fn create_group(&mut self, args: &RawValue) -> Result<String> {
        if !self.group_allowed {
            return Err("creating a group requires an active bot turn".into());
        }
        group::create(self, args)
    }
}

/// Go's `roleTitle`: capitalises each word, leaving small joining words and
/// words with their own capitals (iOS) alone.
pub(super) fn role_title(role: &str) -> String {
    const SMALL: [&str; 12] = [
        "a", "an", "and", "at", "by", "for", "in", "of", "on", "or", "the", "to",
    ];
    let mut words: Vec<String> = role.split_whitespace().map(str::to_owned).collect();
    for (index, word) in words.iter_mut().enumerate() {
        if index > 0 && SMALL.contains(&word.as_str()) {
            continue;
        }
        let Some(first) = word.chars().next() else {
            continue;
        };
        let rest = &word[first.len_utf8()..];
        if first.is_lowercase() && !rest.chars().any(char::is_uppercase) {
            *word = format!("{}{rest}", first.to_uppercase());
        }
    }
    words.join(" ")
}
