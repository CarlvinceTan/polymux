//! Go's `manage_triggers`: list or save a source binding for a watcher.
use super::{Core, emit, sha256_hex};
use crate::octet::Result;
use polymux_store::{Trigger, TriggerError};
use serde::Deserialize;
use serde_json::value::RawValue;

pub(super) fn execute(core: &mut Core<'_>, call_id: &str, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        action: String,
        id: String,
        source: String,
        prompt: String,
        enabled: Option<bool>,
    }
    let input: Input = serde_json::from_str(args.get())?;
    let owner = core.run.agent_id.clone();
    match input.action.as_str() {
        "list" => emit(&core.store.triggers(&owner)?),
        "save" => {
            let id = if input.id.is_empty() {
                format!(
                    "trigger:{}",
                    sha256_hex(&format!("{}:{}", core.run.id, call_id))
                )
            } else {
                input.id.clone()
            };
            let trigger = Trigger {
                id,
                agent_id: owner,
                source: input.source,
                prompt: input.prompt,
                enabled: input.enabled.unwrap_or(false),
            };
            core.store.save_trigger(&trigger).map_err(trigger_error)?;
            emit(&trigger)
        }
        _ => Err("invalid trigger event".into()),
    }
}

fn trigger_error(error: TriggerError) -> Box<dyn std::error::Error + Send + Sync> {
    match error {
        TriggerError::Invalid => "invalid trigger event".into(),
        TriggerError::Owned => "another bot owns a binding with that ID; choose a new one".into(),
        TriggerError::Failed => "trigger store failed".into(),
    }
}
