use super::body::{self, nul};
use crate::{Body, State, fail, read};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde::Deserialize;
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};
use tokio::sync::mpsc;

// The approval answer route. Go hands the chosen option to the runtime that
// is waiting on the card (Server.approvals); a pending card nobody waits on
// answers "no longer waiting", and settled cards replay their stored state.

/// Go's `Server.approvals`: the gate questions waiting for a person, by card id. Each waiter takes one answer.
static WAITING: LazyLock<Mutex<HashMap<String, mpsc::Sender<String>>>> =
    LazyLock::new(Mutex::default);

/// One gate question's place in the waiting map, until it is dropped.
pub(crate) struct Waiter {
    id: String,
    pub(crate) answer: mpsc::Receiver<String>,
}

impl Waiter {
    /// Starts waiting on a card, as Go's `approvals.Store`.
    pub(crate) fn new(id: &str) -> Self {
        let (send, answer) = mpsc::channel(1);
        WAITING.lock().unwrap().insert(id.to_owned(), send);
        Self {
            id: id.to_owned(),
            answer,
        }
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        WAITING.lock().unwrap().remove(&self.id);
    }
}
pub(crate) fn parse(method: &Method, path: &str) -> Option<(String, String)> {
    let parts: Vec<_> = path.split('/').collect();
    match parts.as_slice() {
        ["", "threads", id, "messages", message, "approval"] if *method == Method::POST => {
            Some((decode(id), decode(message)))
        }
        _ => None,
    }
}

// The route's own option wrapper: contract carries optionID everywhere.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApprovalAnswer {
    #[serde(rename = "optionID", default, deserialize_with = "nul")]
    option_id: String,
}

pub(crate) async fn reply(
    state: &State,
    thread_id: &str,
    message: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    match state.lock().unwrap().thread(thread_id) {
        Ok(Some(_)) => {}
        Ok(None) => {
            return fail(
                StatusCode::NOT_FOUND,
                "not_found",
                "Conversation not found.",
            );
        }
        Err(_) => return server_error(),
    }
    let input = match body::object::<ApprovalAnswer>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let Some(card) = state.lock().unwrap().approval_card(thread_id, message) else {
        return fail(
            StatusCode::CONFLICT,
            "approval",
            "This approval is unavailable or has already been answered.",
        );
    };
    let approval = card.parts.as_ref().unwrap()[0].approval.as_ref().unwrap();
    if approval.status != "pending" {
        return match polymux_settings::to_json(&card) {
            Some(json) => read::json_reply(json),
            None => server_error(),
        };
    }
    let offered = approval
        .options
        .as_ref()
        .is_some_and(|options| options.iter().any(|option| option.id == input.option_id));
    if !offered {
        return fail(
            StatusCode::BAD_REQUEST,
            "approval",
            "Pick one of the offered answers.",
        );
    }
    let sender = WAITING.lock().unwrap().get(message).cloned();
    let Some(sender) = sender else {
        return fail(
            StatusCode::CONFLICT,
            "approval",
            "This approval is no longer waiting.",
        );
    };
    match sender.try_send(input.option_id) {
        Ok(()) => match polymux_settings::to_json(&card) {
            Some(json) => read::json_reply(json),
            None => server_error(),
        },
        Err(mpsc::error::TrySendError::Full(_)) => fail(
            StatusCode::CONFLICT,
            "approval",
            "This approval has already been answered.",
        ),
        Err(mpsc::error::TrySendError::Closed(_)) => fail(
            StatusCode::CONFLICT,
            "approval",
            "This approval is no longer waiting.",
        ),
    }
}

/// Answers a pending card with one of its options, as a code sent from a linked channel handle does. Only an option a
/// handle may pick by code qualifies.
pub(crate) fn answer(state: &State, thread: &str, card: &str, option: &str) -> Result<(), &'static str> {
    let Some(found) = state.lock().unwrap().approval_card(thread, card) else {
        return Err("This approval is unavailable or has already been answered.");
    };
    let Some(approval) = found
        .parts
        .as_ref()
        .and_then(|parts| parts.first())
        .and_then(|part| part.approval.as_ref())
    else {
        return Err("This approval is unavailable or has already been answered.");
    };
    if approval.status != "pending" {
        return Err("This approval has already been answered.");
    }
    let remote = approval
        .options
        .iter()
        .flatten()
        .any(|offered| offered.id == option && super::channel_api::remote_option(&offered.outcome));
    if !remote {
        return Err("Answer this approval in the app.");
    }
    let sender = WAITING.lock().unwrap().get(card).cloned();
    let Some(sender) = sender else {
        return Err("This approval is no longer waiting.");
    };
    sender
        .try_send(option.to_owned())
        .map_err(|_| "This approval has already been answered.")
}

fn decode(id: &str) -> String {
    percent_encoding::percent_decode_str(id)
        .decode_utf8()
        .map(|id| id.into_owned())
        .unwrap_or_else(|_| id.to_owned())
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}
