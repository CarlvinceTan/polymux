use super::body::{self, Element, nul};
use crate::{Body, State, fail, read};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use polymux_store::{ChoiceError, ThreadError};
use serde::Deserialize;

// The thread write routes: creating a group chat, renaming or pinning one,
// editing a task thread, and answering a question card. Go starts a group
// worker after creation; this serve runs no workers, so a new group only
// answers reads for now.
pub(crate) enum Target {
    Create,
    Update(String),
    Task(String),
    Answer(String, String),
}

pub(crate) fn parse(method: &Method, path: &str) -> Option<Target> {
    let parts: Vec<_> = path.split('/').collect();
    Some(match parts.as_slice() {
        ["", "threads"] if *method == Method::POST => Target::Create,
        ["", "threads", id, "task"] if *method == Method::PATCH => Target::Task(decode(id)),
        ["", "threads", id] if *method == Method::PATCH => Target::Update(decode(id)),
        ["", "threads", id, "messages", message, "answer"] if *method == Method::POST => {
            Target::Answer(decode(id), decode(message))
        }
        _ => return None,
    })
}

pub(crate) async fn reply(
    state: &State,
    target: Target,
    request: Request<Incoming>,
) -> Response<Body> {
    match target {
        Target::Create => create(state, request).await,
        Target::Update(id) => update(state, &id, request).await,
        Target::Task(id) => task(state, &id, request).await,
        Target::Answer(id, message) => answer(state, &id, &message, request).await,
    }
}

// contract.ChoiceAnswer: text is a pointer, so null clears it.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChoiceAnswer {
    #[serde(rename = "optionID", default, deserialize_with = "nul")]
    option_id: String,
    #[serde(default)]
    text: Option<String>,
}

// contract.CreateThreadRequest: agentIDs is required by the member check, and
// a null list element decodes to "".
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateThread {
    #[serde(default)]
    title: Option<String>,
    #[serde(default, rename = "sectionID")]
    section_id: Option<String>,
    #[serde(default, rename = "agentIDs")]
    agents: Option<Vec<Element<String>>>,
}

// contract.UpdateThreadRequest: every field is a pointer.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateThread {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    pinned: Option<bool>,
    #[serde(default)]
    pin_order: Option<f64>,
    #[serde(default, rename = "agentIDs")]
    agents: Option<Vec<Element<String>>>,
}

// contract.UpdateTaskRequest.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskUpdate {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    pinned: Option<bool>,
}

async fn create(state: &State, request: Request<Incoming>) -> Response<Body> {
    let input = match body::object::<CreateThread>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    if let Some(title) = &input.title
        && title.trim().len() > 128
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_title",
            "Keep the chat name within 128 characters.",
        );
    }
    let agents: Vec<String> = input
        .agents
        .unwrap_or_default()
        .into_iter()
        .map(|item| item.0)
        .collect();
    // Go's newGroup refuses members with no actor; every stored definition
    // gets one at startup, so the definition table answers for the map.
    if let Some(reply) = unknown_members(state, &agents) {
        return reply;
    }
    let created = state.lock().unwrap().create_thread(
        &polymux_store::new_id(),
        &agents,
        input.title.as_deref(),
        input.section_id.as_deref(),
    );
    match created {
        Ok(thread) => match polymux_settings::to_json(&thread) {
            Some(json) => {
                let mut reply = read::json_reply(json);
                *reply.status_mut() = StatusCode::CREATED;
                reply
            }
            None => server_error(),
        },
        Err(ThreadError::Section) => fail(
            StatusCode::NOT_FOUND,
            "section_not_found",
            "The section could not be found.",
        ),
        Err(ThreadError::Members) => fail(
            StatusCode::BAD_REQUEST,
            "invalid_members",
            "Choose between two and sixteen different agents.",
        ),
        Err(_) => server_error(),
    }
}

async fn update(state: &State, id: &str, request: Request<Incoming>) -> Response<Body> {
    let input = match body::object::<UpdateThread>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let mut title = input.title;
    if let Some(raw) = &title {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_title",
                "Enter a chat name within 128 characters.",
            );
        }
        title = Some(trimmed.to_owned());
    } else if input.pinned.is_none() && input.pin_order.is_none() && input.agents.is_none() {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Choose a chat field to update.",
        );
    }
    let found = match state.lock().unwrap().thread(id) {
        Ok(Some(thread)) => thread,
        Ok(None) => {
            return fail(
                StatusCode::NOT_FOUND,
                "not_found",
                "Conversation not found.",
            );
        }
        Err(_) => return server_error(),
    };
    let agents: Option<Vec<String>> = input
        .agents
        .map(|list| list.into_iter().map(|item| item.0).collect());
    if let Some(agents) = &agents {
        // Go keeps a live group actor per non-main thread; members belong to
        // those chats only.
        if found.is_main() {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_members",
                "Members can only be changed in a group chat.",
            );
        }
        if let Some(reply) = unknown_members(state, agents) {
            return reply;
        }
    }
    let updated = state.lock().unwrap().update_thread(
        id,
        title.as_deref(),
        input.pinned,
        input.pin_order,
        agents.as_deref(),
    );
    match updated {
        Err(ThreadError::PinLimit) => fail(
            StatusCode::CONFLICT,
            "pin_limit",
            "Unpin a chat before pinning another. You can pin up to twelve chats.",
        ),
        Err(ThreadError::PinOrder) => fail(
            StatusCode::BAD_REQUEST,
            "invalid_pin_order",
            "Choose a nonnegative order for a pinned chat.",
        ),
        Err(ThreadError::Members) => fail(
            StatusCode::BAD_REQUEST,
            "invalid_members",
            "Choose between one and sixteen different agents.",
        ),
        Err(_) => server_error(),
        Ok(()) => match state.lock().unwrap().thread(id) {
            Ok(Some(thread)) => match polymux_settings::to_json(&thread) {
                Some(json) => read::json_reply(json),
                None => server_error(),
            },
            _ => server_error(),
        },
    }
}

async fn task(state: &State, id: &str, request: Request<Incoming>) -> Response<Body> {
    let input = match body::object::<TaskUpdate>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let updated = state
        .lock()
        .unwrap()
        .update_task(id, input.status.as_deref(), input.pinned);
    match updated {
        Ok(thread) => match polymux_settings::to_json(&thread) {
            Some(json) => read::json_reply(json),
            None => server_error(),
        },
        Err(ThreadError::Task) => fail(
            StatusCode::BAD_REQUEST,
            "invalid_task",
            "Choose open or done.",
        ),
        Err(ThreadError::NotFound) => fail(StatusCode::NOT_FOUND, "not_found", "Task not found."),
        Err(_) => server_error(),
    }
}

// answer closes a question card. Go then asks the plugin host to adopt a
// plugin install; this serve has no plugin host, so an install choice always
// fails confirmation exactly as it does on a machine without that plugin.
async fn answer(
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
    let input = match body::object::<ChoiceAnswer>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let answered = state.lock().unwrap().answer_choice(
        thread_id,
        message,
        &input.option_id,
        input.text.as_deref(),
    );
    match answered {
        Ok(card) => {
            if card.id.starts_with("install_plugin:") && input.option_id == "_install" {
                return fail(
                    StatusCode::CONFLICT,
                    "plugin",
                    "This plugin can't be installed.",
                );
            }
            match polymux_settings::to_json(&card) {
                Some(json) => read::json_reply(json),
                None => server_error(),
            }
        }
        Err(ChoiceError::Choice) => fail(
            StatusCode::CONFLICT,
            "choice",
            "This question is unavailable or has already been answered.",
        ),
        Err(_) => server_error(),
    }
}

// unknown_members answers Go's actor lookup: a member without a stored
// definition has no worker to join the chat.
fn unknown_members(state: &State, agents: &[String]) -> Option<Response<Body>> {
    let store = state.lock().unwrap();
    agents
        .iter()
        .find_map(|agent| match store.definition_data(agent) {
            Ok(Some(_)) => None,
            Ok(None) => Some(fail(
                StatusCode::BAD_REQUEST,
                "invalid_members",
                "Choose existing agents for this chat.",
            )),
            Err(_) => Some(server_error()),
        })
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
