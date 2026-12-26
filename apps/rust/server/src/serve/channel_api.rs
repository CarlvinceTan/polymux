//! Channels: plugins that carry a chat to another network. The owner links a handle to a chat with a one-time code;
//! the plugin's restricted client posts what that handle sends and answers approvals with codes that work once, and
//! the bot's replies and approval questions go back out through the plugin's `/send`. The owner's own handle sends
//! ordinary messages into the chat; a guest's are untrusted quotes, answered in its own session with no tools.

use super::body;
use super::plugin_service::PluginHost;
use super::plugins_api;
use crate::{Body, State, fail, full, response};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use polymux_store::{ChannelError, Inbound, Message};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

/// How long a plugin has to take a send, and how often a failed send is tried.
const WAIT: Duration = Duration::from_secs(10);
const TRIES: u32 = 3;
/// Channel media is swept this often, oldest first, a batch at a time.
const SWEEP: Duration = Duration::from_secs(3600);
const BATCH: i64 = 200;
/// The scheduler calls trigger plugins this often.
const TRIGGER: Duration = Duration::from_secs(60);
/// The largest file a channel client may upload.
pub(crate) const MEDIA_LIMIT: usize = 100 << 20;
pub(crate) const RETENTION_DAYS: i64 = 30;

/// A restricted client's own routes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Route {
    Inbound,
    Link,
    Approve,
    /// The owner's handle only: list bots, move to one's direct chat, start a new conversation, stop a reply.
    Bots,
    Switch,
    New,
    Stop,
}

pub(crate) fn client_route(method: &Method, path: &str) -> Option<Route> {
    if *method != Method::POST {
        return None;
    }
    match path {
        "/threads/inbound" => Some(Route::Inbound),
        "/threads/link" => Some(Route::Link),
        "/threads/approve" => Some(Route::Approve),
        "/threads/bots" => Some(Route::Bots),
        "/threads/switch" => Some(Route::Switch),
        "/threads/new" => Some(Route::New),
        "/threads/stop" => Some(Route::Stop),
        _ => None,
    }
}

/// The chat a restricted client's request names, for routes under `/threads/{id}/`.
pub(crate) fn thread_of(path: &str) -> Option<String> {
    let id = path.strip_prefix("/threads/")?.split('/').next()?;
    percent_encoding::percent_decode_str(id)
        .decode_utf8()
        .ok()
        .map(|id| id.into_owned())
}

/// The attachment a restricted client's request names, for `/attachments/{id}/…`.
pub(crate) fn attachment_of(path: &str) -> Option<String> {
    let id = path.strip_prefix("/attachments/")?.split('/').next()?;
    percent_encoding::percent_decode_str(id)
        .decode_utf8()
        .ok()
        .map(|id| id.into_owned())
}

/// Whether a restricted client of `kind` may read this request's chat or attachment.
pub(crate) fn may_read(state: &State, kind: &str, path: &str) -> bool {
    let store = state.lock().unwrap();
    if path.starts_with("/threads/") {
        return thread_of(path).is_some_and(|thread| store.channel_reaches(kind, &thread));
    }
    if path.starts_with("/attachments/") {
        return attachment_of(path).is_some_and(|id| store.channel_can_read(kind, &id));
    }
    false
}

fn refused(error: ChannelError) -> Response<Body> {
    match error {
        ChannelError::Code => fail(StatusCode::FORBIDDEN, "channel_code", "That code is wrong, used or expired."),
        ChannelError::Locked => fail(StatusCode::TOO_MANY_REQUESTS, "channel_locked", "Too many tries. Wait and try again."),
        ChannelError::Unlinked => fail(StatusCode::NOT_FOUND, "channel_unlinked", "This handle isn't linked to a chat."),
        ChannelError::Invalid => fail(StatusCode::BAD_REQUEST, "invalid_request", "The request is invalid."),
        ChannelError::NotOwner => fail(StatusCode::FORBIDDEN, "channel_owner", "Only the owner's own handle can do this."),
        ChannelError::Failed => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error."),
    }
}

/// The owner's answer in the app to a card asking to link a handle as theirs. Approving links it only while the
/// code's time hasn't run out, then tells the plugin with `{"type":"linked"}` on its `/send`.
pub(crate) fn decide_link(state: &State, host: &Arc<PluginHost>, thread: &str, card: &str, option: &str) -> Response<Body> {
    let approve = match option {
        polymux_store::LINK_YES => true,
        polymux_store::LINK_NO | "_dismissed" => false,
        _ => return fail(StatusCode::CONFLICT, "choice", "This question is unavailable or has already been answered."),
    };
    let decided = state.lock().unwrap().channel_decide(thread, card, approve);
    match decided {
        Ok(Some(link)) => {
            let bot = state.lock().unwrap().channel_bot_of(&link.thread).unwrap_or_default();
            eprintln!("level=INFO msg=\"channel link approved\" plugin={} thread={}", link.plugin, link.thread);
            let body = serde_json::json!({ "type": "linked", "handle": link.handle, "threadID": link.thread,
                "role": link.role, "bot": { "id": bot.0, "name": bot.1 } })
            .to_string();
            let host = host.clone();
            tokio::spawn(async move {
                for attempt in 0..TRIES {
                    if host.post_hook(&link.plugin, "/send", body.clone(), WAIT).await.is_some() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
            });
        }
        Ok(None) => {}
        Err(ChannelError::Code) => {
            return fail(StatusCode::CONFLICT, "choice", "This link request expired or was already answered.");
        }
        Err(error) => return refused(error),
    }
    match state.lock().unwrap().saved_message(thread, card) {
        Ok(Some(message)) => json(StatusCode::OK, &message),
        _ => fail(StatusCode::NOT_FOUND, "not_found", "Message not found."),
    }
}

fn json<T: Serialize>(status: StatusCode, value: &T) -> Response<Body> {
    let body = serde_json::to_string(value).unwrap_or_default();
    response(status, "application/json", full(format!("{body}\n")))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct InboundBody {
    handle: String,
    id: String,
    sender: String,
    text: String,
    extracts: Vec<String>,
    attachments: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CodeBody {
    handle: String,
    code: String,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OwnerBody {
    handle: String,
    bot: String,
    title: String,
}

/// Where a link points: its chat, role, and the bot by id and name.
fn link_reply(state: &State, link: &polymux_store::ChannelLink) -> Response<Body> {
    let bot = state.lock().unwrap().channel_bot_of(&link.thread);
    match bot {
        Ok((id, name)) => json(
            StatusCode::OK,
            &serde_json::json!({ "threadID": link.thread, "role": link.role, "bot": { "id": id, "name": name } }),
        ),
        Err(error) => refused(error),
    }
}

/// What admitting an owner's message needs from the server, as the app's own send does.
pub(crate) struct Admission<'a> {
    pub(crate) clients: &'a crate::client::Clients,
    pub(crate) shutdown: Option<&'a tokio::sync::watch::Receiver<bool>>,
    pub(crate) draining: bool,
    pub(crate) turns: &'a crate::stop::Turns,
    pub(crate) settle: Option<&'a std::path::Path>,
}

/// A restricted client's own routes: what a handle sent, linking a handle, and answering an approval by code.
pub(crate) async fn request(
    state: &State,
    kind: &str,
    route: Route,
    request: Request<Incoming>,
    admission: Admission<'_>,
) -> Response<Body> {
    match route {
        Route::Inbound => {
            let input = match body::object_limited::<InboundBody>(request, 256 << 10).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            let link = match state.lock().unwrap().channel_link_of(kind, &input.handle) {
                Ok(Some(link)) => link,
                Ok(None) => return refused(ChannelError::Unlinked),
                Err(error) => return refused(error),
            };
            if input.attachments.len() > 16 {
                return refused(ChannelError::Invalid);
            }
            let mut records = Vec::with_capacity(input.attachments.len());
            {
                let store = state.lock().unwrap();
                for id in &input.attachments {
                    if !store.channel_owns(kind, id) {
                        return refused(ChannelError::Invalid);
                    }
                    let Ok(found) = store.attachment(id) else {
                        return refused(ChannelError::Invalid);
                    };
                    records.push(found);
                }
            }
            if link.is_owner() {
                return owner_message(state, kind, &link, input, admission);
            }
            let mut extracts = input.extracts.clone();
            // The text stays out of the attachment's record, so it never reaches a bot outside this quote.
            for (record, path) in &records {
                if let Some(text) = extract(record, path).await {
                    extracts.push(format!("{}:\n{text}", record.name));
                }
            }
            let extracts = clip(extracts, EXTRACTS);
            let attachments: Vec<_> = records
                .into_iter()
                .map(|(record, _)| (record.id, record.name, record.mime_type))
                .collect();
            let inbound = Inbound {
                plugin: kind,
                handle: &input.handle,
                id: &input.id,
                sender: &input.sender,
                text: &input.text,
                extracts: &extracts,
                attachments: &attachments,
            };
            let queued = state.lock().unwrap().channel_inbound(&inbound);
            match queued {
                Ok(job) => json(StatusCode::ACCEPTED, &serde_json::json!({ "id": job })),
                Err(error) => refused(error),
            }
        }
        Route::Link => {
            let input = match body::object::<CodeBody>(request).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            let linked = state.lock().unwrap().channel_link(kind, &input.handle, &input.code);
            match linked {
                // The owner's handle waits for an app-only card; the plugin hears `linked` on /send once approved.
                Ok(polymux_store::Linked::Pending { id, thread }) => {
                    let title = plugins_api::title(state, kind);
                    if let Err(error) = state.lock().unwrap().channel_link_card(&id, &title) {
                        return refused(error);
                    }
                    eprintln!("level=INFO msg=\"channel link waits for approval\" plugin={kind} thread={thread}");
                    let bot = state.lock().unwrap().channel_bot_of(&thread).unwrap_or_default();
                    json(
                        StatusCode::ACCEPTED,
                        &serde_json::json!({ "pending": true, "threadID": thread, "role": polymux_store::OWNER,
                            "bot": { "id": bot.0, "name": bot.1 } }),
                    )
                }
                Ok(polymux_store::Linked::Active(_)) => {
                    // Bound first, so the store's lock is released before link_reply takes it again.
                    let link = state.lock().unwrap().channel_link_of(kind, &input.handle);
                    match link {
                        Ok(Some(link)) => link_reply(state, &link),
                        Ok(None) => refused(ChannelError::Unlinked),
                        Err(error) => refused(error),
                    }
                }
                Err(error) => refused(error),
            }
        }
        Route::Bots | Route::Switch | Route::New | Route::Stop => {
            let input = match body::object::<OwnerBody>(request).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            owner_command(state, kind, route, input, admission).await
        }
        Route::Approve => {
            let input = match body::object::<CodeBody>(request).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            let approved = state.lock().unwrap().channel_approve(kind, &input.handle, &input.code);
            let approved = match approved {
                Ok(approved) => approved,
                Err(error) => return refused(error),
            };
            match super::approval_api::answer(state, &approved.thread, &approved.approval, &approved.option) {
                Ok(()) => json(
                    StatusCode::OK,
                    &serde_json::json!({ "threadID": approved.thread, "optionID": approved.option }),
                ),
                Err(message) => fail(StatusCode::CONFLICT, "approval", message),
            }
        }
    }
}

/// What only the owner's own handle may ask: never anything that creates, edits or deletes a bot, or reaches the
/// vault, the network or plugin settings.
async fn owner_command(state: &State, kind: &str, route: Route, input: OwnerBody, admission: Admission<'_>) -> Response<Body> {
    let owner = state.lock().unwrap().channel_owner(kind, &input.handle);
    let link = match owner {
        Ok(link) => link,
        Err(error) => return refused(error),
    };
    match route {
        Route::Bots => match state.lock().unwrap().channel_bots() {
            Ok(bots) => json(
                StatusCode::OK,
                &serde_json::json!({
                    "bots": bots.into_iter().map(|(id, name)| serde_json::json!({ "id": id, "name": name })).collect::<Vec<_>>()
                }),
            ),
            Err(error) => refused(error),
        },
        Route::Switch => {
            let moved = state.lock().unwrap().channel_switch(kind, &input.handle, &input.bot);
            match moved {
                Ok(link) => link_reply(state, &link),
                Err(error) => refused(error),
            }
        }
        Route::New => {
            let title = if input.title.trim().is_empty() { format!("{kind} conversation") } else { input.title };
            let created = state.lock().unwrap().channel_new(kind, &input.handle, &title);
            match created {
                Ok(link) => link_reply(state, &link),
                Err(error) => refused(error),
            }
        }
        Route::Stop => crate::stop::thread(state.clone(), admission.turns, admission.settle, &link.thread, false).await,
        _ => refused(ChannelError::Invalid),
    }
}

/// The most text an inbound message's media may add.
const EXTRACTS: usize = 60_000;

/// The owner's own handle: an ordinary message in the bot's direct chat, as if typed in the app, marked with the
/// channel it came through. Its media are real attachments; text the channel made from them, such as a voice note's
/// transcript, follows the message's own.
fn owner_message(
    state: &State,
    kind: &str,
    link: &polymux_store::ChannelLink,
    input: InboundBody,
    admission: Admission<'_>,
) -> Response<Body> {
    if input.id.trim().is_empty() || input.id.len() > 256 || input.text.len() > 16384 {
        return refused(ChannelError::Invalid);
    }
    let mut text = input.text;
    for extract in clip(input.extracts, EXTRACTS) {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&extract);
    }
    let send = crate::admit::Send {
        id: polymux_store::Store::channel_message_id(kind, &link.handle, &input.id),
        text,
        attachments: (!input.attachments.is_empty()).then_some(input.attachments),
        ..Default::default()
    };
    eprintln!("level=INFO msg=\"channel message\" source={kind} thread={}", link.thread);
    let job = send.id.clone();
    let inbound = input.id.clone();
    let reply = crate::admit::accept(
        state.clone(),
        &link.thread,
        send,
        Some(&format!("client-{kind}")),
        admission.clients,
        admission.shutdown,
        admission.draining,
        Some(kind),
    );
    if reply.status().is_success() {
        let _ = state.lock().unwrap().channel_job(&job, kind, &link.handle, &inbound);
    }
    reply
}

/// The text in a channel attachment: plain text read directly, anything else through the media-text tool in the
/// sandbox. It reaches the bot only inside the message's untrusted quote.
async fn extract(record: &polymux_store::Attachment, path: &str) -> Option<String> {
    if record.extracted_text.is_some() {
        return None;
    }
    let mime = record.mime_type.as_str();
    let text = if mime.starts_with("text/") || mime == "application/json" {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(path).ok()?.take(EXTRACTS as u64).read_to_end(&mut bytes).ok()?;
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        let asset = crate::embed::Asset {
            path: path.to_owned(),
            mime_type: mime.to_owned(),
        };
        crate::embed::Extractor::configured()?.extract_sandboxed(&asset).await.ok()?
    };
    (!text.trim().is_empty()).then_some(text)
}

/// Keeps texts within `limit` bytes altogether, cutting the first that overflows at a character boundary and dropping the rest.
fn clip(texts: Vec<String>, limit: usize) -> Vec<String> {
    let mut left = limit;
    let mut out = Vec::new();
    for mut text in texts {
        if left == 0 {
            break;
        }
        let cut = text.len() > left;
        if cut {
            let mut end = left;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        left -= text.len();
        out.push(text);
        if cut {
            break;
        }
    }
    out
}

/// The owner's channel routes on a chat: `GET /threads/{id}/channels` lists its linked handles,
/// `POST /threads/{id}/channels` makes a pairing code (`?role=guest` for another sender), and `DELETE /threads/{id}/channels/{plugin}/{handle}` unlinks one.
pub(crate) fn owner_route(method: &Method, path: &str) -> Option<(String, Option<(String, String)>)> {
    let rest = path.strip_prefix("/threads/")?;
    let mut parts = rest.split('/');
    let (id, tail) = (parts.next()?, parts.next()?);
    if tail != "channels" || id.is_empty() {
        return None;
    }
    let decode = |value: &str| {
        percent_encoding::percent_decode_str(value)
            .decode_utf8()
            .ok()
            .map(|value| value.into_owned())
    };
    let id = decode(id)?;
    match (method, parts.next(), parts.next(), parts.next()) {
        (&Method::GET | &Method::POST, None, None, None) => Some((id, None)),
        (&Method::DELETE, Some(plugin), Some(handle), None) => Some((id, Some((decode(plugin)?, decode(handle)?)))),
        _ => None,
    }
}

pub(crate) fn owner_request(
    state: &State,
    method: &Method,
    thread: &str,
    unlink: Option<(String, String)>,
    query: Option<&str>,
) -> Response<Body> {
    let mut store = state.lock().unwrap();
    if !matches!(store.thread(thread), Ok(Some(_))) {
        return fail(StatusCode::NOT_FOUND, "not_found", "Conversation not found.");
    }
    if let Some((plugin, handle)) = unlink {
        let linked = store
            .channel_links_to(thread)
            .is_ok_and(|links| links.iter().any(|link| link.plugin == plugin && link.handle == handle));
        if !linked {
            return fail(StatusCode::NOT_FOUND, "not_found", "That handle isn't linked here.");
        }
        return match store.channel_unlink(&plugin, &handle) {
            Ok(_) => response(StatusCode::NO_CONTENT, "application/json", full(Vec::new())),
            Err(error) => refused(error),
        };
    }
    if *method == Method::POST {
        // `?role=guest` links another sender, who gets no approvals.
        let guest = form_urlencoded::parse(query.unwrap_or_default().as_bytes())
            .any(|(key, value)| key == "role" && value == polymux_store::GUEST);
        return match store.channel_pair_code(thread, guest) {
            Ok(code) => json(
                StatusCode::CREATED,
                &serde_json::json!({ "code": code, "expiresIn": polymux_store::PAIR_SECONDS }),
            ),
            Err(error) => refused(error),
        };
    }
    match store.channel_links_to(thread) {
        Ok(links) => json(StatusCode::OK, &serde_json::json!({ "links": links })),
        Err(error) => refused(error),
    }
}

/// An approval option a linked handle may pick by code: denying, or an allow the gate marked as this-once
/// (`allow_once`). A plain `allow`, which covers "always" and anything the gate holds back, stays in the app.
pub(crate) fn remote_option(outcome: &str) -> bool {
    matches!(outcome, "deny" | "allow_once")
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Outgoing<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    handle: &'a str,
    #[serde(rename = "threadID")]
    thread: &'a str,
    #[serde(rename = "messageID")]
    message: &'a str,
    #[serde(skip_serializing_if = "String::is_empty")]
    text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<OutgoingFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approval: Option<OutgoingApproval>,
    /// The channel's own id for the message this replies to, when it came from this handle.
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OutgoingFile {
    id: String,
    name: String,
    mime_type: String,
    size: i64,
    url: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OutgoingApproval {
    title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    detail: String,
    options: Vec<OutgoingOption>,
    /// Answers only the app can give.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    in_app: Vec<String>,
}

#[derive(Clone, Serialize)]
struct OutgoingOption {
    id: String,
    label: String,
    outcome: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    code: String,
}

/// The sends a finished bot message makes: one per linked handle on a running channel plugin.
fn sends(state: &State, thread: &str, message: &str) -> Vec<(String, String)> {
    let ready = plugins_api::ready_capable(state, plugins_api::CAPABILITY_CHANNEL);
    let mut store = state.lock().unwrap();
    let Ok(links) = store.channel_links_to(thread) else {
        return Vec::new();
    };
    let links: Vec<_> = links.into_iter().filter(|link| ready.contains(&link.plugin)).collect();
    if links.is_empty() {
        return Vec::new();
    }
    let Ok(Some(found)) = store.message_by_id(message) else {
        return Vec::new();
    };
    if found.role != "assistant" || found.thread_id != thread {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(approval) = pending_approval(&found) {
        let offered: Vec<String> = approval
            .options
            .iter()
            .flatten()
            .filter(|option| remote_option(&option.outcome))
            .map(|option| option.id.clone())
            .collect();
        let Ok(codes) = store.channel_approval_codes(thread, &found.id, &offered) else {
            return Vec::new();
        };
        // Approvals go only to the owner's own handles.
        for link in links.iter().filter(|link| link.is_owner()) {
            let mut options = Vec::new();
            let mut in_app = Vec::new();
            for option in approval.options.iter().flatten() {
                let code = codes
                    .iter()
                    .find(|code| code.link == *link && code.option == option.id)
                    .map(|code| code.code.clone());
                match code {
                    Some(code) => options.push(OutgoingOption {
                        id: option.id.clone(),
                        label: option.label.clone(),
                        outcome: option.outcome.clone(),
                        code,
                    }),
                    None => in_app.push(option.label.clone()),
                }
            }
            let send = Outgoing {
                kind: "approval",
                handle: &link.handle,
                thread,
                message: &found.id,
                text: String::new(),
                attachments: Vec::new(),
                approval: Some(OutgoingApproval {
                    title: approval.title.clone(),
                    detail: approval.detail.clone().unwrap_or_default(),
                    options,
                    in_app,
                }),
                reply_to: None,
            };
            out.push((link.plugin.clone(), serde_json::to_string(&send).unwrap_or_default()));
        }
        return out;
    }
    let (text, files) = content(&found);
    if text.trim().is_empty() && files.is_empty() {
        return Vec::new();
    }
    // The owner's handles see the whole chat; a guest only the replies to its own messages.
    let origin = found.run_id.as_deref().and_then(|run| store.channel_origin(run));
    let reaches = |link: &&polymux_store::ChannelLink| {
        link.is_owner() || origin.as_ref().is_some_and(|(plugin, handle, _)| *plugin == link.plugin && *handle == link.handle)
    };
    for link in links.iter().filter(reaches) {
        for file in &files {
            let _ = store.channel_grant(&link.plugin, &file.id);
        }
        let send = Outgoing {
            kind: "message",
            handle: &link.handle,
            thread,
            message: &found.id,
            text: text.clone(),
            attachments: files.clone(),
            approval: None,
            reply_to: origin
                .as_ref()
                .filter(|(plugin, handle, inbound)| *plugin == link.plugin && *handle == link.handle && !inbound.is_empty())
                .map(|(_, _, inbound)| inbound.clone()),
        };
        out.push((link.plugin.clone(), serde_json::to_string(&send).unwrap_or_default()));
    }
    out
}

fn pending_approval(message: &Message) -> Option<&polymux_store::Approval> {
    let part = message.parts.as_ref()?.first()?;
    let approval = part.approval.as_ref()?;
    (part.kind == "approval" && approval.status == "pending").then_some(approval)
}

fn content(message: &Message) -> (String, Vec<OutgoingFile>) {
    let mut text = Vec::new();
    let mut files = Vec::new();
    for part in message.parts.iter().flatten() {
        if part.kind == "text"
            && let Some(value) = &part.text
        {
            text.push(value.clone());
        }
        if let Some(file) = &part.attachment {
            files.push(OutgoingFile {
                id: file.id.clone(),
                name: file.name.clone(),
                mime_type: file.mime_type.clone(),
                size: file.size,
                url: file.url.clone(),
            });
        }
    }
    (text.join("\n\n"), files)
}

/// Sends a finished bot message out through the channels linked to its chat.
pub(crate) fn deliver(state: &State, host: &Arc<PluginHost>, thread: &str, message: &str) {
    for (plugin, body) in sends(state, thread, message) {
        let host = host.clone();
        tokio::spawn(async move {
            for attempt in 0..TRIES {
                if host.post_hook(&plugin, "/send", body.clone(), WAIT).await.is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
            }
        });
    }
}

/// Calls each running trigger plugin's `/trigger` once a minute, and sweeps channel media older than the retention
/// setting.
pub(crate) fn start(state: State, host: Arc<PluginHost>, retention: Arc<dyn Fn() -> i64 + Send + Sync>, data: std::path::PathBuf) {
    let triggers = state.clone();
    let caller = host.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TRIGGER);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            // A link card whose code ran out closes as denied.
            let _ = triggers.lock().unwrap().channel_expire_links();
            let at = triggers.lock().unwrap().timestamp().unwrap_or_default();
            let body = serde_json::json!({ "at": at }).to_string();
            for plugin in plugins_api::ready_capable(&triggers, plugins_api::CAPABILITY_TRIGGER) {
                let (host, body) = (caller.clone(), body.clone());
                tokio::spawn(async move {
                    let _ = host.post_hook(&plugin, "/trigger", body, WAIT).await;
                });
            }
        }
    });
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let days = retention();
            let state = state.clone();
            let data = data.clone();
            let _ = tokio::task::spawn_blocking(move || sweep(&state, &data, days)).await;
        }
    });
}

/// The channel media retention setting, read from the settings file each sweep.
pub(crate) fn retention(settings: &std::path::Path) -> i64 {
    std::fs::read(settings)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|document| document.pointer("/settings/channelMediaDays").and_then(serde_json::Value::as_i64))
        .filter(|days| (1..=3650).contains(days))
        .unwrap_or(RETENTION_DAYS)
}

/// Removes channel media older than `days`, file and record, answering how many went.
pub(crate) fn sweep(state: &State, data: &std::path::Path, days: i64) -> usize {
    let mut removed = 0;
    loop {
        let old = state
            .lock()
            .unwrap()
            .channel_media_older(days.max(1) * 86_400, BATCH)
            .unwrap_or_default();
        if old.is_empty() {
            return removed;
        }
        let mut progress = false;
        for id in &old {
            let path = state.lock().unwrap().attachment(id).map(|(_, path)| path);
            if let Ok(path) = path
                && crate::sweep::remove_attachment(data, &path).is_err()
            {
                continue;
            }
            if state.lock().unwrap().forget_channel_media(id).is_ok() {
                removed += 1;
                progress = true;
            }
        }
        if old.len() < BATCH as usize || !progress {
            return removed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every route the server registers, with each `{name}` filled in.
    fn routes() -> impl Iterator<Item = (Method, String, &'static str)> {
        super::super::mux::ROUTES.iter().map(|(method, pattern)| {
            let mut path = String::new();
            let mut rest = *pattern;
            while let Some(start) = rest.find('{') {
                path.push_str(&rest[..start]);
                path.push_str("x1");
                rest = &rest[rest[start..].find('}').unwrap() + start + 1..];
            }
            path.push_str(rest);
            (Method::from_bytes(method.as_bytes()).unwrap(), path, *pattern)
        })
    }

    #[test]
    fn a_channel_client_reaches_only_chats_attachments_and_its_own_routes() {
        let allowed = [
            ("GET", "/threads/{id}/messages"),
            ("GET", "/threads/{id}/events"),
            ("GET", "/threads/{id}/stream"),
            ("GET", "/threads/{id}/activity/{seq}"),
            ("GET", "/attachments/{id}/content"),
            ("GET", "/attachments/{id}/thumbnail"),
            ("POST", "/attachments"),
        ];
        let mut reached = Vec::new();
        for (method, path, pattern) in routes() {
            if crate::auth::client_route(&method, &path) {
                reached.push((method.to_string(), pattern));
            }
        }
        let mut expected: Vec<_> = allowed.iter().map(|(method, pattern)| ((*method).to_owned(), *pattern)).collect();
        expected.sort();
        reached.sort();
        assert_eq!(reached, expected);
        // What a stolen token must never reach, spelled out.
        for (method, path) in [
            (Method::GET, "/agents"),
            (Method::POST, "/agents"),
            (Method::GET, "/vault/entries"),
            (Method::POST, "/threads/x1/messages/m/credential"),
            (Method::POST, "/threads/x1/messages/m/approval"),
            (Method::POST, "/threads/x1/messages"),
            (Method::GET, "/network/devices"),
            (Method::GET, "/network/invite"),
            (Method::POST, "/network/peer/x"),
            (Method::GET, "/plugins"),
            (Method::POST, "/plugins/x/service/anything"),
            (Method::PATCH, "/settings"),
            (Method::GET, "/threads"),
            (Method::GET, "/threads/x1/messages/"),
            (Method::DELETE, "/threads/x1"),
            (Method::GET, "/threads/x1/channels"),
            (Method::POST, "/threads/x1/channels"),
            (Method::GET, "/threads/inbound"),
            (Method::POST, "/threads/x1/stop"),
            (Method::PATCH, "/agents/x1"),
            (Method::DELETE, "/agents/x1"),
            (Method::GET, "/threads/bots"),
            (Method::DELETE, "/threads/switch"),
            (Method::PUT, "/threads/new"),
        ] {
            assert!(!crate::auth::client_route(&method, path), "{method} {path}");
        }
        for path in ["/threads/inbound", "/threads/link", "/threads/approve"] {
            assert!(crate::auth::client_route(&Method::POST, path));
            assert!(client_route(&Method::POST, path).is_some());
        }
        // The owner's commands; `channel_owner` refuses a guest's handle before any of them runs.
        for (path, route) in [
            ("/threads/bots", Route::Bots),
            ("/threads/switch", Route::Switch),
            ("/threads/new", Route::New),
            ("/threads/stop", Route::Stop),
        ] {
            assert!(crate::auth::client_route(&Method::POST, path));
            assert_eq!(client_route(&Method::POST, path), Some(route));
        }
    }

    #[test]
    fn only_deny_and_allow_once_can_be_answered_by_code() {
        assert!(remote_option("deny"));
        assert!(remote_option("allow_once"));
        assert!(!remote_option("allow"));
        assert!(!remote_option(""));
    }

    #[test]
    fn extracts_are_clipped_at_a_character_boundary() {
        let clipped = clip(vec!["héllo".to_owned(), "world".to_owned()], 2);
        assert_eq!(clipped, ["h"]);
        assert_eq!(clip(vec!["ab".to_owned(), "cd".to_owned()], 3), ["ab", "c"]);
    }

    #[test]
    fn owner_routes_parse() {
        assert_eq!(owner_route(&Method::GET, "/threads/b%20t/channels"), Some(("b t".to_owned(), None)));
        assert_eq!(
            owner_route(&Method::DELETE, "/threads/bot/channels/mail/%2B1555"),
            Some(("bot".to_owned(), Some(("mail".to_owned(), "+1555".to_owned()))))
        );
        assert_eq!(owner_route(&Method::DELETE, "/threads/bot/channels"), None);
        assert_eq!(owner_route(&Method::GET, "/threads/bot/messages"), None);
    }
}
