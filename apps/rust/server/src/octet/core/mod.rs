//! The core tools a roster turn offers beyond chat: track_work, the memory
//! tools, manage_routines, manage_triggers, recall_history and manage_projects.
//! Behaviour mirrors `apps/server/internal/server`.
mod history;
mod memory;
mod projects;
mod routines;
mod schemas;
mod triggers;
mod work;

use super::{Result, Run, Store};
use serde_json::value::RawValue;

pub(super) use history::embed as history_embedding;
pub(super) use schemas::schemas as declared;

/// Whether a core tool of this name exists.
pub(super) fn handles(name: &str) -> bool {
    schemas::HANDLED.contains(&name)
}

/// One turn's core tool calls: the run they belong to, the journal they write
/// and the durable memory alongside it.
pub(super) struct Core<'a> {
    pub(super) store: &'a mut Store,
    pub(super) memory: &'a mut polymux_store::MemoryStore,
    pub(super) run: &'a Run,
    /// Work tool IDs to surface as a waiting-input turn when it finishes.
    pub(super) waits: &'a mut std::collections::HashSet<String>,
    /// The turn's message sequence, which bounds recall_history.
    pub(super) message_seq: i64,
    /// The user device's IANA zone, Go's `userZone`.
    pub(super) zone: String,
    pub(super) turns: &'a std::sync::Arc<crate::stop::Turns>,
    /// The query vector `recall_history` ranks against, fetched before the
    /// journal is locked because the endpoint is async.
    pub(super) embedding: Option<(Vec<f32>, String)>,
}

impl Core<'_> {
    pub(super) fn user_zone(&self) -> Option<String> {
        (!self.zone.is_empty()).then(|| self.zone.clone())
    }
}

impl Core<'_> {
    /// Runs one core tool call, answering Go's JSON result or its error text.
    pub(super) fn execute(&mut self, call_id: &str, name: &str, args: &RawValue) -> Result<String> {
        if self.run.trigger == "created" {
            return Err("no working turn".into());
        }
        match name {
            "track_work" => work::execute(self, call_id, args),
            "recall_memory" => memory::execute(self, "recall", args),
            "save_memory" => memory::execute(self, "save", args),
            "forget_memory" => memory::execute(self, "forget", args),
            "manage_routines" => routines::execute(self, call_id, args),
            "manage_triggers" => triggers::execute(self, call_id, args),
            "recall_history" => history::execute(self, args),
            "manage_projects" => projects::execute(self, args),
            _ => Err("unsupported core tool".into()),
        }
    }
}

pub(super) fn emit<T: serde::Serialize>(value: &T) -> Result<String> {
    polymux_settings::to_json(value).ok_or_else(|| "could not encode tool result".into())
}

pub(super) fn sha256_hex(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The turn's memory scope, Go's `memoryThread`: a task thread's memory
/// belongs to the bot that owns it.
pub(super) fn memory_scope(core: &Core<'_>) -> Result<String> {
    if core.run.conversation_id == core.run.agent_id {
        return Ok(core.run.conversation_id.clone());
    }
    if core
        .store
        .is_task(&core.run.conversation_id)
        .unwrap_or(false)
    {
        return Ok(core.run.agent_id.clone());
    }
    Ok(core.run.conversation_id.clone())
}
