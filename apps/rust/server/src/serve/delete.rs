use crate::{Body, State, fail, full, response, stop::Turns, sweep};
use hyper::{Method, Response, StatusCode};
use polymux_store::DeleteError;
use std::path::Path;
use tokio::sync::mpsc;

/// A deletion the local server owns: one group chat, or one bot and everything it touched.
pub(crate) enum Target {
    Group(String),
    Agent(String),
}

pub(crate) fn parse(method: &Method, path: &str) -> Option<Target> {
    if *method != Method::DELETE {
        return None;
    }
    let ["", kind, id] = path.split('/').collect::<Vec<_>>()[..] else {
        return None;
    };
    let id = percent_encoding::percent_decode_str(id)
        .decode_utf8()
        .ok()?;
    match kind {
        "threads" => Some(Target::Group(id.into_owned())),
        "agents" => Some(Target::Agent(id.into_owned())),
        _ => None,
    }
}

pub(crate) async fn reply(
    state: State,
    turns: &Turns,
    data: &Path,
    wake: &mpsc::Sender<()>,
    voices: &super::voice::Voices,
    target: Target,
) -> Response<Body> {
    let result = match &target {
        Target::Group(id) => erase_group(&state, turns, data, wake, id),
        Target::Agent(id) => {
            // Go stops a bot's private consultations before erasing it.
            super::voice::stop_agent(voices, id).await;
            erase_agent(&state, turns, data, wake, id)
        }
    };
    if result.is_ok() {
        // The deleted bot's or group's sessions end with their MCP connections.
        match &target {
            Target::Group(id) => crate::octet::close_deleted(None, Some(id)).await,
            Target::Agent(id) => crate::octet::close_deleted(Some(id), None).await,
        }
    }
    match result {
        Ok(()) => response(
            StatusCode::OK,
            "application/json",
            full("{\"deleted\":true}\n"),
        ),
        Err(status) => refused(status),
    }
}

pub(crate) enum Status {
    Gone,
    NotGroup,
    Failed,
}

/// The answer to a deletion this server refused.
pub(crate) fn refused(status: Status) -> Response<Body> {
    match status {
        Status::Gone => fail(StatusCode::NOT_FOUND, "not_found", "Agent not found."),
        Status::NotGroup => fail(
            StatusCode::CONFLICT,
            "not_group",
            "Delete this bot from its profile instead.",
        ),
        Status::Failed => server_error(),
    }
}

/// Stops a group chat's runs, forgets it, and finishes its file cleanups.
pub(crate) fn erase_group(
    state: &State,
    turns: &Turns,
    data: &Path,
    wake: &mpsc::Sender<()>,
    id: &str,
) -> Result<(), Status> {
    {
        let store = state.lock().unwrap();
        if !store.has_thread(id).map_err(|_| Status::Failed)? {
            return Err(Status::Gone);
        }
        if store.has_direct_thread(id).map_err(|_| Status::Failed)? {
            return Err(Status::NotGroup);
        }
    }
    turns.halt(id);
    // A group's checkouts are its members' own; read them before the group goes.
    let workspaces: Vec<(String, String)> = {
        let store = state.lock().unwrap();
        store
            .thread_agents(id)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|agent| {
                let workspace = store.stored_definition(&agent).ok().flatten()?.workspace;
                (!workspace.is_empty()).then_some((agent, workspace))
            })
            .collect()
    };
    let result = state.lock().unwrap().delete_group(id);
    match result {
        Ok(()) => {
            crate::octet::worktree::blocking(|| {
                for (agent, workspace) in &workspaces {
                    let _ = crate::octet::worktree::remove(data, workspace, agent, id);
                }
            });
            settle(state, data, wake);
            Ok(())
        }
        Err(DeleteError::NotFound) => Err(Status::Gone),
        Err(DeleteError::NotGroup) => Err(Status::NotGroup),
        Err(_) => Err(Status::Failed),
    }
}

/// Forgets a bot and everything it touched, then finishes the file cleanups.
pub(crate) fn erase_agent(
    state: &State,
    turns: &Turns,
    data: &Path,
    wake: &mpsc::Sender<()>,
    id: &str,
) -> Result<(), Status> {
    // Octet workers hold no state between turns: killing the live turns is the whole halt.
    let threads = state
        .lock()
        .unwrap()
        .agent_threads(id)
        .map_err(|_| Status::Failed)?;
    for thread in threads {
        turns.halt(&thread);
    }
    let (workspace, groups) = {
        let store = state.lock().unwrap();
        (
            store
                .stored_definition(id)
                .ok()
                .flatten()
                .map(|definition| definition.workspace)
                .unwrap_or_default(),
            store.agent_threads(id).unwrap_or_default(),
        )
    };
    let result = state.lock().unwrap().delete_agent(id);
    match result {
        Ok(()) => {
            let emptied: Vec<String> = {
                let store = state.lock().unwrap();
                groups
                    .into_iter()
                    .filter(|group| group != id && !store.has_thread(group).unwrap_or(true))
                    .collect()
            };
            crate::octet::worktree::blocking(|| {
                crate::octet::worktree::retire_agent(data, &workspace, id, &emptied);
            });
            // The bot's durable memory goes with it, as Go's memory.Delete does.
            let _ = crate::octet::shared_memory(&data.join("memory"))
                .lock()
                .unwrap()
                .delete(id);
            settle(state, data, wake);
            Ok(())
        }
        Err(_) => Err(Status::Failed),
    }
}

// Try the cleanups this deletion just committed; leave any that fail to the sweeper.
fn settle(state: &State, data: &Path, wake: &mpsc::Sender<()>) {
    if sweep::sweep(state, data) {
        let _ = wake.try_send(());
    }
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}
