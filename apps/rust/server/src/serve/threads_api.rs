use super::Http;
use super::body::{self, Element, nul};
use super::provider::native_denial;
use crate::{Body, State, fail, read};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use polymux_store::{ChoiceError, Credential, ThreadError};
use serde::Deserialize;

// The thread write routes: creating a group chat, renaming or pinning one,
// editing a task thread, answering question/credential cards, and voice tasks.
pub(crate) enum Target {
    Create,
    Update(String),
    Task(String),
    Answer(String, String),
    Credential(String, String),
    Voice(String),
}

pub(crate) fn parse(method: &Method, path: &str) -> Option<Target> {
    let parts: Vec<_> = path.split('/').collect();
    Some(match parts.as_slice() {
        ["", "threads"] if *method == Method::POST => Target::Create,
        ["", "threads", id, "task"] if *method == Method::PATCH => Target::Task(decode(id)),
        ["", "threads", id, "voice"] if *method == Method::POST => Target::Voice(decode(id)),
        ["", "threads", id] if *method == Method::PATCH => Target::Update(decode(id)),
        ["", "threads", id, "messages", message, "answer"] if *method == Method::POST => {
            Target::Answer(decode(id), decode(message))
        }
        ["", "threads", id, "messages", message, "credential"] if *method == Method::POST => {
            Target::Credential(decode(id), decode(message))
        }
        _ => return None,
    })
}

pub(crate) async fn reply(
    http: &Http,
    device: &str,
    target: Target,
    request: Request<Incoming>,
) -> Response<Body> {
    match target {
        Target::Create => create(&http.state, request).await,
        Target::Update(id) => update(&http.state, &id, request).await,
        Target::Task(id) => task(&http.state, &id, request).await,
        Target::Answer(id, message) => answer(http, &id, &message, request).await,
        Target::Credential(id, message) => credential(http, &id, &message, request).await,
        Target::Voice(id) => match http.dynamic {
            // A live roster runs a real private consultation.
            true => super::voice::handle(http, device, &id, request).await,
            false => voice(http, device, &id, request).await,
        },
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
    http: &Http,
    thread_id: &str,
    message: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    let state = &http.state;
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
    // A card asking to link a handle as the owner's is answered only here, in the app, never by a page or a code.
    let linking = message.starts_with(polymux_store::LINK_CARD);
    if linking && let Some(denial) = native_denial(&request) {
        return denial;
    }
    let input = match body::object::<ChoiceAnswer>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    if linking {
        return super::channel_api::decide_link(state, &http.plugins, thread_id, message, &input.option_id);
    }
    let answered = state.lock().unwrap().answer_choice(
        thread_id,
        message,
        &input.option_id,
        input.text.as_deref(),
    );
    match answered {
        Ok(card) => {
            if let Some(rest) = card.id.strip_prefix("install_plugin:")
                && input.option_id == "_install"
            {
                let name = rest.split(':').next().unwrap_or_default();
                let maker = card
                    .agent_id
                    .as_deref()
                    .and_then(|id| state.lock().unwrap().profile(id).ok().flatten())
                    .map(|profile| profile.agent.name().to_owned())
                    .unwrap_or_else(|| "a bot".to_owned());
                let adopted = super::plugins_api::adopt(
                    state,
                    &http.data.join("plugins"),
                    &http.plugins,
                    name,
                    thread_id,
                    &maker,
                )
                .await;
                if adopted.is_err() {
                    return fail(
                        StatusCode::CONFLICT,
                        "plugin",
                        "This plugin can't be installed.",
                    );
                }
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

// credential mirrors Go's Server.answerCredential (POST /threads/{id}/messages/{messageID}/credential).
async fn credential(
    http: &Http,
    thread_id: &str,
    message: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    if let Some(denial) = native_denial(&request) {
        return denial;
    }
    match http.state.lock().unwrap().thread(thread_id) {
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
    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CredentialAnswer {
        #[serde(default)]
        value: Option<String>,
        #[serde(default, deserialize_with = "nul")]
        skip: bool,
    }
    let answer = match body::object::<CredentialAnswer>(request).await {
        Ok(answer) => answer,
        Err(reply) => return reply,
    };
    if answer.skip && answer.value.as_deref().is_some_and(|v| !v.is_empty()) {
        return fail(
            StatusCode::BAD_REQUEST,
            "credential",
            "Enter a credential or skip this request.",
        );
    }
    answer_credential(
        &http.state,
        &http.secrets,
        thread_id,
        message,
        answer.value.as_deref().unwrap_or(""),
        answer.skip,
    )
}

pub(crate) fn answer_credential(
    state: &State,
    secrets: &std::sync::Mutex<polymux_store::CredentialStore>,
    thread_id: &str,
    message: &str,
    value: &str,
    skip: bool,
) -> Response<Body> {
    // Serialize answers through the store, always before secrets as in the proxy.
    let mut store = state.lock().unwrap();
    let Some(card) = store.credential_card(thread_id, message) else {
        return fail(
            StatusCode::CONFLICT,
            "credential",
            "This credential request is unavailable.",
        );
    };
    let Some(req) = card
        .parts
        .as_deref()
        .and_then(<[_]>::first)
        .and_then(|part| part.credential.as_ref())
    else {
        return server_error();
    };
    if req.status != "pending" {
        drop(store);
        return match polymux_settings::to_json(&card) {
            Some(json) => read::json_reply(json),
            None => server_error(),
        };
    }
    let agent_id = card.agent_id.as_deref().unwrap_or_default();
    let member = store.is_member(agent_id, thread_id).unwrap_or(false);
    if !member {
        return fail(
            StatusCode::CONFLICT,
            "credential",
            "This bot is no longer available.",
        );
    }
    let kind = if req.kind.is_empty() {
        "api"
    } else {
        &req.kind
    };
    if !skip {
        if value.trim().is_empty()
            || value.len() > 16_384
            || value.contains('\0')
            || (kind != "ssh" && value.contains(['\r', '\n']))
        {
            return fail(
                StatusCode::BAD_REQUEST,
                "credential",
                "Enter a credential or skip this request.",
            );
        }
        if kind == "ssh" && !valid_ssh_private_key(value) {
            return fail(
                StatusCode::BAD_REQUEST,
                "credential",
                "Paste an SSH private key in OpenSSH or PEM format.",
            );
        }
    }
    let record = Credential {
        name: req.name.clone(),
        kind: kind.to_owned(),
        origin: req.origin.clone(),
        origins: req.origins.clone().unwrap_or_default(),
        header: req.header.clone(),
        scheme: req.scheme.clone(),
        expires_at: req.expires_at.unwrap_or(0),
        ephemeral: req.ephemeral.unwrap_or(false),
        value: value.to_owned(),
    };
    let sealed = if !skip && !record.ephemeral {
        match secrets.lock().unwrap().seal(agent_id, &record) {
            Ok(sealed) => sealed,
            Err(_) => {
                return fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "credential",
                    "Could not save the credential.",
                );
            }
        }
    } else {
        Vec::new()
    };
    let Ok(saved) = store.complete_credential(thread_id, &card.id, skip, &sealed) else {
        return server_error();
    };
    if !skip
        && record.ephemeral
        && secrets
            .lock()
            .unwrap()
            .save(&store, agent_id, record)
            .is_err()
    {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "credential",
            "Could not save the credential.",
        );
    }
    drop(store);
    match polymux_settings::to_json(&saved) {
        Some(json) => read::json_reply(json),
        None => server_error(),
    }
}

// voice mirrors Go's Server.voice (POST /threads/{id}/voice) where no worker is
// configured: Go's ephemeral consultation cannot open a session, so the task
// fails without ever being retryable.
async fn voice(
    http: &Http,
    device: &str,
    thread_id: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    let thread = match http.state.lock().unwrap().thread(thread_id) {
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
    if !thread.is_direct_or_task() {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Speech conversations are only available in direct chats.",
        );
    }
    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct VoiceRequest {
        #[serde(default, deserialize_with = "nul")]
        id: String,
        #[serde(default, deserialize_with = "nul")]
        text: String,
    }
    let input = match body::object::<VoiceRequest>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    if input.id.is_empty()
        || input.id.len() > 128
        || input.text.trim().is_empty()
        || input.text.len() > 65_536
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Voice tasks require a bounded identity and text.",
        );
    }
    http.clients.touch(device);
    {
        let mut seen = http.voice_seen.lock().unwrap();
        if *http.admission.borrow() || seen.contains(&input.id) || seen.len() >= 4096 {
            return fail(
                StatusCode::CONFLICT,
                "voice_unavailable",
                "This voice task was already submitted, or the private voice channel is full. Tasks are never automatically replayed.",
            );
        }
        seen.insert(input.id);
    }
    // Live private consultation waits on the ephemeral multi-tool actor slice;
    // return Go's consultation failure so callers never auto-retry.
    fail(
        StatusCode::BAD_GATEWAY,
        "voice_task",
        "The private consultation failed; its outcome may be uncertain. Do not retry automatically.",
    )
}

// valid_ssh_private_key mirrors ssh.ParseRawPrivateKey acceptance (including passphrase-locked keys).
fn valid_ssh_private_key(input: &str) -> bool {
    let Some(start) = input.find("-----BEGIN ") else {
        return false;
    };
    let rest = &input[start + 11..];
    let Some(head_end) = rest.find("-----") else {
        return false;
    };
    let label = &rest[..head_end];
    let end_marker = format!("-----END {label}-----");
    let after_head = &rest[head_end + 5..];
    let Some(body_end) = after_head.find(&end_marker) else {
        return false;
    };
    let raw_body = &after_head[..body_end];
    let mut b64 = String::new();
    let mut in_headers = true;
    for line in raw_body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_headers = false;
            continue;
        }
        if in_headers && trimmed.contains(':') {
            continue;
        }
        in_headers = false;
        b64.push_str(trimmed);
    }
    let Ok(bytes) = STANDARD.decode(&b64) else {
        return false;
    };
    match label {
        "OPENSSH PRIVATE KEY" => valid_openssh_key(&bytes),
        "RSA PRIVATE KEY"
        | "EC PRIVATE KEY"
        | "PRIVATE KEY"
        | "DSA PRIVATE KEY"
        | "ENCRYPTED PRIVATE KEY" => valid_der_sequence(&bytes),
        _ => false,
    }
}

fn read_ssh_str<'a>(buf: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (len_bytes, rest) = buf.split_at_checked(4)?;
    let len = u32::from_be_bytes(len_bytes.try_into().unwrap()) as usize;
    let (val, rest) = rest.split_at_checked(len)?;
    *buf = rest;
    Some(val)
}

fn valid_openssh_key(data: &[u8]) -> bool {
    const MAGIC: &[u8] = b"openssh-key-v1\0";
    let Some(mut cur) = data.strip_prefix(MAGIC) else {
        return false;
    };
    let Some(cipher) = read_ssh_str(&mut cur) else {
        return false;
    };
    let Some(_kdf) = read_ssh_str(&mut cur) else {
        return false;
    };
    let Some(_kdf_opts) = read_ssh_str(&mut cur) else {
        return false;
    };
    let Some((num_bytes, rest)) = cur.split_at_checked(4) else {
        return false;
    };
    cur = rest;
    if u32::from_be_bytes(num_bytes.try_into().unwrap()) != 1 {
        return false;
    }
    if read_ssh_str(&mut cur).is_none() {
        return false;
    }
    let Some(priv_blob) = read_ssh_str(&mut cur) else {
        return false;
    };
    if cipher != b"none" {
        return !priv_blob.is_empty();
    }
    priv_blob.len() >= 8 && priv_blob[0..4] == priv_blob[4..8]
}

fn valid_der_sequence(data: &[u8]) -> bool {
    if data.len() < 4 || data[0] != 0x30 {
        return false;
    }
    let (len, hdr) = if data[1] & 0x80 == 0 {
        (data[1] as usize, 2usize)
    } else {
        let count = (data[1] & 0x7f) as usize;
        if count == 0 || count > 4 || data.len() < 2 + count {
            return false;
        }
        let mut len = 0usize;
        for &b in &data[2..2 + count] {
            len = (len << 8) | (b as usize);
        }
        (len, 2 + count)
    };
    hdr + len == data.len()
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
