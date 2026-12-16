use crate::serve::delete;
use crate::stop::Turns;
use crate::{Body, State, fail, full, response};
use http_body_util::{BodyExt, Limited, StreamBody};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode, body::Bytes, body::Frame, header};
use percent_encoding::percent_decode_str;
use polymux_store::{PlacementRequest, SidebarError, SidebarImport, SidebarOrder, UNASSIGNED};
use serde::{Deserialize, Serialize};
use serde_json::de::Deserializer;
use serde_json::value::RawValue;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, interval_at};

/// One sidebar route the server answers, matched over its decoded path.
pub(crate) enum Route {
    List,
    Item(String),
    Placement(String),
    Reorder,
    Import,
    Source(String),
    Events,
    Stream,
}

pub(crate) fn parse(path: &str) -> Option<Route> {
    let mut parts = path.strip_prefix('/')?.split('/').map(percent_decode_str);
    let decoded = |segment: percent_encoding::PercentDecode<'_>| segment.collect::<Vec<u8>>();
    let id_of = |segment: percent_encoding::PercentDecode<'_>| {
        let id = decoded(segment);
        if id.is_empty() {
            return None;
        }
        String::from_utf8(id).ok()
    };
    let first = decoded(parts.next()?);
    if first == b"sections"[..] {
        return match parts.next() {
            None => Some(Route::List),
            Some(id) if parts.next().is_none() => Some(Route::Item(id_of(id)?)),
            Some(_) => None,
        };
    }
    if first == b"sidebar"[..] {
        let name = decoded(parts.next()?);
        if name == b"sources"[..] {
            let id = id_of(parts.next()?)?;
            return parts.next().is_none().then_some(Route::Source(id));
        }
        let route = if name == b"reorder"[..] {
            Route::Reorder
        } else if name == b"import"[..] {
            Route::Import
        } else if name == b"events"[..] {
            Route::Events
        } else if name == b"stream"[..] {
            Route::Stream
        } else {
            return None;
        };
        return (parts.next().is_none()).then_some(route);
    }
    if first == b"threads"[..] {
        let id = id_of(parts.next()?)?;
        let placement = decoded(parts.next()?);
        if parts.next().is_some() || placement != b"placement"[..] {
            return None;
        }
        return Some(Route::Placement(id));
    }
    None
}

pub(crate) async fn reply(
    state: &State,
    turns: &Turns,
    data: &Path,
    wake: &mpsc::Sender<()>,
    voices: &super::voice::Voices,
    route: Route,
    request: Request<Incoming>,
) -> Response<Body> {
    let method = request.method().clone();
    let query = request.uri().query().unwrap_or_default().to_owned();
    match route {
        Route::List => match method {
            Method::GET | Method::HEAD => list(state),
            Method::POST => create(state, request).await,
            _ => mismatch("GET, HEAD, POST"),
        },
        Route::Item(id) => match method {
            Method::PATCH => update(state, id, request).await,
            Method::DELETE => delete_chats(state, turns, data, wake, voices, id, &query).await,
            _ => mismatch("DELETE, PATCH"),
        },
        Route::Placement(id) => match method {
            Method::PATCH => place(state, id, request).await,
            _ => mismatch("PATCH"),
        },
        Route::Reorder => match method {
            Method::POST => reorder(state, request).await,
            _ => mismatch("POST"),
        },
        Route::Import => match method {
            Method::POST => import(state, request).await,
            _ => mismatch("POST"),
        },
        Route::Source(id) => match method {
            Method::GET | Method::HEAD => source(state, id),
            _ => mismatch("GET, HEAD"),
        },
        Route::Events => match method {
            Method::GET | Method::HEAD => events(state, request),
            _ => mismatch("GET, HEAD"),
        },
        Route::Stream => match method {
            Method::GET | Method::HEAD => stream(state, request),
            _ => mismatch("GET, HEAD"),
        },
    }
}

const PAGE: i64 = 500;
const HEARTBEAT: Duration = Duration::from_secs(15);

fn list(state: &State) -> Response<Body> {
    let json = state
        .lock()
        .unwrap()
        .sections()
        .ok()
        .and_then(|rows| polymux_settings::to_json(&rows));
    match json {
        Some(json) => response(
            StatusCode::OK,
            "application/json",
            full(format!("{json}\n")),
        ),
        None => server_error(),
    }
}

fn events(state: &State, request: Request<Incoming>) -> Response<Body> {
    let query = request.uri().query().unwrap_or_default().as_bytes();
    let param = |name: &str| {
        form_urlencoded::parse(query)
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    };
    let Some(after) = cursor(param("after").as_deref()) else {
        return fail(StatusCode::BAD_REQUEST, "cursor", "Invalid cursor.");
    };
    let limit = param("limit")
        .map(|value| value.parse::<i64>().unwrap_or_default())
        .filter(|value| *value > 0)
        .unwrap_or(100)
        .min(1000);
    match state.lock().unwrap().sidebar_events(after, limit) {
        Ok(records) => {
            let mut reply = response(
                StatusCode::OK,
                "application/json",
                full(format!("[{}]\n", records.join(","))),
            );
            reply.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            reply
        }
        Err(_) => server_error(),
    }
}

fn stream(state: &State, request: Request<Incoming>) -> Response<Body> {
    let query = request
        .uri()
        .query()
        .unwrap_or_default()
        .as_bytes()
        .to_owned();
    let Some(mut after) = form_urlencoded::parse(&query)
        .find(|(key, _)| key == "after")
        .map_or(Some(0), |(_, value)| {
            value.parse::<i64>().ok().filter(|n| *n >= 0)
        })
    else {
        return fail(StatusCode::BAD_REQUEST, "cursor", "Invalid cursor.");
    };
    if let Some(value) = request.headers().get("last-event-id") {
        let invalid = || fail(StatusCode::BAD_REQUEST, "cursor", "Invalid Last-Event-ID.");
        let Some(last) = value.to_str().ok().filter(|s| !s.is_empty()) else {
            return invalid();
        };
        let Ok(last) = last.parse::<i64>() else {
            return invalid();
        };
        if last < 0 {
            return invalid();
        }
        after = after.max(last);
    }
    let state = Arc::clone(state);
    let body = StreamBody::new(async_stream::stream! {
        let mut heartbeat = interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
        loop {
            let (wake, page) = {
                let store = state.lock().unwrap();
                let wake = store.sidebar_changed();
                let Ok(page) = store.sidebar_events(after, PAGE) else { break };
                (wake, page)
            };
            let full_page = page.len() == PAGE as usize;
            for raw in page {
                let Ok(head) = serde_json::from_str::<Head>(&raw) else { return };
                after = head.seq;
                yield Ok(Frame::data(Bytes::from(format!(
                    "id: {}\nevent: sidebar.updated\ndata: {raw}\n\n",
                    head.seq
                ))));
            }
            if full_page {
                continue;
            }
            tokio::select! {
                _ = wake.notified() => {}
                _ = heartbeat.tick() => { yield Ok(Frame::data(Bytes::from_static(b": keepalive\n\n"))); }
            }
        }
    })
    .boxed_unsync();
    let mut reply = response(StatusCode::OK, "text/event-stream", body);
    reply
        .headers_mut()
        .insert("cache-control", "no-cache".parse().unwrap());
    reply
        .headers_mut()
        .insert("x-accel-buffering", "no".parse().unwrap());
    reply
}

#[derive(Deserialize)]
struct Head {
    seq: i64,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct Create {
    name: String,
    #[serde(rename = "afterID")]
    after: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct Update {
    name: Option<String>,
    collapsed: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct Place {
    pinned: Option<bool>,
    #[serde(rename = "sectionID", deserialize_with = "present")]
    section: Option<Box<RawValue>>,
    #[serde(rename = "beforeID")]
    before: Option<String>,
    #[serde(rename = "afterID")]
    after: Option<String>,
}

/// Keeps an explicit JSON null distinct from an absent field.
fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Box<RawValue>>, D::Error> {
    Ok(Some(<Box<RawValue>>::deserialize(deserializer)?))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct Reorder {
    kind: String,
    id: String,
    #[serde(rename = "sectionID")]
    section: Option<String>,
    #[serde(rename = "beforeID")]
    before: Option<String>,
    #[serde(rename = "afterID")]
    after: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct Manifest {
    manifest: SidebarImport,
    apply: bool,
}

#[derive(Serialize)]
struct Deleted {
    deleted: String,
    #[serde(rename = "deletedChatIDs")]
    deleted_chat_ids: Vec<String>,
    #[serde(rename = "returnedChatIDs")]
    returned_chat_ids: Vec<String>,
}

#[derive(Serialize)]
struct Placed {
    id: String,
    order: f64,
}

async fn body<T: for<'de> Deserialize<'de>>(
    request: Request<Incoming>,
) -> Result<T, Response<Body>> {
    let Ok(body) = Limited::new(request.into_body(), 1 << 20).collect().await else {
        return Err(invalid("Invalid JSON request."));
    };
    let body = body.to_bytes();
    let mut decoder = Deserializer::from_slice(&body);
    let Ok(Some(request)) = Option::<T>::deserialize(&mut decoder) else {
        return Err(invalid("Invalid JSON request."));
    };
    if decoder.end().is_err() {
        return Err(invalid("Expected one JSON object."));
    }
    Ok(request)
}

async fn create(state: &State, request: Request<Incoming>) -> Response<Body> {
    let input = match body::<Create>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let id = new_id();
    let created = state
        .lock()
        .unwrap()
        .create_section(&id, &input.name, input.after.as_deref());
    match created {
        Ok((section, fresh)) => match polymux_settings::to_json(&section) {
            Some(json) => response(
                if fresh {
                    StatusCode::CREATED
                } else {
                    StatusCode::OK
                },
                "application/json",
                full(format!("{json}\n")),
            ),
            None => server_error(),
        },
        Err(error) => failed(error),
    }
}

async fn import(state: &State, request: Request<Incoming>) -> Response<Body> {
    let input = match body::<Manifest>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let report = state
        .lock()
        .unwrap()
        .import_sidebar(&input.manifest, input.apply);
    match report {
        Ok(report) => match polymux_settings::to_json(&report) {
            Some(json) => response(
                StatusCode::OK,
                "application/json",
                full(format!("{json}\n")),
            ),
            None => server_error(),
        },
        Err(error) => failed(error),
    }
}

fn source(state: &State, id: String) -> Response<Body> {
    let found = state.lock().unwrap().sidebar_source(&id);
    match found {
        Ok(manifest) => match polymux_settings::to_json(&manifest) {
            Some(json) => response(
                StatusCode::OK,
                "application/json",
                full(format!("{json}\n")),
            ),
            None => server_error(),
        },
        Err(error) => failed(error),
    }
}

async fn update(state: &State, id: String, request: Request<Incoming>) -> Response<Body> {
    let input = match body::<Update>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    if input.name.is_none() && input.collapsed.is_none() {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Choose a section field to update.",
        );
    }
    let updated = state
        .lock()
        .unwrap()
        .update_section(&id, input.name.as_deref(), input.collapsed);
    match updated {
        Ok(section) => match polymux_settings::to_json(&section) {
            Some(json) => response(
                StatusCode::OK,
                "application/json",
                full(format!("{json}\n")),
            ),
            None => server_error(),
        },
        Err(error) => failed(error),
    }
}

async fn delete_chats(
    state: &State,
    turns: &Turns,
    data: &Path,
    wake: &mpsc::Sender<()>,
    voices: &super::voice::Voices,
    id: String,
    query: &str,
) -> Response<Body> {
    let mut deleted_chat_ids = Vec::new();
    let chats =
        form_urlencoded::parse(query.as_bytes()).any(|(key, value)| key == "chats" && value == "1");
    if chats {
        if id == UNASSIGNED {
            return failed(SidebarError::Fixed);
        }
        let listed = {
            let store = state.lock().unwrap();
            match store.has_section(&id) {
                Ok(false) => return failed(SidebarError::SectionMissing),
                Ok(true) => store.section_chats(&id),
                Err(_) => return server_error(),
            }
        };
        let chats = match listed {
            Ok(chats) => chats,
            Err(_) => return server_error(),
        };
        for (thread, profile) in chats {
            // A deletion that started can still refuse midway: earlier chats stay gone, as in Go.
            let erased = if profile {
                super::voice::stop_agent(voices, &thread).await;
                delete::erase_agent(state, turns, data, wake, &thread)
            } else {
                delete::erase_group(state, turns, data, wake, &thread)
            };
            if let Err(status) = erased {
                return delete::refused(status);
            }
            deleted_chat_ids.push(thread);
        }
    }
    match state.lock().unwrap().delete_section(&id) {
        Ok(returned) => {
            let reply = Deleted {
                deleted: id,
                deleted_chat_ids,
                returned_chat_ids: returned,
            };
            match polymux_settings::to_json(&reply) {
                Some(json) => response(
                    StatusCode::OK,
                    "application/json",
                    full(format!("{json}\n")),
                ),
                None => server_error(),
            }
        }
        Err(error) => failed(error),
    }
}

async fn place(state: &State, id: String, request: Request<Incoming>) -> Response<Body> {
    let input = match body::<Place>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    if input.pinned.is_none()
        && input.section.is_none()
        && input.before.is_none()
        && input.after.is_none()
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Choose a chat placement to update.",
        );
    }
    let mut section_id = None;
    let mut section_set = false;
    if let Some(raw) = input.section.as_deref() {
        section_set = true;
        match serde_json::from_str::<Option<&str>>(raw.get()) {
            Ok(value) => section_id = value,
            Err(_) => {
                return fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_placement",
                    "Choose a section or the main list.",
                );
            }
        }
    }
    let placed = state.lock().unwrap().place_thread(
        &id,
        &PlacementRequest {
            pinned: input.pinned,
            section_id,
            section_set,
            before_id: input.before.as_deref(),
            after_id: input.after.as_deref(),
        },
    );
    if let Err(error) = placed {
        return failed(error);
    }
    match state.lock().unwrap().thread(&id) {
        Ok(Some(thread)) => match polymux_settings::to_json(&thread) {
            Some(json) => response(
                StatusCode::OK,
                "application/json",
                full(format!("{json}\n")),
            ),
            None => server_error(),
        },
        _ => server_error(),
    }
}

async fn reorder(state: &State, request: Request<Incoming>) -> Response<Body> {
    let input = match body::<Reorder>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let order = SidebarOrder {
        kind: &input.kind,
        id: &input.id,
        section_id: input.section.as_deref(),
        before_id: input.before.as_deref(),
        after_id: input.after.as_deref(),
    };
    let moved = state.lock().unwrap().reorder_sidebar(&order);
    match moved {
        Ok(order) => {
            let reply = Placed {
                id: input.id,
                order,
            };
            match polymux_settings::to_json(&reply) {
                Some(json) => response(
                    StatusCode::OK,
                    "application/json",
                    full(format!("{json}\n")),
                ),
                None => server_error(),
            }
        }
        Err(error) => failed(error),
    }
}

fn cursor(value: Option<&str>) -> Option<i64> {
    let value = value.unwrap_or_default();
    if value.is_empty() {
        Some(0)
    } else {
        value.parse().ok().filter(|n| *n >= 0)
    }
}

fn new_id() -> String {
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .expect("system randomness");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn mismatch(allow: &'static str) -> Response<Body> {
    let mut reply = response(
        StatusCode::METHOD_NOT_ALLOWED,
        "text/plain; charset=utf-8",
        full("Method Not Allowed\n"),
    );
    reply
        .headers_mut()
        .insert(header::ALLOW, header::HeaderValue::from_static(allow));
    reply
}

fn invalid(message: &str) -> Response<Body> {
    fail(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn failed(error: SidebarError) -> Response<Body> {
    match error {
        SidebarError::Missing => fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "The sidebar item could not be found.",
        ),
        SidebarError::Rate => fail(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit",
            "Try again in a minute.",
        ),
        SidebarError::Fixed => fail(
            StatusCode::BAD_REQUEST,
            "fixed_section",
            "Unassigned cannot be renamed or removed.",
        ),
        SidebarError::Name => fail(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "Enter a section name within forty characters.",
        ),
        SidebarError::Taken => fail(
            StatusCode::CONFLICT,
            "name_taken",
            "A section already uses this name.",
        ),
        SidebarError::Limit => fail(
            StatusCode::CONFLICT,
            "section_limit",
            "You can create up to thirty sections.",
        ),
        SidebarError::SectionMissing => fail(
            StatusCode::NOT_FOUND,
            "section_not_found",
            "The section could not be found.",
        ),
        SidebarError::ChatPinned => fail(
            StatusCode::BAD_REQUEST,
            "chat_pinned",
            "Unpin the chat before moving it to a section.",
        ),
        SidebarError::Placement => fail(
            StatusCode::BAD_REQUEST,
            "invalid_placement",
            "Choose an existing section and unpin the chat before moving it.",
        ),
        SidebarError::Anchor => fail(
            StatusCode::BAD_REQUEST,
            "bad_anchor",
            "Choose a different item in the same sidebar list.",
        ),
        SidebarError::PinLimit => fail(
            StatusCode::CONFLICT,
            "pin_limit",
            "You can pin up to twelve chats.",
        ),
        SidebarError::Import => fail(
            StatusCode::BAD_REQUEST,
            "invalid_import",
            "Provide an explicit supported sidebar source manifest.",
        ),
        SidebarError::Encode | SidebarError::Db(_) => server_error(),
    }
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}
