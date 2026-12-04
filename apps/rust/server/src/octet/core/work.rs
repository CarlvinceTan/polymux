//! Go's `track_work`: list, save or remove one conversation's unfinished work.
use super::{Core, emit, sha256_hex};
use crate::octet::Result;
use polymux_store::{WorkError, WorkItem};
use serde::Deserialize;
use serde_json::{json, value::RawValue};

pub(super) fn execute(core: &mut Core<'_>, call_id: &str, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        action: String,
        id: String,
        text: String,
        state: String,
        waiting_for: String,
    }
    let input: Input = serde_json::from_str(args.get())?;
    let agent = core.run.agent_id.clone();
    let thread = core.run.conversation_id.clone();
    match input.action.as_str() {
        "list" => emit(&core.store.open_work(&agent, &thread)?),
        "remove" => {
            core.store.remove_work(&agent, &thread, &input.id)?;
            core.waits.remove(&input.id);
            emit(&json!({"removed": true}))
        }
        "save" => {
            let id = if input.id.is_empty() {
                format!(
                    "work:{}",
                    sha256_hex(&format!("{}:{}", core.run.id, call_id))
                )
            } else {
                input.id.clone()
            };
            let item = WorkItem {
                id,
                text: input.text,
                state: input.state,
                waiting_for: input.waiting_for,
            };
            core.store
                .save_work(&agent, &thread, &item)
                .map_err(work_error)?;
            if item.state == "parked" && item.waiting_for == "user" {
                core.waits.insert(item.id.clone());
            } else {
                core.waits.remove(&item.id);
            }
            emit(&item)
        }
        _ => Err("invalid open-work action".into()),
    }
}

fn work_error(error: WorkError) -> Box<dyn std::error::Error + Send + Sync> {
    match error {
        WorkError::Invalid => "invalid open-work item".into(),
        WorkError::Limit => "open-work limit reached; remove completed items first".into(),
        WorkError::Failed => "open-work store failed".into(),
    }
}
