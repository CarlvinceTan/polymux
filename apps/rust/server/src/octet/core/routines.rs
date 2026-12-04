//! Go's `manage_routines`: reminders, recurring schedules and content watches.
use super::{Core, emit, sha256_hex};
use crate::octet::Result;
use polymux_store::{RoutineInput, WatchInput, WriteError};
use serde::Deserialize;
use serde_json::{json, value::RawValue};

pub(super) fn execute(core: &mut Core<'_>, call_id: &str, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        action: String,
        id: String,
        prompt: String,
        at: String,
        interval_seconds: i64,
        timezone: Option<String>,
        crons: Option<Vec<String>>,
        watch: Option<Watch>,
    }
    #[derive(Default, Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct Watch {
        url: String,
        #[serde(rename = "jsonPointers")]
        pointers: Option<Vec<String>>,
    }
    let input: Input = serde_json::from_str(args.get())?;
    let owner = core.run.agent_id.clone();
    match input.action.as_str() {
        "list" => {
            let routines = core.store.routines_data(&owner)?;
            emit_rows(&routines)
        }
        "history" => {
            let runs = core.store.runs_data(&owner, &input.id)?;
            emit_rows(&runs)
        }
        "proactivity" => {
            let settings = core.store.proactivity_data(&owner)?.unwrap_or_else(|| {
                // Go answers the Go zero value's default interval when no row exists.
                r#"{"enabled":false,"intervalSeconds":14400}"#.to_owned()
            });
            let settings: serde_json::Value = serde_json::from_str(&settings)?;
            emit(
                &json!({"settings": settings, "pause": "pause proactivity", "resume": "resume proactivity"}),
            )
        }
        "cancel" => {
            let runs = core
                .store
                .cancel_routine_with_runs(&owner, &input.id)?
                .ok_or("routine not found")?;
            cancel_active(core, &runs);
            emit(&json!({"cancelled": true}))
        }
        "pause" | "resume" => {
            let enabled = input.action == "resume";
            let routine = core
                .store
                .patch_routine(&owner, &input.id, Some(enabled), None)
                .map_err(write_error)?;
            emit_json(&routine)
        }
        "watch_status" => {
            let status = core.store.watch_status(&owner, &input.id)?;
            emit(&status)
        }
        "activate" => {
            core.store
                .activate_routine(&owner, &input.id)
                .map_err(write_error)?;
            let routine = core
                .store
                .routine_data(&owner, &input.id)?
                .ok_or("routine not found")?;
            emit_json(&routine)
        }
        "propose" | "create" => {
            let timezone = match (&input.timezone, &input.watch) {
                (None, None) => core.user_zone(),
                _ => input.timezone.clone(),
            };
            let id = format!(
                "routine:{}",
                sha256_hex(&format!("{}:{}", core.run.id, call_id))
            );
            let status = if input.action == "create" {
                "active"
            } else {
                "pending"
            };
            let routine = core
                .store
                .create_routine(
                    &owner,
                    &id,
                    RoutineInput {
                        prompt: input.prompt,
                        at: input.at,
                        interval_seconds: input.interval_seconds,
                        timezone,
                        crons: input.crons.unwrap_or_default(),
                        watch: input.watch.map(|watch| WatchInput {
                            url: watch.url,
                            pointers: watch.pointers,
                        }),
                        status: Some(status.to_owned()),
                    },
                )
                .map_err(write_error)?;
            emit_json(&routine)
        }
        _ => Err("invalid routine action".into()),
    }
}

// cancel_active kills the workers of the routine's still-active runs.
fn cancel_active(core: &Core<'_>, runs: &[String]) {
    for run in runs {
        core.turns.halt_run(run);
    }
}

fn emit_rows(rows: &[String]) -> Result<String> {
    let values: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| serde_json::from_str(row).map_err(|_| "stored row is not JSON"))
        .collect::<std::result::Result<_, _>>()?;
    emit(&values)
}

fn emit_json(row: &str) -> Result<String> {
    Ok(row.to_owned())
}

fn write_error(error: WriteError) -> Box<dyn std::error::Error + Send + Sync> {
    match error {
        WriteError::Schedule => "invalid schedule".into(),
        WriteError::Failed => "routine store failed".into(),
    }
}
