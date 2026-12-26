use crate::{Body, State, fail, full, response};
use http_body_util::{BodyExt, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming};
use polymux_store::DirectAdmission;
use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Send {
    pub(crate) id: String,
    pub(crate) text: String,
    #[serde(rename = "attachmentIDs")]
    pub(crate) attachments: Option<Vec<String>>,
    #[serde(rename = "replyToID")]
    pub(crate) reply_to: Option<String>,
    pub(crate) reply_part: Option<i64>,
    pub(crate) mentions: Option<Vec<String>>,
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
    dynamic: bool,
    draining: bool,
) -> Response<Body> {
    let id = self::target(&req);
    if id.as_deref() != Some(target) {
        return missing();
    }
    let thread_info = match state.lock().unwrap().thread(target) {
        Ok(Some(info)) => info,
        Ok(None) => return missing(),
        Err(_) => return server_error(),
    };
    let is_group = thread_info.is_group();
    if !is_group && !thread_info.is_direct_or_task() {
        return missing();
    }
    if is_group && !dynamic {
        return missing();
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
    accept(state, target, request, device, clients, shutdown, draining, None)
}

/// Admits a message to a direct or group chat, as the app sends it; `origin` is the channel and handle it came in
/// through.
#[allow(clippy::too_many_arguments)]
pub(crate) fn accept(
    state: State,
    target: &str,
    request: Send,
    device: Option<&str>,
    clients: &crate::client::Clients,
    shutdown: Option<&tokio::sync::watch::Receiver<bool>>,
    draining: bool,
    origin: Option<polymux_store::Origin<'_>>,
) -> Response<Body> {
    let thread_info = match state.lock().unwrap().thread(target) {
        Ok(Some(info)) => info,
        Ok(None) => return missing(),
        Err(_) => return server_error(),
    };
    let is_group = thread_info.is_group();
    if request.id.is_empty()
        || request.id.len() > 128
        || request.id.contains(':')
        || request.text.len() > 256_000
        || request.attachments.as_ref().is_some_and(|a| a.len() > 20)
        || request.mentions.as_ref().is_some_and(|m| m.len() > 16)
        || request.text.trim().is_empty() && request.attachments.as_ref().is_none_or(Vec::is_empty)
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_message",
            "Enter a message or add an attachment.",
        );
    }
    if (!is_group
            && request
                .mentions
                .as_ref()
                .is_some_and(|items| !items.is_empty()))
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
    let reply = (request.reply_to.as_deref(), request.reply_part);
    // Check replay before group-target validation, matching Go's server.send.
    if let Ok(Some(replayed)) = store.check_replay(
        target,
        &request.id,
        &request.text,
        request.attachments.as_deref(),
        reply,
        request.mentions.as_deref(),
    ) {
        return match replayed {
            DirectAdmission::Replayed(body) => response(
                StatusCode::OK,
                "application/json",
                full(format!("{body}\n")),
            ),
            DirectAdmission::Conflict => fail(
                StatusCode::CONFLICT,
                "identity",
                "This message ID was already used with different content.",
            ),
            _ => server_error(),
        };
    }
    let (targets, routing) = if is_group {
        let Some(current) = (match store.thread(target) {
            Ok(info) => info,
            Err(_) => return server_error(),
        }) else {
            return missing();
        };
        let explicit = request.mentions.as_deref().unwrap_or(&[]);
        for mention in explicit {
            if !current.agent_ids().iter().any(|id| id == mention) {
                return fail(
                    StatusCode::BAD_REQUEST,
                    "membership",
                    "A selected mention is no longer a member. Remove or reselect it before sending.",
                );
            }
        }
        let members = match store.member_cards(target) {
            Ok(members) => members,
            Err(_) => return server_error(),
        };
        let targets = crate::serve::group::group_targets(&request.text, &members, explicit, true);
        if targets.is_empty() {
            return fail(
                StatusCode::BAD_REQUEST,
                "ambiguous_mention",
                "Choose a member from the mention picker; this name is not unique.",
            );
        }
        let routing = crate::serve::group::routing(&request.text, &members, explicit);
        (targets, routing)
    } else {
        (vec![thread_info.agent_id().to_owned()], "mentions")
    };
    let result = store.admit(
        target,
        &request.id,
        &request.text,
        request.attachments.as_deref(),
        device,
        // Go queues only while it is not running (a drain, `QueueOnly: admission.snapshot().State != "running"`);
        // a message sent while the bot works is a steer that its run releases when it ends. The prompt-receipt
        // test mode keeps queueing: a released run may not start before the stopped turn's receipt is
        // settled, which the receipt's own Stop handler does only once nothing else runs.
        draining || std::env::var("POLYMUX_TEST_PROMPT_RECEIPT").as_deref() == Ok("1"),
        reply,
        (&targets, routing, request.mentions.as_deref()),
        origin,
    );
    if matches!(&result, Ok(DirectAdmission::Accepted(_)))
        && let Some(device) = device
    {
        clients.touch(device);
    }
    if matches!(&result, Ok(DirectAdmission::Accepted(_))) {
        // The user may have just topped up a spent provider, so waiting turns check now.
        crate::octet::fallback::health().recheck(tokio::time::Instant::now());
    }
    if matches!(
        &result,
        Ok(DirectAdmission::Accepted(_) | DirectAdmission::Replayed(_))
    ) {
        // A message instead of an answer settles any question still waiting in this chat.
        if let Err(error) = store.dismiss_choices(target) {
            eprintln!("Octet fixture dismiss questions failed: {error}");
        }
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
        Ok(DirectAdmission::Attachment) => {
            return fail(StatusCode::BAD_REQUEST, "attachment", "Attachment not found.");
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
