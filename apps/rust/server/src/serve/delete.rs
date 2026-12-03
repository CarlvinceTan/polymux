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

pub(crate) fn reply(
    state: State,
    turns: &Turns,
    data: &Path,
    wake: &mpsc::Sender<()>,
    target: Target,
) -> Response<Body> {
    let result = match &target {
        Target::Group(id) => delete_group(state.clone(), turns, id),
        Target::Agent(id) => delete_agent(state.clone(), turns, id),
    };
    match result {
        Ok(()) => {
            settle(&state, data, wake);
            response(
                StatusCode::OK,
                "application/json",
                full("{\"deleted\":true}\n"),
            )
        }
        Err(Status::Gone) => fail(StatusCode::NOT_FOUND, "not_found", "Agent not found."),
        Err(Status::NotGroup) => fail(
            StatusCode::CONFLICT,
            "not_group",
            "Delete this bot from its profile instead.",
        ),
        Err(Status::Failed) => server_error(),
    }
}

enum Status {
    Gone,
    NotGroup,
    Failed,
}

fn delete_group(state: State, turns: &Turns, id: &str) -> Result<(), Status> {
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
    match state.lock().unwrap().delete_group(id) {
        Ok(()) => Ok(()),
        Err(DeleteError::NotFound) => Err(Status::Gone),
        Err(DeleteError::NotGroup) => Err(Status::NotGroup),
        Err(_) => Err(Status::Failed),
    }
}

fn delete_agent(state: State, turns: &Turns, id: &str) -> Result<(), Status> {
    // Octet workers hold no state between turns: killing the live ones is the whole halt.
    let threads = state
        .lock()
        .unwrap()
        .agent_threads(id)
        .map_err(|_| Status::Failed)?;
    for thread in threads {
        turns.halt(&thread);
    }
    state
        .lock()
        .unwrap()
        .delete_agent(id)
        .map_err(|_| Status::Failed)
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
