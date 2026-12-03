use super::body::{self, Document, Element};
use crate::{Body, State, fail, read};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode, header};
use polymux_store::{RoutineInput, WatchInput, WriteError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

// Reads over stored agent state: the Go server answers these from the startup
// actor definitions and the proactivity, routine and MCP tables.
pub(super) enum Route<'a> {
    Configuration(&'a str),
    Proactivity(&'a str),
    CreateRoutine(&'a str),
    PatchRoutine(&'a str, &'a str),
    Routines(&'a str),
    Runs(&'a str, &'a str),
    Cancel(&'a str, &'a str),
    SetProactivity(&'a str),
    History(&'a str, &'a str),
    MCP(&'a str),
    MCPStatus(&'a str),
}

impl Route<'_> {
    // The write routes as owned pieces, so the request can move into write().
    pub(super) fn write_target(&self) -> Option<Write> {
        match self {
            Route::CreateRoutine(id) => Some(Write::Create(decode(id))),
            Route::PatchRoutine(id, routine) => Some(Write::Patch(decode(id), decode(routine))),
            Route::SetProactivity(id) => Some(Write::Proactivity(decode(id))),
            _ => None,
        }
    }
}

pub(super) enum Write {
    Create(String),
    Patch(String, String),
    Proactivity(String),
}

pub(super) fn parse<'a>(method: &Method, path: &'a str) -> Option<Route<'a>> {
    let parts: Vec<_> = path.split('/').collect();
    let id = match parts.as_slice() {
        ["", "agents", id, "configuration"] => {
            if matches!(*method, Method::GET | Method::HEAD) {
                Route::Configuration(id)
            } else {
                return None;
            }
        }
        ["", "agents", id, "proactivity"] => match *method {
            Method::GET | Method::HEAD => Route::Proactivity(id),
            Method::PATCH => Route::SetProactivity(id),
            _ => return None,
        },
        ["", "agents", id, "mcp"] => {
            if matches!(*method, Method::GET | Method::HEAD) {
                Route::MCP(id)
            } else {
                return None;
            }
        }
        ["", "agents", id, "routines"] => match *method {
            Method::GET | Method::HEAD => Route::Routines(id),
            Method::POST => Route::CreateRoutine(id),
            _ => return None,
        },
        ["", "agents", id, "routines", routine, "runs"] => {
            if matches!(*method, Method::GET | Method::HEAD) {
                Route::Runs(id, routine)
            } else {
                return None;
            }
        }
        ["", "agents", id, "routines", routine] => match *method {
            Method::DELETE => Route::Cancel(id, routine),
            Method::PATCH => Route::PatchRoutine(id, routine),
            _ => return None,
        },
        ["", "agents", id, "history", peer] => {
            if matches!(*method, Method::GET | Method::HEAD) {
                Route::History(id, peer)
            } else {
                return None;
            }
        }
        ["", "agents", id, "mcp", "status"] => {
            if matches!(*method, Method::GET | Method::HEAD) {
                Route::MCPStatus(id)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(id)
}

impl Route<'_> {
    pub(super) fn reply(state: &State, query: Option<&str>, route: Route) -> Response<Body> {
        match route {
            // The Go server answers these from the startup actor definitions,
            // so a missing definition (not a missing profile row) is the 404.
            Route::Configuration(id) => {
                let mut reply = value(|| configuration(state, &decode(id)));
                no_store(&mut reply);
                reply
            }
            Route::Proactivity(id) => gate(state, id, |id| proactivity(state, &id)),
            Route::Routines(id) => gate(state, id, |id| routines(state, &id)),
            Route::Runs(id, routine) => gate(state, id, |id| runs(state, &id, routine)),
            Route::Cancel(id, routine) => gate(state, id, |id| cancel(state, &id, routine)),
            Route::History(id, peer) => history(state, query, id, peer),
            Route::MCP(id) => {
                let id = decode(id);
                let mut reply = value(move || mcp(state, &id, true));
                no_store(&mut reply);
                reply
            }
            Route::MCPStatus(id) => {
                let id = decode(id);
                let mut reply = value(move || mcp_status(state, &id));
                no_store(&mut reply);
                reply
            }
            // The write routes read the body: they arrive at write() instead.
            Route::CreateRoutine(_) | Route::PatchRoutine(..) | Route::SetProactivity(_) => {
                server_error()
            }
        }
    }
}

fn no_store(reply: &mut Response<Body>) {
    reply.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
}

// Routes whose Go gate is the actor definition: 404 comes from the work itself.
fn value<T, F>(work: F) -> Response<Body>
where
    T: Serialize,
    F: FnOnce() -> Result<T, Response<Body>>,
{
    match work() {
        Ok(value) => match polymux_settings::to_json(&value) {
            Some(json) => read::json_reply(json),
            None => server_error(),
        },
        Err(reply) => reply,
    }
}

// routineOwner: the stored agent profile must exist, or the agent is absent.
fn gate<T, F>(state: &State, id: &str, work: F) -> Response<Body>
where
    T: Serialize,
    F: FnOnce(String) -> Result<T, Response<Body>>,
{
    let id = decode(id);
    let found = {
        let store = state.lock().unwrap();
        store.profile(&id)
    };
    match found {
        Ok(Some(_)) => {}
        Ok(None) => return missing_agent(),
        Err(_) => return server_error(),
    }
    match work(id) {
        Ok(value) => match polymux_settings::to_json(&value) {
            Some(json) => read::json_reply(json),
            None => server_error(),
        },
        Err(reply) => reply,
    }
}

// ServeMux PathValue: the unescaped segment, kept raw when it cannot unescape.
fn decode(id: &str) -> String {
    percent_encoding::percent_decode_str(id)
        .decode_utf8()
        .map(|id| id.into_owned())
        .unwrap_or_else(|_| id.to_owned())
}

fn missing_agent() -> Response<Body> {
    fail(StatusCode::NOT_FOUND, "not_found", "Agent not found.")
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}

// Go's write side of this family: routineOwner gates before the body is read,
// then the store's answer decides between the schedule 400 and a 500.
pub(super) async fn write(
    state: &State,
    target: Write,
    request: Request<Incoming>,
) -> Response<Body> {
    match target {
        Write::Create(id) => {
            if let Some(reply) = owner_missing(state, &id) {
                return reply;
            }
            let input = match body::object::<RoutineRequest>(request).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            let input = RoutineInput {
                prompt: input.prompt,
                at: input.at,
                interval_seconds: input.interval_seconds,
                timezone: input.timezone,
                crons: input
                    .crons
                    .unwrap_or_default()
                    .into_iter()
                    .map(|item| item.0)
                    .collect(),
                watch: input.watch.map(|item| WatchInput {
                    url: item.0.url,
                    pointers: item
                        .0
                        .pointers
                        .map(|pointers| pointers.into_iter().map(|item| item.0).collect()),
                }),
            };
            let created = {
                let mut store = state.lock().unwrap();
                store.create_routine(&id, &polymux_store::new_id(), input)
            };
            match created {
                Ok(routine) => {
                    let mut reply = read::json_reply(routine);
                    *reply.status_mut() = StatusCode::CREATED;
                    reply
                }
                Err(WriteError::Schedule) => fail(
                    StatusCode::BAD_REQUEST,
                    "schedule",
                    "Use a future RFC3339 time, five-field cron schedules with an IANA timezone, or an HTTP content watch. Watches poll every 60–86400 seconds; other intervals are 0 or 60–31536000 seconds.",
                ),
                Err(WriteError::Failed) => server_error(),
            }
        }
        Write::Patch(id, routine) => {
            if let Some(reply) = owner_missing(state, &id) {
                return reply;
            }
            let patch = match body::object::<RoutinePatch>(request).await {
                Ok(patch) => patch,
                Err(reply) => return reply,
            };
            let patched = {
                let mut store = state.lock().unwrap();
                store.patch_routine(&id, &routine, patch.enabled, patch.prompt)
            };
            match patched {
                Ok(routine) => read::json_reply(routine),
                Err(WriteError::Schedule) => fail(
                    StatusCode::BAD_REQUEST,
                    "schedule",
                    "Choose an active or paused routine and a non-empty name.",
                ),
                Err(WriteError::Failed) => server_error(),
            }
        }
        Write::Proactivity(id) => {
            if let Some(reply) = owner_missing(state, &id) {
                return reply;
            }
            let input = match body::object::<ProactivityRequest>(request).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            let set = {
                let mut store = state.lock().unwrap();
                store.set_proactivity(&id, input.enabled, input.interval_seconds)
            };
            match set {
                Err(WriteError::Schedule) => fail(
                    StatusCode::BAD_REQUEST,
                    "schedule",
                    "Review intervals must be between one hour and seven days.",
                ),
                Err(WriteError::Failed) => server_error(),
                Ok(()) => {
                    // stopReviews ends queued and running reviews. Withdrawing
                    // jobs and ending runs belongs to the scheduler slice, and
                    // this serve runs no turns yet to cancel, so the ids go
                    // unread.
                    if !input.enabled {
                        let _ = state.lock().unwrap().cancel_review_ids(&id);
                    }
                    // Go answers with the row as stored, not with what arrived.
                    value(|| proactivity(state, &id))
                }
            }
        }
    }
}

// routineOwner: the stored profile must exist before anything else is read.
fn owner_missing(state: &State, id: &str) -> Option<Response<Body>> {
    match state.lock().unwrap().profile(id) {
        Ok(Some(_)) => None,
        Ok(None) => Some(missing_agent()),
        Err(_) => Some(server_error()),
    }
}

// contract.RoutineRequest: prompt and at leave "" for null, and a list keeps
// nulls as empty entries, so body::nul and body::Element carry those shapes.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RoutineRequest {
    #[serde(default, deserialize_with = "body::nul")]
    prompt: String,
    #[serde(default, deserialize_with = "body::nul")]
    at: String,
    #[serde(default, deserialize_with = "body::nul")]
    interval_seconds: i64,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    crons: Option<Vec<Element<String>>>,
    #[serde(default)]
    watch: Option<Document<Watch>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Watch {
    #[serde(default, deserialize_with = "body::nul")]
    url: String,
    #[serde(default, rename = "jsonPointers")]
    pointers: Option<Vec<Element<String>>>,
}

// contract.Proactivity: nextAt is accepted and ignored, because SetProactivity
// recomputes it from the interval.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProactivityRequest {
    #[serde(default, deserialize_with = "body::nul")]
    enabled: bool,
    #[serde(default, deserialize_with = "body::nul")]
    interval_seconds: i64,
    #[serde(default, rename = "nextAt")]
    _next_at: Option<String>,
}

// store.RoutinePatch: both fields are pointers, so absent, null and a value
// stay distinct.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RoutinePatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    prompt: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Configuration {
    workspace: String,
    tools: Vec<String>,
    skills: Vec<String>,
    bundled_skills: Vec<String>,
}

fn configuration(state: &State, id: &str) -> Result<Configuration, Response<Body>> {
    #[derive(serde::Deserialize)]
    struct Stored {
        #[serde(default)]
        workspace: String,
        #[serde(default)]
        tools: Vec<String>,
        #[serde(default)]
        skills: Vec<String>,
    }
    let data = state
        .lock()
        .unwrap()
        .definition_data(id)
        .map_err(|_| server_error())?
        .ok_or_else(missing_agent)?;
    let stored: Stored = serde_json::from_str(&data).map_err(|_| server_error())?;
    Ok(Configuration {
        workspace: stored.workspace,
        tools: stored.tools,
        skills: stored.skills,
        bundled_skills: BUNDLED.iter().map(|name| (*name).to_owned()).collect(),
    })
}

const BUNDLED: [&str; 5] = [
    "polymux",
    "bot-creator",
    "report",
    "skill-creator",
    "plugin-creator",
];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Proactivity {
    enabled: bool,
    interval_seconds: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_at: Option<String>,
}

fn proactivity(state: &State, id: &str) -> Result<Proactivity, Response<Body>> {
    #[derive(serde::Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct Stored {
        enabled: bool,
        interval_seconds: i64,
        next_at: Option<String>,
    }
    impl Default for Stored {
        fn default() -> Self {
            Stored {
                enabled: false,
                interval_seconds: REVIEW_INTERVAL,
                next_at: None,
            }
        }
    }
    const REVIEW_INTERVAL: i64 = 14400;
    let data = state
        .lock()
        .unwrap()
        .proactivity_data(id)
        .map_err(|_| server_error())?;
    let stored: Stored = match data {
        Some(data) => serde_json::from_str(&data).map_err(|_| server_error())?,
        None => Stored::default(),
    };
    Ok(Proactivity {
        enabled: stored.enabled,
        interval_seconds: stored.interval_seconds,
        next_at: stored.next_at,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Routine {
    at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_at: Option<String>,
    interval_seconds: i64,
    status: String,
    created_at: String,
    id: String,
    #[serde(rename = "agentID")]
    agent_id: String,
    trigger: String,
    prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    crons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    watch: Option<Value>,
}

#[derive(serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct StoredRoutine {
    at: String,
    next_at: Option<String>,
    interval_seconds: i64,
    status: String,
    created_at: String,
    id: String,
    #[serde(rename = "agentID")]
    agent_id: String,
    trigger: String,
    prompt: String,
    timezone: Option<String>,
    crons: Vec<String>,
    watch: Option<Value>,
}

impl Default for StoredRoutine {
    fn default() -> Self {
        StoredRoutine {
            at: String::new(),
            next_at: None,
            interval_seconds: 0,
            status: String::new(),
            created_at: String::new(),
            id: String::new(),
            agent_id: String::new(),
            trigger: String::new(),
            prompt: String::new(),
            timezone: None,
            crons: Vec::new(),
            watch: None,
        }
    }
}

fn routines(state: &State, id: &str) -> Result<Vec<Routine>, Response<Body>> {
    let rows = state
        .lock()
        .unwrap()
        .routines_data(id)
        .map_err(|_| server_error())?;
    rows.into_iter()
        .map(|data| {
            serde_json::from_str::<StoredRoutine>(&data)
                .map(|r| Routine {
                    at: r.at,
                    next_at: r.next_at,
                    interval_seconds: r.interval_seconds,
                    status: r.status,
                    created_at: r.created_at,
                    id: r.id,
                    agent_id: r.agent_id,
                    trigger: r.trigger,
                    prompt: r.prompt,
                    timezone: r.timezone,
                    crons: r.crons,
                    watch: r.watch,
                })
                .map_err(|_| server_error())
        })
        .collect()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RoutineRun {
    id: String,
    status: String,
    summary: String,
    created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

#[derive(serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct StoredRun {
    id: String,
    status: String,
    summary: String,
    created_at: String,
    finished_at: Option<String>,
    error: Option<Value>,
}

impl Default for StoredRun {
    fn default() -> Self {
        StoredRun {
            id: String::new(),
            status: String::new(),
            summary: String::new(),
            created_at: String::new(),
            finished_at: None,
            error: None,
        }
    }
}

fn runs(state: &State, id: &str, routine: &str) -> Result<Vec<RoutineRun>, Response<Body>> {
    let routine = decode(routine);
    let rows = state
        .lock()
        .unwrap()
        .runs_data(id, &routine)
        .map_err(|_| server_error())?;
    rows.into_iter()
        .map(|data| {
            serde_json::from_str::<StoredRun>(&data)
                .map(|r| RoutineRun {
                    id: r.id,
                    status: r.status,
                    summary: r.summary,
                    created_at: r.created_at,
                    finished_at: r.finished_at,
                    error: r.error,
                })
                .map_err(|_| server_error())
        })
        .collect()
}

fn cancel(state: &State, id: &str, routine: &str) -> Result<Value, Response<Body>> {
    let routine = decode(routine);
    let found = state
        .lock()
        .unwrap()
        .cancel_routine(id, &routine)
        .map_err(|_| server_error())?;
    if !found {
        return Err(missing_routine());
    }
    Ok(serde_json::json!({ "cancelled": true }))
}

fn missing_routine() -> Response<Body> {
    fail(StatusCode::NOT_FOUND, "not_found", "Routine not found.")
}

// peerHistory: the Go server replays peer deliveries; the Rust serve has no
// delivery writer yet, so a paired peer's history is always empty.
fn history(state: &State, query: Option<&str>, id: &str, peer: &str) -> Response<Body> {
    let (id, peer) = (decode(id), decode(peer));
    let found = {
        let store = state.lock().unwrap();
        store.profile(&id)
    };
    match found {
        Ok(Some(_)) => {}
        Ok(None) => return missing_agent(),
        Err(_) => return server_error(),
    }
    let peer_found = {
        let store = state.lock().unwrap();
        store.profile(&peer)
    };
    if peer_found.ok().flatten().is_none() {
        return missing_agent();
    }
    let before = match query.and_then(|query| {
        form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "before")
            .map(|(_, value)| value.into_owned())
    }) {
        Some(value) => match value.parse::<i64>() {
            Ok(before) if before >= 0 => before,
            _ => return fail(StatusCode::BAD_REQUEST, "cursor", "Invalid history cursor."),
        },
        None => 0,
    };
    let _ = before;
    read::json_reply("[]".to_owned())
}

#[derive(Serialize)]
struct MCPConnection {
    name: String,
    enabled: bool,
    hidden: bool,
    shared: bool,
}

fn mcp(
    state: &State,
    id: &str,
    include_hidden: bool,
) -> Result<Vec<MCPConnection>, Response<Body>> {
    let definition = state
        .lock()
        .unwrap()
        .definition_data(id)
        .map_err(|_| server_error())?
        .ok_or_else(missing_agent)?;
    let local: Vec<String> = serde_json::from_str::<Value>(&definition)
        .map(|value| {
            value
                .get("mcp")
                .and_then(Value::as_array)
                .map(|servers| {
                    servers
                        .iter()
                        .filter_map(|server| server.get("name").and_then(Value::as_str))
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        })
        .map_err(|_| server_error())?;
    let store = state.lock().unwrap();
    let shared = store.mcp_servers().map_err(|_| server_error())?;
    let bindings = store.mcp_bindings(id).map_err(|_| server_error())?;
    drop(store);
    let mut values: std::collections::BTreeMap<String, (bool, bool, bool)> =
        std::collections::BTreeMap::new();
    for name in shared {
        values.entry(name).or_default().2 = true;
    }
    for name in local {
        values.entry(name).or_default().0 = true;
    }
    for (name, enabled, hidden) in bindings {
        let value = values.entry(name).or_default();
        value.0 = enabled && !hidden;
        value.1 = hidden;
    }
    Ok(values
        .into_iter()
        .map(|(name, (enabled, hidden, shared))| MCPConnection {
            name,
            enabled,
            hidden,
            shared,
        })
        .filter(|value| include_hidden || !value.hidden)
        .collect())
}

#[derive(Serialize)]
struct MCPStatus {
    name: String,
    connected: bool,
    tools: Vec<String>,
}

// agentMCPStatus: Go probes each enabled connection with a session handshake.
// The Rust serve has no MCP client yet, so every connection reports the same
// shape Go produces when the probe fails: disconnected with no tools.
fn mcp_status(state: &State, id: &str) -> Result<Vec<MCPStatus>, Response<Body>> {
    Ok(mcp(state, id, false)?
        .into_iter()
        .filter(|value| value.enabled)
        .map(|value| MCPStatus {
            name: value.name,
            connected: false,
            tools: Vec::new(),
        })
        .collect())
}
