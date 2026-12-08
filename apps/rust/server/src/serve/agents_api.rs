use super::body::{self, Document, Element};
use super::provider::native_denial;
use crate::{Body, State, fail, read};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode, header};
use polymux_store::{
    AgentEdit, AnimationBlock, Avatar, CreateError, CredentialStore, Fallback, FallbackModel,
    McpError, McpServer, NewAgent, RoutineInput, WatchInput, WriteError,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

// Reads over stored agent state: the Go server answers these from the startup
// actor definitions and the proactivity, routine and MCP tables.
pub(super) enum Route<'a> {
    Create,
    SetAgent(&'a str),
    Configuration(&'a str),
    Proactivity(&'a str),
    CreateRoutine(&'a str),
    PatchRoutine(&'a str, &'a str),
    Routines(&'a str),
    Runs(&'a str, &'a str),
    Cancel(&'a str, &'a str),
    SetProactivity(&'a str),
    SetConfiguration(&'a str),
    SetAvatar(&'a str),
    History(&'a str, &'a str),
    MCP(&'a str),
    MCPStatus(&'a str),
    BindMCP(&'a str, &'a str),
    ServerList,
    SetupMCP,
}

impl Route<'_> {
    // The write routes as owned pieces, so the request can move into write().
    pub(super) fn write_target(&self) -> Option<Write> {
        match self {
            Route::Create => Some(Write::Add),
            Route::SetAgent(id) => Some(Write::Agent(decode(id))),
            Route::CreateRoutine(id) => Some(Write::Create(decode(id))),
            Route::PatchRoutine(id, routine) => Some(Write::Patch(decode(id), decode(routine))),
            Route::SetProactivity(id) => Some(Write::Proactivity(decode(id))),
            Route::SetConfiguration(id) => Some(Write::Configuration(decode(id))),
            Route::SetAvatar(id) => Some(Write::Avatar(decode(id))),
            Route::MCPStatus(id) => Some(Write::Status(decode(id))),
            Route::BindMCP(id, name) => Some(Write::Bind(decode(id), decode(name))),
            Route::SetupMCP => Some(Write::Setup),
            _ => None,
        }
    }
}

pub(super) enum Write {
    Add,
    Agent(String),
    Create(String),
    Patch(String, String),
    Proactivity(String),
    Configuration(String),
    Avatar(String),
    Status(String),
    Bind(String, String),
    Setup,
}

pub(super) fn parse<'a>(method: &Method, path: &'a str) -> Option<Route<'a>> {
    let parts: Vec<_> = path.split('/').collect();
    let id = match parts.as_slice() {
        ["", "agents"] => match *method {
            Method::POST => Route::Create,
            _ => return None,
        },
        ["", "agents", id] => match *method {
            Method::PATCH => Route::SetAgent(id),
            _ => return None,
        },
        ["", "agents", id, "configuration"] => match *method {
            Method::GET | Method::HEAD => Route::Configuration(id),
            Method::PATCH => Route::SetConfiguration(id),
            _ => return None,
        },
        ["", "agents", id, "avatar"] => match *method {
            Method::PATCH => Route::SetAvatar(id),
            _ => return None,
        },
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
        ["", "agents", id, "mcp", name] if *method == Method::PATCH => Route::BindMCP(id, name),
        ["", "mcp", "servers"] => match *method {
            Method::GET | Method::HEAD => Route::ServerList,
            Method::POST => Route::SetupMCP,
            _ => return None,
        },
        _ => return None,
    };
    Some(id)
}

impl Route<'_> {
    pub(super) fn reply(
        state: &State,
        turns: &crate::stop::Turns,
        query: Option<&str>,
        route: Route,
    ) -> Response<Body> {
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
            Route::Cancel(id, routine) => gate(state, id, |id| cancel(state, turns, &id, routine)),
            Route::History(id, peer) => history(state, query, id, peer),
            Route::MCP(id) => {
                let id = decode(id);
                let mut reply = value(move || inventory(state, &id, true));
                no_store(&mut reply);
                reply
            }
            Route::ServerList => {
                let mut reply = value(move || inventory(state, "", true));
                no_store(&mut reply);
                reply
            }
            Route::MCPStatus(_) => {
                // Go sets the header before the gate, so even a 404 carries it.
                let mut reply = server_error();
                no_store(&mut reply);
                reply
            }
            // The probe waits on the connections, so the read runs on the write side.
            Route::BindMCP(..)
            | Route::SetupMCP
            | Route::Create
            | Route::SetAgent(_)
            | Route::CreateRoutine(_)
            | Route::PatchRoutine(..)
            | Route::SetProactivity(_)
            | Route::SetConfiguration(_)
            | Route::SetAvatar(_) => server_error(),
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
    turns: &crate::stop::Turns,
    settings: &super::settings::Settings,
    secrets: &std::sync::Arc<std::sync::Mutex<CredentialStore>>,
    vault: &std::sync::Arc<std::sync::Mutex<polymux_vault::Store>>,
    data: &std::path::Path,
    target: Write,
    request: Request<Incoming>,
) -> Response<Body> {
    match target {
        Write::Add => create(state, settings, request).await,
        Write::Agent(id) => edit(state, settings, &id, request).await,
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
                status: None,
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
                    if !input.enabled
                        && let Ok(ids) = state.lock().unwrap().cancel_reviews(&id)
                    {
                        for run_id in ids {
                            turns.halt_run(&run_id);
                        }
                    }
                    // Go answers with the row as stored, not with what arrived.
                    value(|| proactivity(state, &id))
                }
            }
        }
        Write::Configuration(id) => {
            let mut reply = configure(state, &id, request).await;
            no_store(&mut reply);
            reply
        }
        Write::Avatar(id) => avatar(state, &id, request).await,
        // Go probes from the agent's session directory, falling back to its
        // own folder under the data directory; the Rust serve opens no
        // sessions, so it always uses that folder, existing or not.
        Write::Status(id) => {
            let workdir = data.join("agents").join(&id);
            let mut reply = mcp_status(state, secrets, vault, &id, &workdir).await;
            no_store(&mut reply);
            reply
        }
        Write::Bind(id, name) => bind_mcp(state, &id, &name, request).await,
        Write::Setup => setup_mcp(state, request).await,
    }
}

// Go's configureAgent: the browser gate, then the patch fields, then the
// actor; the answer is the configuration as stored, not as sent.
async fn configure(state: &State, id: &str, request: Request<Incoming>) -> Response<Body> {
    if ["origin", "sec-fetch-site"].into_iter().any(|name| {
        request
            .headers()
            .get(name)
            .is_some_and(|value| !value.is_empty())
    }) {
        return fail(
            StatusCode::FORBIDDEN,
            "native_only",
            "Use the Polymux app to manage settings and speech.",
        );
    }
    let patch = match body::object::<ConfigurationRequest>(request).await {
        Ok(patch) => patch,
        Err(reply) => return reply,
    };
    if patch.workspace.is_none() && patch.tools.is_none() && patch.skills.is_none() {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_configuration",
            "Choose a configuration field to update.",
        );
    }
    let workspace = match patch.workspace.as_deref().map(str::trim) {
        Some(value)
            if value.len() > 4096
                || value.contains(['\0', '\r', '\n'])
                || (!value.is_empty() && !value.starts_with('/')) =>
        {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_workspace",
                "Enter an absolute repository path on the server.",
            );
        }
        other => other,
    };
    if let Some(tools) = patch.tools.as_ref() {
        let mut seen = std::collections::HashSet::new();
        for tool in tools {
            if !["read", "write", "edit", "bash", "find", "ls"].contains(&tool.as_str())
                || !seen.insert(tool.as_str())
            {
                return fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_tools",
                    "Choose different supported command tools.",
                );
            }
        }
    }
    if let Some(skills) = patch.skills.as_ref() {
        if skills.len() > 64 {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_skills",
                "Choose up to sixty-four skill files.",
            );
        }
        let mut seen = std::collections::HashSet::new();
        for path in skills {
            if !path.starts_with('/')
                || path.len() > 2048
                || path.contains(['\0', '\r', '\n'])
                || !is_markdown(path)
                || !seen.insert(path.as_str())
            {
                return fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_skills",
                    "Choose different absolute Markdown skill paths.",
                );
            }
            if !std::fs::metadata(path).is_ok_and(|info| info.is_file()) {
                return fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_skills",
                    "A selected skill file is unavailable.",
                );
            }
        }
    }
    let listed = {
        let store = state.lock().unwrap();
        store.definition_data(id).map_err(drop).ok().flatten()
    };
    let Some(data) = listed else {
        return missing_agent();
    };
    // Go's actors hold only definitions that parsed at startup.
    if serde_json::from_str::<Value>(&data).is_err() {
        return missing_agent();
    }
    let saved = {
        let mut store = state.lock().unwrap();
        store.configure_agent(
            id,
            workspace,
            patch.tools.as_deref(),
            patch.skills.as_deref(),
        )
    };
    let Ok(Some(saved)) = saved else {
        return server_error();
    };
    match configuration_of(&saved) {
        Ok(value) => match polymux_settings::to_json(&value) {
            Some(json) => read::json_reply(json),
            None => server_error(),
        },
        Err(()) => server_error(),
    }
}

// Go's updateAvatar: the design must be whole, and the answer is the stored
// profile row with the new avatar woven in.
async fn avatar(state: &State, id: &str, request: Request<Incoming>) -> Response<Body> {
    let mut design = match body::object::<AvatarDesign>(request).await {
        Ok(design) => design,
        Err(reply) => return reply,
    };
    if !valid_avatar(&design) {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_avatar",
            "Choose a valid avatar and animation sequence.",
        );
    }
    if design.blocks.is_none() {
        design.blocks = Some(Vec::new());
    }
    let listed = {
        let store = state.lock().unwrap();
        store.definition_data(id).map_err(drop).ok().flatten()
    };
    let Some(data) = listed else {
        return missing_agent();
    };
    if serde_json::from_str::<Value>(&data).is_err() {
        return missing_agent();
    }
    let Some(text) = polymux_settings::to_json(&design) else {
        return server_error();
    };
    let saved = {
        let mut store = state.lock().unwrap();
        store.update_avatar(id, &text)
    };
    match saved {
        Ok(Some(agent)) => read::json_reply(agent),
        _ => server_error(),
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
    let data = state
        .lock()
        .unwrap()
        .definition_data(id)
        .map_err(|_| server_error())?
        .ok_or_else(missing_agent)?;
    configuration_of(&data).map_err(|()| server_error())
}

fn configuration_of(data: &str) -> Result<Configuration, ()> {
    #[derive(serde::Deserialize)]
    struct Stored {
        #[serde(default)]
        workspace: String,
        #[serde(default)]
        tools: Vec<String>,
        #[serde(default)]
        skills: Vec<String>,
    }
    let stored: Stored = serde_json::from_str(data).map_err(|_| ())?;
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

fn cancel(
    state: &State,
    turns: &crate::stop::Turns,
    id: &str,
    routine: &str,
) -> Result<Value, Response<Body>> {
    let routine = decode(routine);
    let ids = state
        .lock()
        .unwrap()
        .cancel_routine_with_runs(id, &routine)
        .map_err(|_| server_error())?;
    let Some(ids) = ids else {
        return Err(missing_routine());
    };
    for run_id in ids {
        turns.halt_run(&run_id);
    }
    Ok(serde_json::json!({ "cancelled": true }))
}

fn missing_routine() -> Response<Body> {
    fail(StatusCode::NOT_FOUND, "not_found", "Routine not found.")
}

// peerHistory: the explicit exchanges between two bots, newest first.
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
    let messages = {
        let store = state.lock().unwrap();
        store.peer_history(&id, &peer, before)
    };
    match messages {
        Ok(messages) => match polymux_settings::to_json(&messages) {
            Some(json) => read::json_reply(json),
            None => server_error(),
        },
        Err(_) => server_error(),
    }
}

// One agent's local MCP definitions, as the stored document holds them.
// Go decodes them leniently: unknown fields and absent fields fall back to
// zero values, and a document whose shape clashes fails the whole server,
// so a stored row is either whole here or the server never started.
fn local_servers(state: &State, id: &str) -> Result<Vec<McpServer>, Response<Body>> {
    let data = state
        .lock()
        .unwrap()
        .definition_data(id)
        .map_err(|_| server_error())?
        .ok_or_else(missing_agent)?;
    let Ok(definition) = serde_json::from_str::<Value>(&data) else {
        return Err(missing_agent());
    };
    let entries: Vec<McpServer> = match definition.get("mcp") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(entries)) => entries
            .iter()
            .filter_map(|entry| serde_json::from_value::<McpServer>(entry.clone()).ok())
            .collect(),
        Some(_) => return Err(missing_agent()),
    };
    Ok(entries)
}

// The shared registry; Go fails the request when a stored row is unreadable.
fn shared_map(state: &State) -> Option<Vec<McpServer>> {
    let rows = state.lock().unwrap().mcp_records().ok()?;
    rows.iter()
        .map(|row| serde_json::from_str::<McpServer>(&row.data).ok())
        .collect()
}

#[derive(Serialize)]
struct MCPConnection {
    name: String,
    enabled: bool,
    hidden: bool,
    shared: bool,
}

// mcpInventory merges the shared registry, one agent's own definitions and
// its bindings, in name order: a registry row starts shared, a local
// definition starts enabled, and a binding overwrites both flags.
fn inventory(
    state: &State,
    id: &str,
    include_hidden: bool,
) -> Result<Vec<MCPConnection>, Response<Body>> {
    #[derive(Default)]
    struct Entry {
        enabled: bool,
        hidden: bool,
        shared: bool,
    }
    let local = if id.is_empty() {
        Vec::new()
    } else {
        local_servers(state, id)?
    };
    let shared: Vec<String> = state
        .lock()
        .unwrap()
        .mcp_records()
        .map_err(|_| server_error())?
        .into_iter()
        .map(|record| record.name)
        .collect();
    let bindings: Vec<(String, bool, bool)> = if id.is_empty() {
        Vec::new()
    } else {
        state
            .lock()
            .unwrap()
            .mcp_bindings(id)
            .map_err(|_| server_error())?
    };
    let mut values: std::collections::BTreeMap<String, Entry> = std::collections::BTreeMap::new();
    for name in shared {
        values.insert(
            name,
            Entry {
                shared: true,
                ..Entry::default()
            },
        );
    }
    for server in local {
        values.entry(server.name).or_default().enabled = true;
    }
    for (name, enabled, hidden) in bindings {
        let entry = values.entry(name).or_default();
        entry.enabled = enabled && !hidden;
        entry.hidden = hidden;
    }
    Ok(values
        .into_iter()
        .filter(|(_, entry)| include_hidden || !entry.hidden)
        .map(|(name, entry)| MCPConnection {
            name,
            enabled: entry.enabled,
            hidden: entry.hidden,
            shared: entry.shared,
        })
        .collect())
}

#[derive(Serialize)]
struct MCPStatus {
    name: String,
    connected: bool,
    tools: Vec<String>,
}

// agentMCPStatus: an enabled connection carries either the shared setup, when
// a binding enables it, or the agent's own definition; each resolves and
// probes on its own, and a failure leaves it disconnected without tools.
async fn mcp_status(
    state: &State,
    secrets: &std::sync::Arc<std::sync::Mutex<CredentialStore>>,
    vault: &std::sync::Arc<std::sync::Mutex<polymux_vault::Store>>,
    id: &str,
    workdir: &std::path::Path,
) -> Response<Body> {
    let entries = match inventory(state, id, false) {
        Ok(entries) => entries,
        Err(reply) => return reply,
    };
    let bindings = match state.lock().unwrap().mcp_bindings(id) {
        Ok(bindings) => bindings,
        Err(_) => return server_error(),
    };
    let shared = match shared_map(state) {
        Some(servers) => servers,
        None => return server_error(),
    };
    let local = match local_servers(state, id) {
        Ok(servers) => servers,
        Err(reply) => return reply,
    };
    let mut statuses = Vec::new();
    for entry in entries.into_iter().filter(|entry| entry.enabled) {
        let bound = bindings
            .iter()
            .any(|(name, enabled, hidden)| *name == entry.name && *enabled && !*hidden);
        let config = if bound {
            shared.iter().find(|server| server.name == entry.name)
        } else {
            local.iter().find(|server| server.name == entry.name)
        };
        let tools = match config {
            Some(config) => {
                match resolve_headers(state, secrets, vault, id, &config.url, &config.headers) {
                    Some(headers) => probe_server(config, &headers, workdir).await,
                    None => None,
                }
            }
            None => None,
        };
        statuses.push(MCPStatus {
            name: entry.name,
            connected: tools.is_some(),
            tools: tools.unwrap_or_default(),
        });
    }
    match polymux_settings::to_json(&statuses) {
        Some(json) => read::json_reply(json),
        None => server_error(),
    }
}

fn resolve_headers(
    state: &State,
    secrets: &std::sync::Arc<std::sync::Mutex<CredentialStore>>,
    vault: &std::sync::Arc<std::sync::Mutex<polymux_vault::Store>>,
    agent_id: &str,
    endpoint: &str,
    headers: &Option<std::collections::BTreeMap<String, String>>,
) -> Option<std::collections::BTreeMap<String, String>> {
    let mut out = std::collections::BTreeMap::new();
    let Some(map) = headers else {
        return Some(out);
    };
    // One filled value per reference, so a recovery code is spent once.
    let mut filled = std::collections::HashMap::new();
    for (k, raw) in map {
        let value = fill_secret_refs(raw, &mut filled, |reference| match reference {
            Reference::Secret(name) => {
                let url = url::Url::parse(endpoint).ok()?;
                let host = url.host_str()?;
                let origin = match url.port() {
                    Some(port) => format!("{}://{host}:{port}", url.scheme()),
                    None => format!("{}://{host}", url.scheme()),
                };
                let store = state.lock().unwrap();
                let mut creds = secrets.lock().unwrap();
                let cred = creds.get(&store, agent_id, name).ok()?;
                cred.allows(&origin).then(|| cred.value.to_string())
            }
            Reference::Vault(id, field) => {
                let origin = polymux_vault::origin(endpoint).ok()?;
                tokio::task::block_in_place(|| vault.lock().unwrap().values(id, &origin, &[field]))
                    .ok()?
                    .remove(field)
            }
        })?;
        out.insert(k.clone(), value);
    }
    Some(out)
}

enum Reference<'a> {
    Secret(&'a str),
    Vault(&'a str, &'a str),
}

// Go's secretRef: {{secret:name}} or {{vault:id:field}}. Other braces stay as
// written, and a half-formed reference of either kind refuses the whole value.
fn fill_secret_refs(
    input: &str,
    filled: &mut std::collections::HashMap<String, String>,
    mut value: impl FnMut(Reference<'_>) -> Option<String>,
) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("{{") {
        let found = rest[pos + 2..].find("}}").and_then(|end| {
            let token = &rest[pos + 2..pos + 2 + end];
            let mut parts = token.split(':');
            let kind = parts.next()?;
            let name = parts.next()?;
            let field = parts.next();
            let named = (1..=128).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            let fielded = field.is_none_or(|field| {
                (1..=64).contains(&field.len()) && field.bytes().all(|b| b.is_ascii_alphabetic())
            });
            (matches!(kind, "secret" | "vault") && named && fielded && parts.next().is_none())
                .then_some((kind, name, field, pos + end + 4))
        });
        let Some((kind, name, field, after)) = found else {
            // Not a reference here; one may still start at the next brace.
            out.push_str(&rest[..pos + 1]);
            rest = &rest[pos + 1..];
            continue;
        };
        out.push_str(&rest[..pos]);
        let whole = &rest[pos..after];
        if !filled.contains_key(whole) {
            let reference = match (kind, field) {
                ("secret", None) => Reference::Secret(name),
                ("vault", Some(field)) => Reference::Vault(name, field),
                _ => return None,
            };
            filled.insert(whole.to_owned(), value(reference)?);
        }
        out.push_str(&filled[whole]);
        rest = &rest[after..];
    }
    out.push_str(rest);
    Some(out)
}

/// Go's `effectiveMCP`: the connections a turn sees. The bot's own definitions
/// come first, a binding that is hidden or off removes one, an enabled binding
/// takes the shared setup, and an enabled binding naming nothing is Go's
/// `ErrMCPUnknown`. The result is sorted by name.
pub(crate) fn effective_mcp(state: &State, id: &str) -> Option<Vec<McpServer>> {
    scope(state, id)?.ok()
}

/// The bot's own connections when an enabled binding names nothing, which is
/// when Go's `effectiveMCP` fails the turn with `ErrMCPUnknown`.
pub(crate) fn unknown_binding(state: &State, id: &str) -> Option<Vec<McpServer>> {
    scope(state, id)?.err()
}

/// The scope, or the local connections when a binding is unknown; `None` when the
/// stored rows cannot be read.
fn scope(state: &State, id: &str) -> Option<Result<Vec<McpServer>, Vec<McpServer>>> {
    let local = local_servers(state, id).ok()?;
    let own = local.clone();
    let bindings = state.lock().unwrap().mcp_bindings(id).ok()?;
    let shared = shared_map(state)?;
    let mut selected: std::collections::BTreeMap<String, McpServer> = local
        .into_iter()
        .map(|server| (server.name.clone(), server))
        .collect();
    for (name, enabled, hidden) in bindings {
        if hidden || !enabled {
            selected.remove(&name);
        } else if let Some(server) = shared.iter().find(|server| server.name == name) {
            selected.insert(name, server.clone());
        } else if !selected.contains_key(&name) {
            return Some(Err(own));
        }
    }
    Some(Ok(selected.into_values().collect()))
}

/// The headers a connection sends, filled one by one: a header that cannot be filled is left out, and the server
/// decides whether it still answers, as in Go.
pub(crate) fn filled_headers(
    state: &State,
    secrets: &std::sync::Arc<std::sync::Mutex<CredentialStore>>,
    vault: &std::sync::Arc<std::sync::Mutex<polymux_vault::Store>>,
    id: &str,
    config: &McpServer,
) -> std::collections::BTreeMap<String, String> {
    let mut headers = std::collections::BTreeMap::new();
    for (name, value) in config.headers.iter().flatten() {
        let one = Some(std::collections::BTreeMap::from([(
            name.clone(),
            value.clone(),
        )]));
        if let Some(filled) = resolve_headers(state, secrets, vault, id, &config.url, &one) {
            headers.extend(filled);
        }
    }
    headers
}

/// Go's `connectMCP` as a session open sees it: every connection must answer its
/// handshake and tool listing, or the session is degraded and is not reused.
pub(crate) async fn mcp_reachable(
    state: &State,
    secrets: &std::sync::Arc<std::sync::Mutex<CredentialStore>>,
    vault: &std::sync::Arc<std::sync::Mutex<polymux_vault::Store>>,
    id: &str,
    servers: &[McpServer],
    workdir: &std::path::Path,
) -> bool {
    for config in servers {
        // A header that cannot be filled is left out, and the server decides whether it
        // still answers, as in Go.
        let mut headers = std::collections::BTreeMap::new();
        for (name, value) in config.headers.iter().flatten() {
            let one = Some(std::collections::BTreeMap::from([(
                name.clone(),
                value.clone(),
            )]));
            if let Some(filled) = resolve_headers(state, secrets, vault, id, &config.url, &one) {
                headers.extend(filled);
            }
        }
        if probe_server(config, &headers, workdir).await.is_none() {
            return false;
        }
    }
    true
}

// Go's agentruntime.ProbeMCP: session handshake + tool listing over stdio or Streamable HTTP.
async fn probe_server(
    config: &McpServer,
    headers: &std::collections::BTreeMap<String, String>,
    workdir: &std::path::Path,
) -> Option<Vec<String>> {
    if !config.url.is_empty() {
        return tokio::time::timeout(
            std::time::Duration::from_secs(30),
            probe_http(config, headers),
        )
        .await
        .ok()?;
    }
    if config.command.is_empty() {
        return None;
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        probe_stdio(config, workdir),
    )
    .await
    .ok()?
}

fn valid_initialize(result: &Value) -> Option<&str> {
    let version = result.get("protocolVersion").and_then(Value::as_str)?;
    if !result.get("capabilities").is_some_and(Value::is_object)
        || !result
            .get("serverInfo")
            .is_some_and(|info| info.get("name").is_some_and(Value::is_string))
        || !result
            .get("serverInfo")
            .is_some_and(|info| info.get("version").is_some_and(Value::is_string))
        || result
            .get("instructions")
            .is_some_and(|value| !value.is_string())
        || !SUPPORTED_VERSIONS.contains(&version)
    {
        return None;
    }
    Some(version)
}

async fn probe_http(
    config: &McpServer,
    headers: &std::collections::BTreeMap<String, String>,
) -> Option<Vec<String>> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let init_req = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": SUPPORTED_VERSIONS[0], "capabilities": {},
                    "clientInfo": {"name": "Polymux", "version": "0.1"}}
    })
    .to_string();
    let (init_result, session_id) =
        mcp_http_rpc(&client, &config.url, headers, None, None, 1, init_req).await?;
    let protocol = valid_initialize(&init_result)?.to_owned();
    // Send notifications/initialized (202/200/204 accepted).
    let mut notify = client
        .post(&config.url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", &protocol);
    if let Some(sid) = &session_id {
        notify = notify.header("Mcp-Session-Id", sid);
    }
    for (k, v) in headers {
        notify = notify.header(k.as_str(), v.as_str());
    }
    let notify_resp = notify
        .body(
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
                .to_string(),
        )
        .send()
        .await
        .ok()?;
    if !notify_resp.status().is_success() {
        return None;
    }
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    for id in 2..=1001i64 {
        let req_body = match &cursor {
            Some(c) => serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/list",
                "params": {"cursor": c}
            }),
            None => serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/list"}),
        }
        .to_string();
        let (result, _) = mcp_http_rpc(
            &client,
            &config.url,
            headers,
            session_id.as_deref(),
            Some(&protocol),
            id,
            req_body,
        )
        .await?;
        let Some(Value::Array(page)) = result.get("tools") else {
            return None;
        };
        for item in page {
            let name = item.get("name").and_then(Value::as_str)?;
            if !hidden_tool(name, config.native_only) {
                tools.push(name.to_owned());
            }
        }
        match result.get("nextCursor").and_then(Value::as_str) {
            Some(next) if !next.is_empty() => {
                if seen.iter().any(|past| past == next) || seen.len() >= 1000 {
                    return None;
                }
                seen.push(next.to_owned());
                cursor = Some(next.to_owned());
            }
            _ => break,
        }
    }
    if let Some(sid) = &session_id {
        let mut del = client
            .delete(&config.url)
            .header("Mcp-Session-Id", sid)
            .header("MCP-Protocol-Version", &protocol);
        for (k, v) in headers {
            del = del.header(k.as_str(), v.as_str());
        }
        let _ = del.send().await;
    }
    Some(tools)
}

async fn mcp_http_rpc(
    client: &reqwest::Client,
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    session_id: Option<&str>,
    protocol: Option<&str>,
    id: i64,
    body: String,
) -> Option<(Value, Option<String>)> {
    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");
    if let Some(sid) = session_id {
        req = req.header("Mcp-Session-Id", sid);
    }
    if let Some(ver) = protocol {
        req = req.header("MCP-Protocol-Version", ver);
    }
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.body(body).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let returned_sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("text/event-stream"));
    let bytes = resp.bytes().await.ok()?;
    let result = if is_sse {
        parse_sse_rpc(&bytes, id)?
    } else {
        let msg: Value = serde_json::from_slice(&bytes).ok()?;
        extract_rpc_result(msg, id)?
    };
    Some((result, returned_sid))
}

fn parse_sse_rpc(bytes: &[u8], id: i64) -> Option<Value> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut data_lines: Vec<&str> = Vec::new();
    for line in text.lines().chain(std::iter::once("")) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if !data_lines.is_empty() {
                let joined = data_lines.join("\n");
                data_lines.clear();
                if let Ok(msg) = serde_json::from_str::<Value>(&joined)
                    && let Some(res) = extract_rpc_result(msg, id)
                {
                    return Some(res);
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    None
}

fn extract_rpc_result(message: Value, id: i64) -> Option<Value> {
    if let Value::Array(items) = message {
        for item in items {
            if let Some(res) = extract_rpc_result(item, id) {
                return Some(res);
            }
        }
        return None;
    }
    if message.get("id").and_then(Value::as_i64) != Some(id) {
        return None;
    }
    if message.get("error").is_some() {
        return None;
    }
    message.get("result").cloned()
}

const SUPPORTED_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

// One JSON-RPC message per line, as Go's stdio transport frames them.
async fn send(
    stdin: &mut tokio::process::ChildStdin,
    text: String,
) -> Result<(), tokio::io::Error> {
    use tokio::io::AsyncWriteExt;
    stdin.write_all(text.as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await
}

async fn probe_stdio(config: &McpServer, workdir: &std::path::Path) -> Option<Vec<String>> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;
    let mut child = Command::new(&config.command)
        .args(config.args.iter())
        .current_dir(workdir)
        .env_clear()
        .envs(config.env.iter().flatten())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let stdout = BufReader::new(child.stdout.take()?);
    let mut lines = stdout.lines();
    let initialize = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": SUPPORTED_VERSIONS[0], "capabilities": {},
                    "clientInfo": {"name": "Polymux", "version": "0.1"}}
    })
    .to_string();
    send(&mut stdin, initialize).await.ok()?;
    let result = loop {
        let line = lines.next_line().await.ok().flatten()?;
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if message.get("id").and_then(Value::as_i64) != Some(1) {
            continue;
        }
        if message.get("error").is_some() {
            let _ = child.start_kill();
            return None;
        }
        break message.get("result").cloned()?;
    };
    // Go's validateInitializeResult, and the version list the client accepts.
    if result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .is_none()
        || !result.get("capabilities").is_some_and(Value::is_object)
        || !result
            .get("serverInfo")
            .is_some_and(|info| info.get("name").is_some_and(Value::is_string))
        || !result
            .get("serverInfo")
            .is_some_and(|info| info.get("version").is_some_and(Value::is_string))
        || result
            .get("instructions")
            .is_some_and(|value| !value.is_string())
        || !result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .is_some_and(|version| SUPPORTED_VERSIONS.contains(&version))
    {
        let _ = child.start_kill();
        return None;
    }
    send(
        &mut stdin,
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
    )
    .await
    .ok()?;
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    for id in 2..=1001i64 {
        let request = match &cursor {
            Some(cursor) => serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/list",
                "params": {"cursor": cursor}
            }),
            None => serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/list"}),
        };
        send(&mut stdin, request.to_string()).await.ok()?;
        let result = loop {
            let line = lines.next_line().await.ok().flatten()?;
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message.get("id").and_then(Value::as_i64) != Some(id) {
                continue;
            }
            if message.get("error").is_some() {
                let _ = child.start_kill();
                return None;
            }
            break message.get("result").cloned()?;
        };
        let page = match result.get("tools") {
            Some(Value::Array(items)) => items,
            _ => {
                let _ = child.start_kill();
                return None;
            }
        };
        for item in page {
            let Some(name) = item.get("name").and_then(Value::as_str) else {
                let _ = child.start_kill();
                return None;
            };
            if !hidden_tool(name, config.native_only) {
                tools.push(name.to_owned());
            }
        }
        match result.get("nextCursor").and_then(Value::as_str) {
            Some(next) if !next.is_empty() => {
                if seen.iter().any(|past| past == next) || seen.len() >= 1000 {
                    let _ = child.start_kill();
                    return None;
                }
                seen.push(next.to_owned());
                cursor = Some(next.to_owned());
            }
            _ => break,
        }
    }
    let _ = child.start_kill();
    Some(tools)
}

// MCPServer.allows: a native-only connection hides the browser tools.
fn hidden_tool(name: &str, native_only: bool) -> bool {
    native_only && (name == "get_browser_state" || name == "page" || name.starts_with("browser_"))
}

// The setup request as Go decodes it: strict, and it never carries env or
// headers so inline credentials are refused as unknown fields.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetupRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    native_only: Option<bool>,
    #[serde(default)]
    read_only: bool,
}

// POST /mcp/servers: register one shared server, keeping the stored env or
// headers when the update repeats the same command or URL without new ones.
async fn setup_mcp(state: &State, request: Request<Incoming>) -> Response<Body> {
    if let Some(denied) = native_denial(&request) {
        return denied;
    }
    let input = match body::object::<SetupRequest>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let mut config = McpServer {
        name: input.name,
        url: input.url,
        command: input.command,
        args: input.args,
        env: None,
        headers: None,
        native_only: false,
        read_only: input.read_only,
    };
    if !valid_mcp(&config) {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_mcp",
            "Choose a simple name and one MCP endpoint or executable without inline credentials.",
        );
    }
    let records = match state.lock().unwrap().mcp_records() {
        Ok(records) => records,
        Err(_) => return server_error(),
    };
    for record in records.iter().filter(|record| record.name == config.name) {
        let old: McpServer = match serde_json::from_str(&record.data) {
            Ok(old) => old,
            Err(_) => return server_error(),
        };
        if !config.command.is_empty() && config.command == old.command && config.env.is_none() {
            config.env = old.env.clone();
        }
        if !config.url.is_empty() && config.url == old.url && config.headers.is_none() {
            config.headers = old.headers.clone();
        }
        if input.native_only.is_none() {
            config.native_only = old.native_only;
        }
    }
    if let Some(native_only) = input.native_only {
        config.native_only = native_only;
    }
    let Some(record) = polymux_settings::to_json(&config) else {
        return server_error();
    };
    let stored = {
        let mut store = state.lock().unwrap();
        store.register_mcp(&config.name, &record, None, None)
    };
    if let Err(error) = stored {
        return mcp_failure(error);
    }
    let Some(json) = polymux_settings::to_json(&MCPConnection {
        name: config.name,
        enabled: false,
        hidden: false,
        shared: true,
    }) else {
        return server_error();
    };
    read::json_reply(json)
}

// The bind patch as Go decodes it: strict, and at least one field must come.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BindPatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    hidden: Option<bool>,
}

// PATCH /agents/{id}/mcp/{name}: update one binding and answer with the
// agent's inventory, as Go's bindMCP does.
async fn bind_mcp(
    state: &State,
    id: &str,
    name: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    if let Some(denied) = native_denial(&request) {
        return denied;
    }
    let patch = match body::object::<BindPatch>(request).await {
        Ok(patch) => patch,
        Err(reply) => return reply,
    };
    if patch.enabled.is_none() && patch.hidden.is_none() {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_mcp",
            "Choose an MCP visibility field to update.",
        );
    }
    let local = match local_servers(state, id) {
        Ok(servers) => servers,
        Err(reply) => return reply,
    };
    let legacy = local.iter().any(|server| server.name == name);
    let stored = {
        let mut store = state.lock().unwrap();
        store.bind_mcp(id, name, patch.enabled, patch.hidden, legacy)
    };
    if let Err(error) = stored {
        return mcp_failure(error);
    }
    match inventory(state, id, true) {
        Ok(items) => match polymux_settings::to_json(&items) {
            // Go's bindMCP answers without the cache header the GET routes set.
            Some(json) => read::json_reply(json),
            None => server_error(),
        },
        Err(reply) => reply,
    }
}

// Go's mcpError: the store's refusals, and any other failure is the 500.
fn mcp_failure(error: polymux_store::McpWriteError) -> Response<Body> {
    match error {
        polymux_store::McpWriteError::Failed(_) => server_error(),
        polymux_store::McpWriteError::Refused(McpError::Hidden) => fail(
            StatusCode::FORBIDDEN,
            "mcp_hidden",
            "This connection is hidden from the agent.",
        ),
        polymux_store::McpWriteError::Refused(McpError::Unknown) => fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "MCP connection not found.",
        ),
        polymux_store::McpWriteError::Refused(McpError::Limit) => fail(
            StatusCode::CONFLICT,
            "mcp_limit",
            "You can configure up to sixty-four MCP connections.",
        ),
    }
}

// validateMCP: the name, one endpoint or executable, and every size limit.
fn valid_mcp(config: &McpServer) -> bool {
    let bounded = |text: &str, limit: usize| text.len() <= limit;
    if !valid_mcp_name(&config.name) || (config.url.is_empty() == config.command.is_empty()) {
        return false;
    }
    if !bounded(&config.command, 2048)
        || config.command.contains(['\x00', '\r', '\n'])
        || config.args.len() > 32
    {
        return false;
    }
    if config
        .args
        .iter()
        .any(|arg| !bounded(arg, 2048) || arg.contains('\x00'))
    {
        return false;
    }
    if !config.url.is_empty() {
        let Ok(parsed) = url::Url::parse(&config.url) else {
            return false;
        };
        if parsed.host_str().unwrap_or_default().is_empty()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || !bounded(&config.url, 2048)
            || !matches!(parsed.scheme(), "http" | "https")
        {
            return false;
        }
    }
    let headers = config.headers.clone().unwrap_or_default();
    let env = config.env.clone().unwrap_or_default();
    if headers.len() > 16
        || !headers.is_empty() && config.url.is_empty()
        || env.len() > 32
        || !env.is_empty() && config.command.is_empty()
    {
        return false;
    }
    if env.iter().any(|(name, value)| {
        !valid_env_name(name) || !bounded(value, 4096) || value.contains('\x00')
    }) {
        return false;
    }
    headers.iter().all(|(name, value)| {
        valid_header(name) && bounded(value, 4096) && !value.contains(['\r', '\n', '\x00'])
    })
}

// Go's mcpName: ^[A-Za-z][A-Za-z0-9-]{0,63}$
fn valid_mcp_name(name: &str) -> bool {
    let mut marks = name.chars();
    let Some(first) = marks.next() else {
        return false;
    };
    name.len() <= 64
        && first.is_ascii_alphabetic()
        && marks.all(|mark| mark.is_ascii_alphanumeric() || mark == '-')
}

// Go's envName: ^[A-Za-z_][A-Za-z0-9_]{0,127}$
fn valid_env_name(name: &str) -> bool {
    let mut marks = name.chars();
    let Some(first) = marks.next() else {
        return false;
    };
    name.len() <= 128
        && (first.is_ascii_alphabetic() || first == '_')
        && marks.all(|mark| mark.is_ascii_alphanumeric() || mark == '_')
}

// Go's validHeader: a non-empty RFC 7230 token, all ASCII.
fn valid_header(name: &str) -> bool {
    const TOKEN: &str =
        "!#$%&'*+-.^_`|~0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    !name.is_empty() && name.chars().all(|mark| TOKEN.contains(mark))
}

// contract.ConfigurationPatch as the route decodes it: absent and null are
// both no field, exactly as Go's nil slices read.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigurationRequest {
    workspace: Option<String>,
    tools: Option<Vec<String>>,
    skills: Option<Vec<String>>,
}

// contract.AvatarDesign, serialized in Go's field order and float form.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct AvatarDesign {
    shape: String,
    color: String,
    expression: String,
    follow_cursor: bool,
    animates: bool,
    play_sequence: bool,
    blocks: Option<Vec<AvatarBlock>>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
struct AvatarBlock {
    id: String,
    state: String,
    #[serde(serialize_with = "duration_json")]
    duration: f64,
}

fn duration_json<S: serde::Serializer>(duration: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    serde_json::value::RawValue::from_string(polymux_store::float_text(*duration))
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

// filepath.Ext == ".md"
fn is_markdown(path: &str) -> bool {
    let name = &path[path.rfind('/').map_or(0, |index| index + 1)..];
    name.rfind('.').is_some_and(|dot| &name[dot..] == ".md")
}

// validAvatar with Go's shape, colour, expression and duration tables.
fn valid_avatar(design: &AvatarDesign) -> bool {
    if !SHAPES.contains(&design.shape.as_str())
        || !COLORS.contains(&design.color.as_str())
        || !EXPRESSIONS.contains(&design.expression.as_str())
        || design
            .blocks
            .as_ref()
            .is_some_and(|blocks| blocks.len() > 200)
    {
        return false;
    }
    let mut ids = std::collections::HashSet::new();
    for block in design.blocks.iter().flatten() {
        let Some(minimum) = DURATIONS
            .iter()
            .find(|(state, _)| *state == block.state.as_str())
            .map(|(_, minimum)| *minimum)
        else {
            return false;
        };
        if block.id.trim().is_empty()
            || block.id.len() > 128
            || !ids.insert(block.id.as_str())
            || !(minimum <= block.duration && block.duration <= 10.0)
        {
            return false;
        }
    }
    true
}

const SHAPES: &[&str] = &[
    "cercle",
    "galet",
    "squircle",
    "capsule",
    "triangle",
    "hexagone",
    "nuage",
    "goutte",
    "star",
    "clover",
    "flower",
    "burst",
    "pentagon",
    "square",
    "sparkle",
    "heart",
    "tablet",
    "wedge",
    "house",
    "pumpkin",
    "apple",
    "pear",
    "strawberry",
    "bun",
    "toast",
    "cupcake",
    "cat",
    "dog",
    "bear",
    "rabbit",
    "fox",
    "hamster",
    "capybara",
    "otter",
    "pig",
    "deer",
    "sheep",
    "alpaca",
    "cow",
    "squirrel",
    "tiger",
    "lion",
    "hedgehog",
    "seal",
    "beaver",
    "guinea_pig",
    "chinchilla",
    "ferret",
    "monkey",
    "chick",
    "duck",
    "penguin",
    "owl",
    "parrot",
    "goose",
    "whale",
    "bull",
    "moon",
    "wave",
    "blossom",
    "gumdrop",
    "peanut",
    "saucer",
    "beacon",
    "plus",
    "magnet",
    "acorn",
    "pebbles",
    "cushion",
    "ring",
    "gem",
    "banana",
    "carrot",
    "pizza",
    "sushi",
    "ice_cream",
    "sun",
    "leaf",
    "tree",
    "cactus",
    "mushroom",
    "mountain",
    "volcano",
    "rainbow",
    "snowflake",
    "rocket",
    "robot",
    "camera",
    "clock",
    "key",
    "bell",
    "book",
    "teapot",
    "lemon",
    "orange_fruit",
    "watermelon",
    "avocado",
    "cherry",
    "cookie",
    "cheese",
    "egg",
    "candy",
    "donut",
    "tulip",
    "rose",
    "sprout",
    "fern",
    "pinecone",
    "shell",
    "coral",
    "crystal",
    "comet",
    "planet",
    "mug",
    "lantern",
    "gift",
    "pencil",
    "paintbrush",
    "umbrella",
    "backpack",
    "headphones",
    "guitar",
    "telescope",
];

const COLORS: &[&str] = &[
    "encre",
    "brun",
    "rouge",
    "orange",
    "ambre",
    "vert",
    "turquoise",
    "bleu",
    "violet",
    "rose",
    "gris",
    "creme",
];

const EXPRESSIONS: &[&str] = &[
    "neutre",
    "attentif",
    "surpris",
    "excite",
    "heureux",
    "hilare",
    "colere",
    "triste",
    "effraye",
    "mefiant",
    "confus",
    "curieux",
    "fier",
    "timide",
    "blase",
    "somnolent",
];

const DURATIONS: &[(&str, f64)] = &[
    ("idle", 0.6),
    ("thinking", 0.6),
    ("wink", 0.6),
    ("wide", 0.6),
    ("alert", 2.0),
    ("notify", 0.6),
    ("exclaim", 0.6),
    ("sleep", 0.6),
    ("egg", 0.6),
    ("hexagon", 0.6),
    ("play", 0.6),
    ("orbit", 2.5),
    ("burst", 2.4),
    ("comet", 2.4),
    ("swirl", 1.3),
];

// Go's editAgent: the profile size gates, the workspace, reasoning and the
// provider/model pair, then the actor; the answer is the saved profile and
// the prompt the editor should show.
async fn edit(
    state: &State,
    settings: &super::settings::Settings,
    id: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    let patch = match body::object::<AgentRequest>(request).await {
        Ok(patch) => patch,
        Err(reply) => return reply,
    };
    if patch
        .name
        .as_ref()
        .is_some_and(|name| name.trim().is_empty() || name.len() > 128)
        || patch.role.as_ref().is_some_and(|role| role.len() > 256)
        || patch
            .prompt
            .as_ref()
            .is_some_and(|prompt| prompt.len() > 64000)
    {
        return invalid_profile();
    }
    let workspace = patch.workspace.as_deref().map(str::trim);
    if workspace
        .is_some_and(|path| !path.is_empty() && (path.len() > 4096 || !path.starts_with('/')))
    {
        return invalid_profile();
    }
    if patch
        .reasoning
        .as_ref()
        .is_some_and(|level| !valid_reasoning(level))
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_agent",
            "Choose a valid reasoning level.",
        );
    }
    if patch.model.is_none() != patch.provider.is_none() {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_agent",
            "Choose a provider and model together.",
        );
    }
    if let Some(model) = patch.model.as_deref() {
        let provider = patch.provider.as_deref().unwrap_or_default();
        // An empty provider and model together leave the bot Not set.
        if !(model.is_empty() && provider.is_empty())
            && (model.trim().is_empty()
                || model.len() > 256
                || provider.len() > 128
                || model.contains(['\0', '\r', '\n'])
                || (!provider.is_empty() && !enabled_model(settings, provider, model))
                || (provider.is_empty() && !fallback()))
        {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_agent",
                "Choose an available model for this bot.",
            );
        }
    }
    // Go's actors hold only definitions that parsed at startup.
    let listed = {
        let store = state.lock().unwrap();
        store.definition_data(id).map_err(drop).ok().flatten()
    };
    let Some(data) = listed else {
        return missing_agent();
    };
    let Ok(listed) = serde_json::from_str::<Listed>(&data) else {
        return missing_agent();
    };
    if let Some(fallback) = patch.fallback.as_ref() {
        let current = listed.agent.fallback.and_then(|current| current.models);
        if !valid_fallback(settings, fallback, current.as_ref()) {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_agent",
                "Choose available fallback models.",
            );
        }
    }
    let default_prompt = crate::read::DEFAULT_PROMPT.trim_end_matches('\n');
    let (shown, prompt) = match patch.prompt.as_deref() {
        // Echo what was saved, so a cleared editor stays clear; the default
        // stores as nothing so the bot keeps following later changes to it.
        Some(raw) => {
            let shown = raw.trim().to_owned();
            let stored = if shown == default_prompt {
                String::new()
            } else {
                shown.clone()
            };
            (shown, Some(stored))
        }
        None => {
            let shown = if listed.prompt.trim().is_empty() {
                default_prompt.to_owned()
            } else {
                listed.prompt.clone()
            };
            (shown, None)
        }
    };
    let saved = {
        let mut store = state.lock().unwrap();
        store.edit_agent(
            id,
            AgentEdit {
                name: patch.name.as_deref(),
                role: patch.role.as_deref(),
                prompt: prompt.as_deref(),
                workspace,
                provider: patch.provider.as_deref(),
                model: patch.model.as_deref(),
                reasoning: patch.reasoning.as_deref(),
                fallback: patch.fallback.map(|fallback| Fallback {
                    mode: fallback.mode,
                    // Go copies the list, which also turns a missing one into empty.
                    models: Some(
                        fallback
                            .models
                            .unwrap_or_default()
                            .into_iter()
                            .map(|model| FallbackModel {
                                provider: model.provider,
                                model: model.model,
                                reasoning: model.reasoning,
                            })
                            .collect(),
                    ),
                }),
                avatar: None,
                task_delegation: None,
            },
        )
    };
    match saved {
        Ok(Some(agent)) => profile_reply(&agent, &shown),
        Ok(None) => missing_agent(),
        Err(_) => server_error(),
    }
}

fn profile_reply(agent: &str, prompt: &str) -> Response<Body> {
    #[derive(Serialize)]
    struct Profile<'a> {
        agent: &'a RawValue,
        prompt: &'a str,
    }
    let Ok(agent) = RawValue::from_string(agent.to_owned()) else {
        return server_error();
    };
    let Some(json) = polymux_settings::to_json(&Profile {
        agent: &agent,
        prompt,
    }) else {
        return server_error();
    };
    read::json_reply(json)
}

fn invalid_profile() -> Response<Body> {
    fail(
        StatusCode::BAD_REQUEST,
        "invalid_agent",
        "Invalid agent profile.",
    )
}

// settings.ValidReasoning.
fn valid_reasoning(level: &str) -> bool {
    matches!(
        level,
        "" | "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
}

// server.fallback: no runtime factory implements Fallback() bool, so the
// endpoint always serves bots that name no provider.
fn fallback() -> bool {
    true
}

// Server.enabledModel over the settings provider list.
fn enabled_model(settings: &super::settings::Settings, provider: &str, model: &str) -> bool {
    settings.store.providers().iter().any(|candidate| {
        candidate.id == provider
            && usable(candidate)
            && candidate.models.0.iter().flatten().any(|item| {
                item.id == model
                    && item.enabled
                    && !item.tags.0.iter().flatten().any(|tag| {
                        matches!(tag.as_str(), "image-gen" | "video-gen" | "tts" | "stt")
                    })
            })
    })
}

// providers.Usable: enabled, with a connection (an older provider is its own).
fn usable(provider: &polymux_settings::Provider) -> bool {
    if !provider.enabled {
        return false;
    }
    let Some(connections) = provider.connections.0.as_ref() else {
        return true;
    };
    connections.is_empty() || connections.iter().any(|connection| connection.enabled)
}

// server.validFallback: a known mode, at most eight models, and each one new,
// at a valid reasoning level, and still served or merely listed.
fn valid_fallback(
    settings: &super::settings::Settings,
    next: &FallbackRequest,
    current: Option<&Vec<ListedModel>>,
) -> bool {
    if !matches!(next.mode.as_str(), "auto" | "custom" | "off") {
        return false;
    }
    let models = next.models.as_deref().unwrap_or_default();
    if models.len() > 8 {
        return false;
    }
    models.iter().enumerate().all(|(index, model)| {
        let same = |other: &FallbackModelRequest| {
            other.provider == model.provider && other.model == model.model
        };
        let same_listed =
            |other: &ListedModel| other.provider == model.provider && other.model == model.model;
        let duplicate = models[..index].iter().any(same);
        let listed = current.is_some_and(|list| list.iter().any(same_listed));
        !duplicate
            && valid_reasoning(&model.reasoning)
            && (listed || enabled_model(settings, &model.provider, &model.model))
    })
}

// contract.UpdateAgentRequest plus the workspace field this route carries.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct AgentRequest {
    name: Option<String>,
    role: Option<String>,
    prompt: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    reasoning: Option<String>,
    fallback: Option<FallbackRequest>,
    workspace: Option<String>,
}

// contract.AgentFallback: Go reads a null text field as its zero value.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct FallbackRequest {
    #[serde(deserialize_with = "nul")]
    mode: String,
    models: Option<Vec<FallbackModelRequest>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct FallbackModelRequest {
    #[serde(deserialize_with = "nul")]
    provider: String,
    #[serde(deserialize_with = "nul")]
    model: String,
    #[serde(deserialize_with = "nul")]
    reasoning: String,
}

fn nul<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

// The stored fields a patch compares against: the prompt and the listed
// fallback models.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Listed {
    prompt: String,
    agent: ListedAgent,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ListedAgent {
    fallback: Option<CurrentFallback>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CurrentFallback {
    models: Option<Vec<ListedModel>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ListedModel {
    provider: String,
    model: String,
}

// Go's createAgent: a nameless bot picks a friendly name, the profile sizes
// and the avatar gate the request, the model ladder defaults to the settings
// pick, and the created bot answers with its stored profile.
async fn create(
    state: &State,
    settings: &super::settings::Settings,
    request: Request<Incoming>,
) -> Response<Body> {
    let patch = match body::object::<CreateRequest>(request).await {
        Ok(patch) => patch,
        Err(reply) => return reply,
    };
    let name = patch.name.trim().to_owned();
    let name = if name.is_empty() { random_name() } else { name };
    let role = patch.role.trim().to_owned();
    let prompt = patch.prompt.trim().to_owned();
    if name.len() > 128
        || role.len() > 256
        || prompt.len() > 64000
        || patch
            .initial_task
            .as_deref()
            .is_some_and(|task| task.len() > 64000)
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_agent",
            "Enter an agent name and keep its profile within the size limit.",
        );
    }
    if patch
        .avatar
        .as_ref()
        .is_some_and(|design| !valid_avatar(design))
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_agent",
            "Choose a valid avatar and animation sequence.",
        );
    }
    // Go normalizes a missing blocks list to an empty one, never null.
    let avatar = match patch.avatar {
        Some(mut design) => {
            if design.blocks.is_none() {
                design.blocks = Some(Vec::new());
            }
            Avatar {
                shape: design.shape,
                color: design.color,
                expression: design.expression,
                follow_cursor: design.follow_cursor,
                animates: design.animates,
                play_sequence: design.play_sequence,
                blocks: design.blocks.map(|blocks| {
                    blocks
                        .into_iter()
                        .map(|block| AnimationBlock {
                            id: block.id,
                            state: block.state,
                            duration: block.duration,
                        })
                        .collect()
                }),
            }
        }
        None => polymux_store::default_avatar(),
    };
    let (mut provider, mut model, reasoning) = default_model(settings);
    if let Some(raw) = patch.model.as_deref() {
        // An explicit model runs on the fallback endpoint, as before providers existed.
        provider.clear();
        model = raw.trim().to_owned();
        if model.is_empty() || model.len() > 256 {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_agent",
                "Enter a valid model identifier.",
            );
        }
        if let Some(candidate) = patch.provider.as_deref().filter(|c| !c.is_empty()) {
            if !enabled_model(settings, candidate, &model) {
                return fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_agent",
                    "Choose a model that a configured provider has enabled.",
                );
            }
            provider = candidate.to_owned();
        } else if !fallback() {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_agent",
                "Choose a model that a configured provider has enabled.",
            );
        }
    }
    let Ok(id) = super::first_bot::bot_id() else {
        return server_error();
    };
    let saved = {
        let mut store = state.lock().unwrap();
        store.create_agent(
            NewAgent {
                id,
                name,
                role,
                prompt,
                provider,
                model,
                reasoning,
                avatar,
            },
            patch.initial_task.as_deref(),
            patch.section_id.as_deref(),
        )
    };
    match saved {
        Ok(agent) => read::json_status(StatusCode::CREATED, agent),
        Err(CreateError::SectionMissing) => fail(
            StatusCode::NOT_FOUND,
            "section_not_found",
            "The section could not be found.",
        ),
        Err(CreateError::Tombstone) => missing_agent(),
        Err(_) => server_error(),
    }
}

// Server.defaultModel: the settings default while its provider still serves
// it, otherwise no model, which leaves the bot Not set.
fn default_model(settings: &super::settings::Settings) -> (String, String, String) {
    let snapshot = settings.store.snapshot();
    if !snapshot.default_provider.is_empty()
        && enabled_model(
            settings,
            &snapshot.default_provider,
            &snapshot.default_model,
        )
    {
        return (
            snapshot.default_provider,
            snapshot.default_model,
            snapshot.default_reasoning,
        );
    }
    (String::new(), String::new(), snapshot.default_reasoning)
}

// server.randomName: the friendly pool a nameless bot draws from.
fn random_name() -> String {
    const NAMES: [&str; 86] = [
        "Adam", "Aidan", "Alex", "Alice", "Alma", "Amir", "Anika", "Arlo", "Asher", "Avery",
        "Beau", "Blake", "Cora", "Daisy", "Dana", "Daria", "Eden", "Elena", "Elise", "Ella",
        "Ellis", "Emil", "Emma", "Enzo", "Erin", "Esme", "Ezra", "Felix", "Finn", "Flora", "Hugo",
        "Iris", "Ivan", "Jade", "Jamie", "Jesse", "Jude", "Julia", "Kian", "Kira", "Lara", "Leah",
        "Leon", "Levi", "Liam", "Lila", "Luca", "Lucy", "Luna", "Maia", "Mara", "Maya", "Mila",
        "Milo", "Mira", "Myra", "Nash", "Nico", "Nina", "Noah", "Nora", "Nova", "Omar", "Opal",
        "Owen", "Remi", "Remy", "Rhea", "Riley", "Robin", "Rosa", "Ruby", "Ryan", "Sage", "Sara",
        "Sean", "Skye", "Tara", "Theo", "Toby", "Vera", "Wren", "Yara", "Zane", "Zara", "Zora",
    ];
    let random = ring::rand::SystemRandom::new();
    let mut value = [0u8; 4];
    if ring::rand::SecureRandom::fill(&random, &mut value).is_err() {
        return NAMES[0].to_owned();
    }
    NAMES[u32::from_le_bytes(value) as usize % NAMES.len()].to_owned()
}

// contract.CreateAgentRequest: Go reads a null text field as its zero value.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct CreateRequest {
    #[serde(deserialize_with = "nul")]
    name: String,
    #[serde(deserialize_with = "nul")]
    role: String,
    #[serde(deserialize_with = "nul")]
    prompt: String,
    model: Option<String>,
    provider: Option<String>,
    avatar: Option<AvatarDesign>,
    #[serde(rename = "sectionID")]
    section_id: Option<String>,
    #[serde(rename = "initialTask")]
    initial_task: Option<String>,
}
