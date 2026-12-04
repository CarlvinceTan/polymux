use crate::{Body, State, fail, full, response};
use http_body_util::{BodyExt, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming};
use polymux_store::DirectAdmission;
use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct Send {
    id: String,
    text: String,
    #[serde(rename = "attachmentIDs")]
    attachments: Option<Vec<String>>,
    #[serde(rename = "replyToID")]
    reply_to: Option<String>,
    reply_part: Option<i64>,
    mentions: Option<Vec<String>>,
}

pub(crate) fn matches(req: &Request<Incoming>) -> bool {
    req.method() == Method::POST && thread(req).is_some()
}

pub(crate) fn target(req: &Request<Incoming>) -> Option<std::borrow::Cow<'_, str>> {
    thread(req).and_then(|id| percent_encoding::percent_decode_str(id).decode_utf8().ok())
}

fn thread(req: &Request<Incoming>) -> Option<&str> {
    let ["", "threads", id, "messages"] = req.uri().path().split('/').collect::<Vec<_>>()[..]
    else {
        return None;
    };
    Some(id)
}

pub(crate) async fn post(
    state: State,
    target: &str,
    req: Request<Incoming>,
    device: Option<&str>,
    clients: &crate::client::Clients,
    shutdown: Option<&tokio::sync::watch::Receiver<bool>>,
) -> Response<Body> {
    let id = self::target(&req);
    if id.as_deref() != Some(target) {
        return missing();
    }
    match state.lock().unwrap().has_direct_thread(target) {
        Ok(true) => {}
        Ok(false) => return missing(),
        Err(_) => return server_error(),
    }
    let Ok(body) = Limited::new(req.into_body(), 1 << 20).collect().await else {
        return invalid("Invalid JSON request.");
    };
    let body = body.to_bytes();
    let mut decoder = serde_json::Deserializer::from_slice(&body);
    let Ok(request) = Option::<Send>::deserialize(&mut decoder) else {
        return invalid("Invalid JSON request.");
    };
    if decoder.end().is_err() {
        return invalid("Expected one JSON object.");
    }
    let request = request.unwrap_or_default();
    if request.id.is_empty()
        || request.id.len() > 128
        || request.id.contains(':')
        || request.text.len() > 256_000
        || request.text.trim().is_empty()
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_message",
            "Enter a message or add an attachment.",
        );
    }
    if request
        .attachments
        .as_ref()
        .is_some_and(|items| !items.is_empty())
        || request
            .mentions
            .as_ref()
            .is_some_and(|items| !items.is_empty())
        || request.text.trim().starts_with("confirm routine ")
        || ["pause proactivity", "resume proactivity"]
            .iter()
            .any(|cmd| request.text.trim().eq_ignore_ascii_case(cmd))
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "fixture_text_only",
            "The fixture accepts plain direct text only.",
        );
    }
    let mut store = state.lock().unwrap();
    if shutdown.is_some_and(|stop| *stop.borrow()) {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "closing",
            "The server is restarting. Try again shortly.",
        );
    }
    let result = store.admit_text(
        target,
        &request.id,
        &request.text,
        request.attachments.as_deref(),
        device,
        shutdown.is_some(),
        (request.reply_to.as_deref(), request.reply_part),
    );
    if matches!(&result, Ok(DirectAdmission::Accepted(_)))
        && let Some(device) = device
    {
        clients.touch(device);
    }
    let (status, body) = match result {
        Ok(DirectAdmission::Accepted(body)) => (StatusCode::ACCEPTED, body),
        Ok(DirectAdmission::Replayed(body)) => (StatusCode::OK, body),
        Ok(DirectAdmission::Conflict) => {
            return fail(
                StatusCode::CONFLICT,
                "identity",
                "This message ID was already used with different content.",
            );
        }
        Ok(DirectAdmission::Collision) => {
            return fail(
                StatusCode::CONFLICT,
                "message_conflict",
                "message id already used for different content",
            );
        }
        Ok(DirectAdmission::QueueFull) => {
            return fail(
                StatusCode::TOO_MANY_REQUESTS,
                "queue_full",
                "This conversation has too many queued messages.",
            );
        }
        Ok(DirectAdmission::ReplyTarget) => {
            return fail(
                StatusCode::BAD_REQUEST,
                "reply_target",
                "The selected message or part is not available in this conversation.",
            );
        }
        Err(error) => {
            eprintln!("Octet fixture admission failed: {error}");
            return server_error();
        }
    };
    response(status, "application/json", full(format!("{body}\n")))
}

fn invalid(message: &str) -> Response<Body> {
    fail(StatusCode::BAD_REQUEST, "invalid_request", message)
}

pub(crate) fn missing() -> Response<Body> {
    fail(
        StatusCode::NOT_FOUND,
        "not_found",
        "Conversation not found.",
    )
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}
