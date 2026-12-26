use super::body;
use super::plugin_service::PluginHost;
use super::provider::native_denial;
use crate::read;
use crate::{Body, State, fail, full, response};
use bytes::Bytes;
use hyper::body::Incoming;
use hyper::header::CACHE_CONTROL;
use hyper::{Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

// The plugin routes and the manager behind them: installed records, the layout,
// the marketplace index, installs, settings, workspace pages and the forwarding
// ladder. Services run in `plugin_service`, which answers a plugin's api routes.

const DEFAULT_INDEX: &str = "https://polymux.com/plugins/index.json";
const KIND_GLOBAL: &str = "global";
const KIND_SCOPED: &str = "scoped";
const KIND_BOTH: &str = "both";
const STATE_INSTALLING: &str = "installing";
const STATE_READY: &str = "ready";
const STATE_FAILED: &str = "failed";
const SURFACE_WEB: &str = "web";
const SURFACE_WORKSPACE: &str = "web-workspace";
const CAPABILITY_TRANSPORT: &str = "transport";
const CAPABILITY_GATE: &str = "gate";
const CAPABILITY_TOOLS: &str = "tools";
pub(crate) const CAPABILITY_CHANNEL: &str = "channel";
pub(crate) const CAPABILITY_TRIGGER: &str = "trigger";
const CHATS: &str = "chats";
pub(crate) const HOOK_TOOL_BEFORE: &str = "tool.before";
pub(crate) const HOOK_MESSAGE_OUTGOING: &str = "message.outgoing";
pub(crate) const EVENT_TURN_FINISHED: &str = "turn.finished";
pub(crate) const EVENT_MESSAGE_CREATED: &str = "message.created";
/// The plugin API version that adds hooks and events.
const HOOKS_VERSION: i64 = 8;
const API_VERSION: i64 = 8;
const MANIFEST_FILE: &str = "plugin.json";
const SETTINGS_FILE: &str = "settings.json";
const PACKAGE_LIMIT: u64 = 1 << 30;
const INDEX_LIMIT: u64 = 8 << 20;
const UNKNOWN: &str = "That plugin isn't installed.";

pub(crate) enum Route {
    List,
    Market,
    Install,
    Layout,
    Update(String),
    Remove(String),
    GetSettings(String),
    PutSettings(String),
    Page(String, String),
    Forward(String, String),
    Transports,
}

// Go's ServeMux picks these patterns first; method mismatches fall through to
// the mux table's 405 answers beside the other routes.
pub(crate) fn parse(method: &Method, path: &str) -> Option<Route> {
    let parts: Vec<_> = path.split('/').collect();
    // Go's mux cleans dot segments with a 307 before any pattern is tried;
    // those requests belong to that layer, not to a plugin route.
    if parts.iter().any(|part| *part == "." || *part == "..") {
        return None;
    }
    let readable = *method == Method::GET || *method == Method::HEAD;
    let decoded = |segment: &str| {
        percent_encoding::percent_decode_str(segment)
            .decode_utf8()
            .map(|value| value.into_owned())
            .unwrap_or_else(|_| segment.to_owned())
    };
    let route = match parts.as_slice() {
        ["", "transports"] if readable => Route::Transports,
        ["", "plugins"] if readable => Route::List,
        ["", "plugins"] if *method == Method::POST => Route::Install,
        ["", "plugins", "market"] if readable => Route::Market,
        ["", "plugins", "layout"] if *method == Method::PUT => Route::Layout,
        ["", "plugins", "market"] if *method == Method::PATCH => Route::Update("market".into()),
        ["", "plugins", "market"] if *method == Method::DELETE => Route::Remove("market".into()),
        ["", "plugins", "layout"] if *method == Method::PATCH => Route::Update("layout".into()),
        ["", "plugins", "layout"] if *method == Method::DELETE => Route::Remove("layout".into()),
        ["", "plugins", name, "settings"] if !name.is_empty() && readable => {
            Route::GetSettings(decoded(name))
        }
        ["", "plugins", name, "settings"] if !name.is_empty() && *method == Method::PUT => {
            Route::PutSettings(decoded(name))
        }
        ["", "plugins", name, "ui", rest @ ..]
            if !name.is_empty() && readable && !rest.is_empty() =>
        {
            Route::Page(
                decoded(name),
                rest.iter()
                    .map(|part| decoded(part))
                    .collect::<Vec<_>>()
                    .join("/"),
            )
        }
        ["", "plugins", name, "api", rest @ ..] if !name.is_empty() && !rest.is_empty() => {
            Route::Forward(
                decoded(name),
                rest.iter()
                    .map(|part| decoded(part))
                    .collect::<Vec<_>>()
                    .join("/"),
            )
        }
        ["", "plugins", name] if !name.is_empty() && *method == Method::PATCH => {
            Route::Update(decoded(name))
        }
        ["", "plugins", name] if !name.is_empty() && *method == Method::DELETE => {
            Route::Remove(decoded(name))
        }
        _ => return None,
    };
    Some(route)
}

// Go's plugins.New runs once at startup: drops staging, marks interrupted
// installs failed, and launches every ready plugin's service executable.
pub(crate) fn startup(state: &State, data: &Path, host: &Arc<PluginHost>) {
    let dir = data.join("plugins");
    let _ = make_dir(&dir);
    let _ = std::fs::remove_dir_all(dir.join(".staging"));
    let Ok(records) = state.lock().unwrap().plugins() else {
        return;
    };
    for saved in records {
        let Ok(mut value) = serde_json::from_str::<Record>(&saved.data) else {
            continue;
        };
        if value.state == STATE_INSTALLING {
            value.state = STATE_FAILED.into();
            value.issue = "The install was interrupted.".into();
            let Some(json) = polymux_settings::to_json(&value) else {
                continue;
            };
            let _ = state.lock().unwrap().save_plugin(&saved.name, &json);
        } else if value.state == STATE_READY && !value.manifest.service.is_empty() {
            host.launch(
                &saved.name,
                &value.manifest.service,
                &value.manifest.provides,
            );
        }
    }
}

pub(crate) async fn reply(
    state: &State,
    data: &Path,
    host: &Arc<PluginHost>,
    route: Route,
    request: Request<Incoming>,
) -> Response<Body> {
    let dir = data.join("plugins");
    match route {
        Route::List => match list(state) {
            Ok(json) => read::json_reply(json),
            Err(()) => fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "plugins",
                "Plugins could not be loaded.",
            ),
        },
        Route::Market => match read_index(&dir).await {
            Ok(index) => match market(state, &index) {
                Ok(json) => read::json_reply(json),
                Err(()) => market_unreachable(),
            },
            Err(()) => market_unreachable(),
        },
        Route::Transports => match ready_transports(state, host).await {
            Some(list) => {
                let json = polymux_settings::to_json(&list).unwrap_or_else(|| "[]".into());
                no_store(read::json_reply(json))
            }
            None => no_store(read::json_reply("null".into())),
        },
        Route::Install => {
            if let Some(denied) = native_denial(&request) {
                return denied;
            }
            let input = match body::object::<InstallRequest>(request).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            install(state, &dir, host, input).await
        }
        Route::Layout => {
            if let Some(denied) = native_denial(&request) {
                return denied;
            }
            let input = match body::object::<Layout>(request).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            layout(state, input)
        }
        Route::Update(name) => {
            if let Some(denied) = native_denial(&request) {
                return denied;
            }
            let input = match body::object::<UpdateRequest>(request).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            update(state, &name, input.chats)
        }
        Route::Remove(name) => {
            if let Some(denied) = native_denial(&request) {
                return denied;
            }
            remove(state, &dir, host, &name).await
        }
        Route::GetSettings(name) => match settings(state, &dir, &name) {
            Ok(json) => read::json_reply(json),
            Err(true) => fail(StatusCode::NOT_FOUND, "not_found", UNKNOWN),
            Err(false) => fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "plugins",
                "The settings could not be loaded.",
            ),
        },
        Route::PutSettings(name) => {
            if let Some(denied) = native_denial(&request) {
                return denied;
            }
            let values = match body::object::<Map<String, Value>>(request).await {
                Ok(values) => values,
                Err(reply) => return reply,
            };
            match set_settings(state, &dir, host, &name, values).await {
                Ok(json) => read::json_reply(json),
                Err(true) => fail(StatusCode::NOT_FOUND, "not_found", UNKNOWN),
                Err(false) => fail(
                    StatusCode::BAD_REQUEST,
                    "invalid",
                    "Those settings can't be saved.",
                ),
            }
        }
        Route::Page(name, path) => page(state, &dir, &name, &path),
        Route::Forward(name, path) => {
            if path == "_host/activity" {
                return activity(state, request.method(), &name);
            }
            if let Some(rest) = path.strip_prefix("_host/channels") {
                return channels(state, request, &name, rest).await;
            }
            let clean = clean_path(&format!("/{path}"));
            if clean == "/tools" || clean.starts_with("/tools/") || clean == "/gate" {
                return not_found();
            }
            if let Some(reply) = host.forward(&name, &clean, request).await {
                return reply;
            }
            fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "This plugin isn't running.",
            )
        }
    }
}

fn market_unreachable() -> Response<Body> {
    fail(
        StatusCode::BAD_GATEWAY,
        "market",
        "The marketplace can't be reached.",
    )
}

// The stored records, in name order: Go's reads skip rows it cannot parse.
fn records(state: &State) -> Result<Vec<(String, Record, Vec<String>)>, ()> {
    let rows = state.lock().unwrap().plugins().map_err(|_| ())?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            serde_json::from_str::<Record>(&row.data)
                .ok()
                .map(|value| (row.name, value, row.chats))
        })
        .collect())
}

fn present(name: &str, value: &Record, chats: &[String]) -> Plugin {
    Plugin {
        name: name.to_owned(),
        title: value.title.clone(),
        description: value.manifest.description.clone(),
        symbol: value.symbol.clone(),
        selected_symbol: value.manifest.selected_symbol.clone(),
        version: value.manifest.version.clone(),
        kind: value.kind.clone(),
        surface: value.manifest.surface.clone(),
        page: value
            .manifest
            .has_page()
            .then(|| base(&value.manifest.page)),
        hide_close: value
            .manifest
            .has_page()
            .then_some(value.manifest.hide_close),
        state: value.state.clone(),
        issue: (!value.issue.is_empty()).then(|| value.issue.clone()),
        source: value.source.clone(),
        chats: Value::Array(
            chats
                .iter()
                .map(|chat| Value::from(chat.as_str()))
                .collect(),
        ),
    }
}

fn installed(state: &State) -> Result<Vec<Plugin>, ()> {
    Ok(records(state)?
        .into_iter()
        .map(|(name, value, chats)| present(&name, &value, &chats))
        .collect())
}

// list answers GET /plugins: the installed plugins beside their saved layout,
// normalised against them.
fn list(state: &State) -> Result<String, ()> {
    let installed = installed(state)?;
    let saved = state.lock().unwrap().plugin_layout().map_err(|_| ())?;
    let saved: Layout = saved
        .and_then(|data| serde_json::from_str(&data).ok())
        .unwrap_or_default();
    let layout = normalise(saved, installed.clone());
    polymux_settings::to_json(&PluginList { installed, layout }).ok_or(())
}

// Go's Normalise: keep saved positions, drop what's gone, append what's new;
// chats always leads the switcher.
fn normalise(saved: Layout, list: Vec<Plugin>) -> Layout {
    let mut global: Vec<String> = Vec::new();
    let mut scoped: Vec<String> = Vec::new();
    for plugin in &list {
        if plugin.surface.is_empty() {
            continue;
        }
        if plugin.kind == KIND_GLOBAL {
            global.push(plugin.name.clone());
        } else {
            scoped.push(plugin.name.clone());
        }
    }
    let mut out = Layout {
        switcher: Some(Vec::new()),
        buttons: Some(Vec::new()),
    };
    let switcher = out.switcher.get_or_insert_with(Vec::new);
    for name in saved.switcher.unwrap_or_default() {
        if (name == CHATS || global.contains(&name)) && !switcher.contains(&name) {
            switcher.push(name);
        }
    }
    if !switcher.iter().any(|name| name == CHATS) {
        switcher.insert(0, CHATS.into());
    }
    for name in global {
        if !switcher.contains(&name) {
            switcher.push(name);
        }
    }
    let mut placed: Vec<String> = Vec::new();
    let buttons = out.buttons.get_or_insert_with(Vec::new);
    for group in saved.buttons.unwrap_or_default() {
        let kept: Vec<String> = group
            .unwrap_or_default()
            .into_iter()
            .filter(|name| {
                let keep = scoped.contains(name) && !placed.contains(name);
                if keep {
                    placed.push(name.clone());
                }
                keep
            })
            .collect();
        if !kept.is_empty() {
            buttons.push(Some(kept));
        }
    }
    for name in scoped {
        if !placed.contains(&name) {
            buttons.push(Some(vec![name]));
        }
    }
    out
}

// layout answers PUT /plugins/layout.
fn layout(state: &State, input: Layout) -> Response<Body> {
    let failure = || {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "plugins",
            "The layout could not be saved.",
        )
    };
    let list = match installed(state) {
        Ok(list) => list,
        Err(()) => return failure(),
    };
    let normal = normalise(input, list);
    let Some(json) = polymux_settings::to_json(&normal) else {
        return failure();
    };
    match state.lock().unwrap().save_plugin_layout(&json) {
        Ok(()) => read::json_reply(json),
        Err(_) => failure(),
    }
}

// update answers PATCH /plugins/{name}: the chats a scoped plugin is active
// in. Go's rejected requests all answer 400 except an unknown plugin, and a
// missing chats list stores none but answers null.
fn update(state: &State, name: &str, chats: Option<Vec<String>>) -> Response<Body> {
    let rejected = || {
        fail(
            StatusCode::BAD_REQUEST,
            "invalid",
            "Those chats can't use this plugin.",
        )
    };
    let list = match installed(state) {
        Ok(list) => list,
        Err(()) => return rejected(),
    };
    let Some(position) = list.iter().position(|plugin| plugin.name == name) else {
        return fail(StatusCode::NOT_FOUND, "not_found", UNKNOWN);
    };
    if list[position].kind == KIND_GLOBAL {
        return rejected();
    }
    let wanted = chats.clone().unwrap_or_default();
    if state
        .lock()
        .unwrap()
        .set_plugin_chats(name, &wanted)
        .is_err()
    {
        return rejected();
    }
    let mut plugin = list[position].clone();
    plugin.chats = match chats {
        Some(chats) => Value::Array(chats.into_iter().map(Value::from).collect()),
        None => Value::Null,
    };
    match polymux_settings::to_json(&plugin) {
        Some(json) => read::json_reply(json),
        None => rejected(),
    }
}

// remove answers DELETE /plugins/{name}. Go's known check reads the raw rows,
// and its RemoveAll is quiet about a folder a failed install never made.
async fn remove(state: &State, dir: &Path, host: &Arc<PluginHost>, name: &str) -> Response<Body> {
    let known = state
        .lock()
        .unwrap()
        .plugins()
        .is_ok_and(|rows| rows.into_iter().any(|row| row.name == name));
    if !known {
        return fail(StatusCode::NOT_FOUND, "not_found", UNKNOWN);
    }
    host.stop_service(name).await;
    host.forget_client(name);
    let missing = |err: &std::io::Error| err.kind() == std::io::ErrorKind::NotFound;
    if state.lock().unwrap().remove_plugin(name).is_err()
        || std::fs::remove_dir_all(dir.join(name)).is_err_and(|err| !missing(&err))
    {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "plugin",
            "The plugin could not be removed.",
        );
    }
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(full(""))
        .expect("static reply")
}

// settings answers GET /plugins/{name}/settings: declared settings beside
// their values, defaults filled in. Err(true) is Go's ErrUnknown.
fn settings(state: &State, dir: &Path, name: &str) -> Result<String, bool> {
    let manifest = manifest_of(state, name)?;
    let saved = saved_settings(dir, name);
    let values: Vec<SettingValue> = manifest
        .settings
        .iter()
        .map(|setting| {
            let value = saved
                .get(&setting.key)
                .filter(|value| setting.valid(value))
                .or(setting.default.as_ref())
                .cloned()
                .unwrap_or(Value::Null);
            SettingValue {
                setting: setting.clone(),
                value,
            }
        })
        .collect();
    polymux_settings::to_json(&values).ok_or(false)
}

async fn set_settings(
    state: &State,
    dir: &Path,
    host: &Arc<PluginHost>,
    name: &str,
    values: Map<String, Value>,
) -> Result<String, bool> {
    let manifest = manifest_of(state, name)?;
    let mut saved = saved_settings(dir, name);
    for (key, value) in values {
        match manifest.settings.iter().find(|setting| setting.key == key) {
            Some(setting) if setting.valid(&value) => saved.insert(key, value),
            _ => return Err(false),
        };
    }
    let json = polymux_settings::to_json(&saved).ok_or(false)?;
    let path = dir.join(name).join("data").join(SETTINGS_FILE);
    let temporary = path.with_extension("json.tmp");
    if make_dir(path.parent().expect("settings folder")).is_err()
        || write_private(&temporary, json.as_bytes()).is_err()
        || std::fs::rename(&temporary, &path).is_err()
    {
        return Err(false);
    }
    host.stop_service(name).await;
    if !manifest.service.is_empty() {
        host.launch(&manifest.name, &manifest.service, &manifest.provides);
    }
    settings(state, dir, name)
}

fn manifest_of(state: &State, name: &str) -> Result<Manifest, bool> {
    records(state)
        .map_err(|_| false)?
        .into_iter()
        .find(|(saved, _, _)| saved == name)
        .map(|(_, value, _)| value.manifest)
        .ok_or(true)
}

fn saved_settings(dir: &Path, name: &str) -> Map<String, Value> {
    std::fs::read(dir.join(name).join("data").join(SETTINGS_FILE))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

// page answers GET /plugins/{name}/ui/{path...} from the folder that holds the
// plugin's first page, and from nowhere else.
fn page(state: &State, dir: &Path, name: &str, path: &str) -> Response<Body> {
    let value = records(state)
        .ok()
        .and_then(|rows| {
            rows.into_iter()
                .find(|(saved, _, _)| saved == name)
                .map(|(_, value, _)| value)
        })
        .filter(|value| value.state == STATE_READY && value.manifest.has_page());
    let Some(value) = value else {
        return page_missing();
    };
    let root = dir.join(name).join("package").join(
        Path::new(&value.manifest.page)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    );
    let Some(rel) = local_path(path) else {
        return page_missing();
    };
    let Ok(canonical) = crate::sys::canonicalize(root.join(rel)) else {
        return page_missing();
    };
    let Ok(root) = crate::sys::canonicalize(&root) else {
        return page_missing();
    };
    if !canonical.starts_with(&root) {
        return page_missing();
    }
    let Ok(meta) = std::fs::metadata(&canonical) else {
        return page_missing();
    };
    if meta.is_dir() {
        return page_missing();
    }
    let Ok(data) = std::fs::read(&canonical) else {
        return page_missing();
    };
    let mut reply = response(
        StatusCode::OK,
        content_type(&canonical, &data),
        full(Bytes::from(data)),
    );
    if let Some(date) = meta
        .modified()
        .ok()
        .map(httpdate::HttpDate::from)
        .and_then(|date| date.to_string().parse().ok())
    {
        reply.headers_mut().insert("Last-Modified", date);
    }
    no_store(reply)
}

// Go serves by registered extension, and sniffs what the mime package has no
// entry for: binary answers octet-stream, everything else plain text.
fn content_type(path: &Path, data: &[u8]) -> &'static str {
    let guessed = match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => return "text/html; charset=utf-8",
        "js" | "mjs" => return "text/javascript; charset=utf-8",
        "css" => return "text/css; charset=utf-8",
        "json" => return "application/json",
        "svg" => return "image/svg+xml",
        "png" => return "image/png",
        "jpg" | "jpeg" => return "image/jpeg",
        "gif" => return "image/gif",
        "webp" => return "image/webp",
        "ico" => return "image/vnd.microsoft.icon",
        "wasm" => return "application/wasm",
        "woff" => return "font/woff",
        "woff2" => return "font/woff2",
        "txt" => return "text/plain; charset=utf-8",
        _ => "text/plain; charset=utf-8",
    };
    let head = &data[..data.len().min(512)];
    let odd = head
        .iter()
        .filter(|byte| {
            **byte == 0 || (**byte < 32 && **byte != b'\t' && **byte != b'\n' && **byte != b'\r')
        })
        .count();
    if !head.is_empty() && odd * 10 > head.len() {
        return "application/octet-stream";
    }
    guessed
}

#[derive(Default, Deserialize)]
struct ChannelAsk {
    #[serde(default)]
    bot: String,
    #[serde(default)]
    guest: bool,
    #[serde(default)]
    handle: String,
}

// channels lets a channel plugin's page link phones for the owner: `GET _host/channels` lists the bots it can link
// (direct chats it is on) and its linked handles, `POST _host/channels/code {bot, guest}` makes a pairing code and
// `POST _host/channels/unlink {handle}` unlinks one of its handles. Its service can't reach these.
async fn channels(state: &State, request: Request<Incoming>, name: &str, rest: &str) -> Response<Body> {
    let missing = || fail(StatusCode::NOT_FOUND, "not_found", "This plugin has no channels.");
    let Some(chats) = records(state).ok().and_then(|rows| {
        rows.into_iter()
            .find(|(saved, value, _)| {
                saved == name
                    && value.state == STATE_READY
                    && value.manifest.provides.iter().any(|cap| cap == CAPABILITY_CHANNEL)
            })
            .map(|(_, _, chats)| chats)
    }) else {
        return missing();
    };
    let method = request.method().clone();
    let bots = |store: &polymux_store::Store| -> Vec<(String, String)> {
        store.channel_bots().unwrap_or_default().into_iter().filter(|(id, _)| chats.contains(id)).collect()
    };
    match (method, rest) {
        (Method::GET, "") => {
            let store = state.lock().unwrap();
            let bots = bots(&store);
            let links: Vec<Value> = store
                .channel_links(Some(name))
                .unwrap_or_default()
                .into_iter()
                .map(|link| {
                    let bot = store.channel_bot_of(&link.thread).unwrap_or_default();
                    serde_json::json!({ "handle": link.handle, "role": link.role, "threadID": link.thread,
                        "bot": { "id": bot.0, "name": bot.1 } })
                })
                .collect();
            let bots: Vec<Value> = bots.into_iter().map(|(id, name)| serde_json::json!({ "id": id, "name": name })).collect();
            no_store(read::json_reply(serde_json::json!({ "bots": bots, "links": links }).to_string()))
        }
        (Method::POST, "/code" | "/unlink") => {
            let ask = match body::object::<ChannelAsk>(request).await {
                Ok(ask) => ask,
                Err(reply) => return reply,
            };
            let mut store = state.lock().unwrap();
            if rest == "/code" {
                if !bots(&store).iter().any(|(id, _)| *id == ask.bot) {
                    return fail(StatusCode::NOT_FOUND, "not_found", "That bot isn't available here.");
                }
                return match store.channel_pair_code(&ask.bot, ask.guest) {
                    Ok(code) => no_store(read::json_reply(
                        serde_json::json!({ "code": code, "expiresIn": polymux_store::PAIR_SECONDS }).to_string(),
                    )),
                    Err(_) => fail(StatusCode::TOO_MANY_REQUESTS, "channel", "A code can't be made right now."),
                };
            }
            let linked = store.channel_links(Some(name)).is_ok_and(|links| links.iter().any(|link| link.handle == ask.handle));
            if !linked {
                return fail(StatusCode::NOT_FOUND, "not_found", "That handle isn't linked.");
            }
            match store.channel_unlink(name, &ask.handle) {
                Ok(_) => response(StatusCode::NO_CONTENT, "application/json", full(Vec::new())),
                Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "channel", "That handle couldn't be unlinked."),
            }
        }
        _ => missing(),
    }
}

// activity answers the workspace plugin's read of recent coordination state.
fn activity(state: &State, method: &Method, name: &str) -> Response<Body> {
    let allowed = method == Method::GET
        && records(state).ok().is_some_and(|rows| {
            rows.into_iter().any(|(saved, value, _)| {
                saved == name
                    && value.state == STATE_READY
                    && value.manifest.surface == SURFACE_WORKSPACE
                    && value.manifest.activity
            })
        });
    if !allowed {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "This plugin cannot read activity.",
        );
    }
    let json = match state.lock().unwrap().plugin_activity() {
        Ok(json) => json,
        Err(_) => {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "plugins",
                "Activity could not be loaded.",
            );
        }
    };
    no_store(read::json_reply(json))
}

// install answers POST /plugins: the record lands first, the package follows
// in the background, exactly like Go's goroutine.
async fn install(
    state: &State,
    dir: &Path,
    host: &Arc<PluginHost>,
    input: InstallRequest,
) -> Response<Body> {
    let refused = || {
        fail(
            StatusCode::CONFLICT,
            "plugin",
            "This plugin can't be installed.",
        )
    };
    let index = match read_index(dir).await {
        Ok(index) => index,
        Err(()) => return refused(),
    };
    let Some(entry) = index.plugins.into_iter().find(|e| e.name == input.name) else {
        return refused();
    };
    let target = target();
    let (mut release, mut ok) = match recommended(&entry, &target) {
        Some(release) => (release, true),
        None => (Release::default(), false),
    };
    if !input.version.is_empty() {
        match entry
            .versions
            .iter()
            .find(|item| item.version == input.version)
            .filter(|item| compatible(item, &target))
        {
            Some(item) => {
                release = item.clone();
                ok = true;
            }
            None => return refused(),
        }
    }
    if !ok {
        return refused();
    }
    let provides = records(state)
        .ok()
        .and_then(|rows| {
            rows.into_iter()
                .find(|(saved, _, _)| saved == &entry.name)
                .map(|(_, value, _)| value.manifest.provides)
        })
        .unwrap_or_default();
    let source = source_label(&release, &target);
    let value = Record {
        manifest: Manifest {
            name: entry.name.clone(),
            description: entry.description.clone(),
            version: release.version.clone(),
            surface: entry.surface.clone(),
            provides,
            ..Default::default()
        },
        state: STATE_INSTALLING.into(),
        source: source.clone(),
        title: entry.title.clone(),
        symbol: entry.symbol.clone(),
        kind: entry.kind.clone(),
        ..Default::default()
    };
    let Some(json) = polymux_settings::to_json(&value) else {
        return refused();
    };
    host.stop_service(&entry.name).await;
    if state
        .lock()
        .unwrap()
        .save_plugin(&entry.name, &json)
        .is_err()
    {
        return refused();
    }
    let reply = read::json_status(
        StatusCode::ACCEPTED,
        polymux_settings::to_json(&Plugin {
            name: entry.name.clone(),
            title: entry.title.clone(),
            description: entry.description.clone(),
            symbol: entry.symbol.clone(),
            selected_symbol: String::new(),
            version: release.version.clone(),
            kind: entry.kind.clone(),
            surface: entry.surface.clone(),
            page: None,
            hide_close: None,
            state: STATE_INSTALLING.into(),
            issue: None,
            source,
            chats: Value::Array(Vec::new()),
        })
        .expect("static shape"),
    );
    let state = state.clone();
    let dir = dir.to_path_buf();
    let host = host.clone();
    tokio::spawn(async move {
        finish(state, dir, host, entry, release).await;
    });
    reply
}

// finish downloads, verifies and swaps the package, then saves the outcome and launches its service.
async fn finish(state: State, dir: PathBuf, host: Arc<PluginHost>, entry: Entry, release: Release) {
    let mut value = match state.lock().unwrap().plugins() {
        Ok(rows) => rows
            .into_iter()
            .find(|row| row.name == entry.name)
            .and_then(|row| serde_json::from_str::<Record>(&row.data).ok())
            .unwrap_or_default(),
        Err(_) => return,
    };
    match place(&dir, &entry, &release).await {
        Ok(manifest) => {
            value.state = STATE_READY.into();
            value.kind = manifest.kind.clone();
            value.title = manifest.title.clone();
            value.symbol = manifest.symbol.clone();
            value.issue = String::new();
            value.manifest = manifest;
        }
        Err(issue) => {
            value.state = STATE_FAILED.into();
            value.issue = issue;
        }
    }
    let Some(json) = polymux_settings::to_json(&value) else {
        return;
    };
    let _ = state.lock().unwrap().save_plugin(&entry.name, &json);
    if value.state == STATE_READY && !value.manifest.service.is_empty() {
        host.launch(
            &value.manifest.name,
            &value.manifest.service,
            &value.manifest.provides,
        );
    }
}

// The issue text a failed install leaves behind: the package's own words when
// the person installing can act on them, a plain failure otherwise.
const DID_NOT_FINISH: &str = "The install didn't finish.";

// place downloads the artifact, unpacks it and refuses a package that
// disagrees with its index row.
async fn place(dir: &Path, entry: &Entry, release: &Release) -> Result<Manifest, String> {
    let artifact = release
        .source
        .artifacts
        .get(&target())
        .filter(|artifact| !artifact.url.is_empty())
        .ok_or_else(|| DID_NOT_FINISH.to_owned())?;
    // Go opens its staging folder before the download, so even a failed
    // fetch leaves it behind.
    let staging = dir.join(".staging");
    if make_dir(&staging).is_err() {
        return Err(DID_NOT_FINISH.into());
    }
    let data = match fetch(&artifact.url, PACKAGE_LIMIT, false).await {
        Some(data) => data,
        None => return Err(DID_NOT_FINISH.into()),
    };
    use ring::digest::{Context, SHA256};
    let mut context = Context::new(&SHA256);
    context.update(&data);
    let got: String = context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if got != artifact.sha256.to_ascii_lowercase() {
        return Err(DID_NOT_FINISH.into());
    }
    let staged = staging.join(format!("unpack-{}", nonce()));
    let name = entry.name.clone();
    let want_version = release.version.clone();
    let want_name = entry.name.clone();
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<Manifest, String> {
        make_dir(&staged).map_err(|_| DID_NOT_FINISH.to_owned())?;
        let result = (|| -> Result<Manifest, String> {
            unpack(&data, &staged).map_err(|_| DID_NOT_FINISH.to_owned())?;
            let manifest = read_manifest(&staged)?;
            if manifest.name != want_name || manifest.version != want_version {
                return Err("The package doesn't match its listing.".into());
            }
            if !manifest.service.is_empty() && !runs(&service_file(&staged, &manifest.service)) {
                return Err("The package's service can't run.".into());
            }
            swap(&dir, &name, &staged).map_err(|_| DID_NOT_FINISH.to_owned())?;
            Ok(manifest)
        })();
        let _ = std::fs::remove_dir_all(&staged);
        result
    })
    .await
    .map_err(|_| DID_NOT_FINISH.to_owned())?
}

// runs is Go's stat plus owner-execute check on the packaged service.
/// The service binary a manifest names; Windows packages carry it with `.exe`.
pub(super) fn service_file(root: &Path, service: &str) -> std::path::PathBuf {
    let path = root.join(service);
    if cfg!(windows)
        && path
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("exe"))
    {
        return root.join(format!("{service}.exe"));
    }
    path
}

fn runs(binary: &Path) -> bool {
    std::fs::metadata(binary).is_ok_and(|meta| crate::sys::executable(&meta, 0o100))
}

fn swap(dir: &Path, name: &str, staged: &Path) -> Result<(), std::io::Error> {
    let home = dir.join(name);
    make_dir(&home)?;
    let code = home.join("package");
    let retired = home.join("package.old");
    let _ = std::fs::remove_dir_all(&retired);
    match std::fs::rename(&code, &retired) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    if let Err(err) = std::fs::rename(staged, &code) {
        let _ = std::fs::rename(&retired, &code);
        return Err(err);
    }
    let _ = std::fs::remove_dir_all(&retired);
    Ok(())
}

// fetch opens a package or index: plain HTTP is for loopback and file
// addresses are for development indexes; anything public has to be HTTPS.
async fn fetch(location: &str, limit: u64, index: bool) -> Option<Bytes> {
    let parsed = url::Url::parse(location).ok()?;
    if parsed.scheme() == "file" {
        let file = std::fs::File::open(parsed.path()).ok()?;
        use std::io::Read;
        let mut data = Vec::new();
        file.take(limit + 1).read_to_end(&mut data).ok()?;
        return (data.len() as u64 <= limit).then_some(Bytes::from(data));
    }
    let loopback = matches!(parsed.host_str(), Some("127.0.0.1") | Some("localhost"));
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && loopback) {
        return None;
    }
    let client = if index {
        index_client()
    } else {
        package_client()
    };
    let mut reply = client.get(location).send().await.ok()?;
    if !reply.status().is_success() {
        return None;
    }
    let mut data: Vec<u8> = Vec::new();
    loop {
        match reply.chunk().await {
            Ok(Some(chunk)) => {
                if data.len() as u64 + chunk.len() as u64 > limit {
                    return None;
                }
                data.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return None,
        }
    }
    Some(Bytes::from(data))
}

fn index_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("index client")
        })
        .clone()
}

fn package_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new).clone()
}

// unpack accepts plain files and folders only, all inside the staged folder.
fn unpack(data: &[u8], dir: &Path) -> Result<(), ()> {
    use crate::sys::OpenOptionsExt;
    use std::io::Read;
    let stream = flate2::read::GzDecoder::new(data);
    let mut archive = tar::Archive::new(stream);
    let mut total: u64 = 0;
    for entry in archive.entries().map_err(|_| ())? {
        let mut entry = entry.map_err(|_| ())?;
        let header = entry.header();
        let raw = header
            .path()
            .map_err(|_| ())?
            .to_string_lossy()
            .into_owned();
        let name = clean_relative(raw.strip_prefix("./").unwrap_or(&raw))?;
        if name.is_empty() || name == "." {
            continue;
        }
        let target = dir.join(&name);
        let kind = header.entry_type();
        if kind == tar::EntryType::Directory {
            make_dir(&target).map_err(|_| ())?;
            continue;
        }
        if !kind.is_file() {
            return Err(());
        }
        total += header.size().map_err(|_| ())?;
        if total > 4 * PACKAGE_LIMIT {
            return Err(());
        }
        if let Some(parent) = target.parent() {
            make_dir(parent).map_err(|_| ())?;
        }
        let mode = header.mode().unwrap_or(0o644) & 0o700 | 0o600;
        let mut buffer = Vec::new();
        entry.read_to_end(&mut buffer).map_err(|_| ())?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&target)
            .map_err(|_| ())?;
        std::io::Write::write_all(&mut file, &buffer).map_err(|_| ())?;
    }
    Ok(())
}

// Go's filepath.Clean plus IsLocal for a slash-separated package name.
fn clean_relative(raw: &str) -> Result<String, ()> {
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.starts_with('/') {
        return Err(());
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => continue,
            ".." => return Err(()),
            part => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}

// Go's path.Clean of a rooted route.
fn clean_path(route: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in route.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

// local_path mirrors Go's os.Root.Open: a relative name that stays inside.
fn local_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.starts_with('/') {
        return None;
    }
    let mut path = PathBuf::new();
    for part in name.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            part => path.push(part),
        }
    }
    (!path.as_os_str().is_empty()).then_some(path)
}

// read_manifest verifies a package's plugin.json and its promises.
fn read_manifest(dir: &Path) -> Result<Manifest, String> {
    let data = std::fs::read(dir.join(MANIFEST_FILE))
        .map_err(|_| "The package has no plugin.json.".to_owned())?;
    let manifest: Manifest = serde_json::from_slice(&data)
        .map_err(|_| "The package's plugin.json can't be read.".to_owned())?;
    if !valid_name(&manifest.name) || manifest.name == CHATS {
        return Err("The package's name is invalid.".into());
    }
    if !valid_kind(&manifest.kind) {
        return Err("The package's kind is invalid.".into());
    }
    if !manifest.surface.is_empty()
        && (manifest.symbol.is_empty()
            || manifest.selected_symbol.is_empty()
            || manifest.selected_symbol == manifest.symbol)
    {
        return Err("The package needs an unfilled and a filled icon.".into());
    }
    if manifest.has_page() != !manifest.page.is_empty() {
        return Err("A web plugin has to name its page.".into());
    }
    if (manifest.surface == SURFACE_WEB && manifest.kind != KIND_SCOPED)
        || (manifest.surface == SURFACE_WORKSPACE && manifest.kind != KIND_BOTH)
    {
        return Err("The plugin's kind doesn't match its web surface.".into());
    }
    if manifest.activity && manifest.surface != SURFACE_WORKSPACE {
        return Err("Only a workspace plugin can read activity.".into());
    }
    if manifest.engines.plugins > API_VERSION {
        return Err("This plugin needs a newer Polymux server.".into());
    }
    manifest.validate_capabilities()?;
    let inside = manifest
        .skills
        .clone()
        .into_iter()
        .chain([manifest.service.clone(), manifest.page.clone()]);
    for path in inside {
        if !path.is_empty() && local_path(&path).is_none() {
            return Err("The package points outside itself.".into());
        }
    }
    Ok(manifest)
}

impl Manifest {
    fn has_page(&self) -> bool {
        self.surface == SURFACE_WEB || self.surface == SURFACE_WORKSPACE
    }

    fn validate_capabilities(&self) -> Result<(), String> {
        for capability in &self.provides {
            if capability != CAPABILITY_TRANSPORT
                && capability != CAPABILITY_GATE
                && capability != CAPABILITY_TOOLS
                && capability != CAPABILITY_CHANNEL
                && capability != CAPABILITY_TRIGGER
            {
                return Err("The package provides an unknown capability.".into());
            }
            if self.service.is_empty() {
                return Err("A package that provides a capability needs a service.".into());
            }
            if capability == CAPABILITY_GATE && self.kind != KIND_SCOPED {
                return Err("A gate has to be a Scoped plugin.".into());
            }
        }
        if !self.tools.is_empty() && !self.provides.iter().any(|c| c == CAPABILITY_TOOLS) {
            return Err("A package with tools has to provide the tools capability.".into());
        }
        let mut names: Vec<&str> = Vec::new();
        for tool in &self.tools {
            if !valid_tool(&tool.name)
                || names.contains(&tool.name.as_str())
                || tool.description.is_empty()
                || tool.parameters.is_null()
            {
                return Err("The package's tools are invalid.".into());
            }
            names.push(&tool.name);
        }
        let known_hook = |hook: &String| hook == HOOK_TOOL_BEFORE || hook == HOOK_MESSAGE_OUTGOING;
        let known_event = |event: &String| event == EVENT_TURN_FINISHED || event == EVENT_MESSAGE_CREATED;
        if !self.hooks.iter().all(known_hook) || !self.events.iter().all(known_event) {
            return Err("The package names an unknown hook or event.".into());
        }
        if !(self.hooks.is_empty() && self.events.is_empty()) {
            if self.service.is_empty() {
                return Err("A package with hooks or events needs a service.".into());
            }
            if self.engines.plugins < HOOKS_VERSION {
                return Err("Hooks and events need plugin API 8.".into());
            }
        }
        if self.hooks.iter().any(|hook| hook == HOOK_TOOL_BEFORE) && self.kind != KIND_SCOPED {
            return Err("A tool.before hook has to be a Scoped plugin.".into());
        }
        let mut keys: Vec<&str> = Vec::new();
        for setting in &self.settings {
            if !valid_name(&setting.key)
                || keys.contains(&setting.key.as_str())
                || setting.title.is_empty()
                || !setting.valid_option()
            {
                return Err("The package's settings are invalid.".into());
            }
            keys.push(&setting.key);
        }
        Ok(())
    }
}

impl Setting {
    fn valid(&self, value: &Value) -> bool {
        match self.kind.as_str() {
            "bool" => value.is_boolean(),
            "text" => value.is_string(),
            _ => false,
        }
    }

    fn valid_option(&self) -> bool {
        match &self.default {
            None => true,
            Some(value) => value.is_null() || self.valid(value),
        }
    }
}

fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= 40
        && (first.is_ascii_digit() || first.is_ascii_lowercase())
        && bytes.all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase() || byte == b'-')
}

fn valid_tool(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= 40
        && first.is_ascii_lowercase()
        && bytes.all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase() || byte == b'_')
}

fn valid_kind(kind: &str) -> bool {
    kind == KIND_GLOBAL || kind == KIND_SCOPED || kind == KIND_BOTH
}

// read_index fetches the live index and keeps a local copy for offline listing.
async fn read_index(dir: &Path) -> Result<Index, ()> {
    match fetch_index(&address(dir)).await {
        Ok(index) => {
            if let Some(json) = polymux_settings::to_json(&index) {
                let _ = write_private(&dir.join("index.json"), json.as_bytes());
            }
            Ok(index)
        }
        Err(()) => {
            let data = std::fs::read(dir.join("index.json")).map_err(|_| ())?;
            parse_index(&data)
        }
    }
}

// address lets a server keep its own index by naming it in the plugins folder.
fn address(dir: &Path) -> String {
    let configured = std::env::var("POLYMUX_PLUGIN_INDEX").unwrap_or_default();
    if !configured.is_empty() && configured != DEFAULT_INDEX {
        return configured;
    }
    std::fs::read_to_string(dir.join("index-url"))
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            if configured.is_empty() {
                DEFAULT_INDEX.to_owned()
            } else {
                configured
            }
        })
}

async fn fetch_index(address: &str) -> Result<Index, ()> {
    let data = fetch(address, INDEX_LIMIT, true).await.ok_or(())?;
    parse_index(&data)
}

// parse_index accepts only the shape Go's server can serve.
fn parse_index(data: &[u8]) -> Result<Index, ()> {
    let index: Index = serde_json::from_slice(data).map_err(|_| ())?;
    if index.format != 1 {
        return Err(());
    }
    let mut seen: Vec<&str> = Vec::new();
    for entry in &index.plugins {
        if !valid_name(&entry.name) || entry.name == CHATS || !valid_kind(&entry.kind) {
            return Err(());
        }
        if seen.contains(&entry.name.as_str()) {
            return Err(());
        }
        seen.push(&entry.name);
        if entry.versions.is_empty() {
            return Err(());
        }
        for release in &entry.versions {
            if parse_version(&release.version).is_none() {
                return Err(());
            }
            for artifact in release.source.artifacts.values() {
                if artifact.url.is_empty() || artifact.sha256.len() != 64 {
                    return Err(());
                }
            }
        }
    }
    Ok(index)
}

// market answers GET /plugins/market: the index against what's ready here.
fn market(state: &State, index: &Index) -> Result<String, ()> {
    let rows = state.lock().unwrap().plugins().map_err(|_| ())?;
    let mut ready: Vec<(String, String)> = Vec::new();
    for row in rows {
        if let Ok(value) = serde_json::from_str::<Record>(&row.data)
            && value.state == STATE_READY
        {
            ready.push((row.name, value.manifest.version));
        }
    }
    let target = target();
    let out: Vec<MarketPlugin> = index
        .plugins
        .iter()
        .map(|entry| {
            let (version, compatible, source) = match recommended(entry, &target) {
                Some(release) => (
                    release.version.clone(),
                    true,
                    source_label(&release, &target),
                ),
                None => (
                    entry
                        .versions
                        .first()
                        .map(|v| v.version.clone())
                        .unwrap_or_default(),
                    false,
                    String::new(),
                ),
            };
            MarketPlugin {
                name: entry.name.clone(),
                title: entry.title.clone(),
                description: entry.description.clone(),
                symbol: entry.symbol.clone(),
                author: entry.author.clone(),
                homepage: entry.homepage.clone(),
                kind: entry.kind.clone(),
                surface: entry.surface.clone(),
                version,
                source,
                compatible,
                installed: ready
                    .iter()
                    .find(|(name, _)| *name == entry.name)
                    .map(|(_, version)| version.clone()),
            }
        })
        .collect();
    polymux_settings::to_json(&out).ok_or(())
}

fn compatible(release: &Release, target: &str) -> bool {
    release.source.artifacts.contains_key(target) && release.engines.plugins <= API_VERSION
}

// Go's Target: os-arch with Rust's architecture names mapped onto Go's.
fn target() -> String {
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    format!("{os}-{arch}")
}

// recommended is the highest compatible stable, else the highest compatible
// prerelease.
fn recommended(entry: &Entry, target: &str) -> Option<Release> {
    let mut stable: Option<&Release> = None;
    let mut any: Option<&Release> = None;
    for release in &entry.versions {
        if !compatible(release, target) {
            continue;
        }
        if any.is_none_or(|best| compare_versions(&release.version, &best.version).is_gt()) {
            any = Some(release);
        }
        if prerelease(&release.version) {
            continue;
        }
        if stable.is_none_or(|best| compare_versions(&release.version, &best.version).is_gt()) {
            stable = Some(release);
        }
    }
    stable.or(any).cloned()
}

fn prerelease(version: &str) -> bool {
    version.contains('-')
}

fn parse_version(version: &str) -> Option<[i64; 3]> {
    let core = version.split('-').next()?;
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut out = [0i64; 3];
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        out[index] = part.parse().ok()?;
    }
    Some(out)
}

fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let left = parse_version(a).unwrap_or_default();
    let right = parse_version(b).unwrap_or_default();
    match left.cmp(&right) {
        std::cmp::Ordering::Equal => {}
        order => return order,
    }
    match (prerelease(a), prerelease(b)) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.cmp(b),
    }
}

// source_label names where a release came from for the person installing it.
fn source_label(release: &Release, target: &str) -> String {
    if !release.source.repository.is_empty() {
        let mut label = release.source.repository.clone();
        if release.source.commit.len() >= 7 {
            label.push('@');
            label.push_str(&release.source.commit[..7]);
        }
        return label;
    }
    let url = release
        .source
        .artifacts
        .get(target)
        .map(|artifact| artifact.url.clone())
        .unwrap_or_default();
    match url::Url::parse(&url) {
        Ok(parsed) => {
            // Go's label is the address's host[:port] exactly as written.
            let text = parsed.as_str();
            let rest = text
                .strip_prefix(&format!("{}:", parsed.scheme()))
                .unwrap_or(text);
            let Some(authority) = rest.strip_prefix("//") else {
                return url;
            };
            let authority =
                &authority[..authority.find(['/', '?', '#']).unwrap_or(authority.len())];
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            if host.is_empty() {
                url
            } else {
                host.to_owned()
            }
        }
        Err(_) => url,
    }
}

// Go's filepath.Base of a slash-separated name.
fn base(name: &str) -> String {
    let trimmed = name.trim_end_matches('/');
    trimmed
        .rsplit('/')
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or("/")
        .to_owned()
}

fn nonce() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let random = SystemRandom::new();
    let mut bytes = [0u8; 8];
    if random.fill(&mut bytes).is_err() {
        return "0".into();
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// Go makes every plugin folder 0700 and every file it writes 0600.
fn make_dir(path: &Path) -> std::io::Result<()> {
    use crate::sys::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use crate::sys::OpenOptionsExt;
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(data)
}

fn no_store(mut reply: Response<Body>) -> Response<Body> {
    reply.headers_mut().insert(
        CACHE_CONTROL,
        hyper::header::HeaderValue::from_static("no-store"),
    );
    reply
}

// Go's pluginPage wraps a ServePage miss in the JSON 404, unlike the mux's
// plain page for unrouted paths.
fn page_missing() -> Response<Body> {
    fail(
        StatusCode::NOT_FOUND,
        "not_found",
        "This page doesn't exist.",
    )
}

fn not_found() -> Response<Body> {
    response(
        StatusCode::NOT_FOUND,
        "text/plain; charset=utf-8",
        full("404 page not found\n"),
    )
}

/// Go's `Manager.Transports`: each ready transport plugin's report, or nothing when the
/// plugin list can't be read.
pub(crate) async fn ready_transports(
    state: &State,
    host: &PluginHost,
) -> Option<Vec<super::plugin_service::Transport>> {
    let rows = state.lock().unwrap().plugins().ok()?;
    let ready: Vec<(String, String)> = rows
        .into_iter()
        .filter_map(|saved| {
            let value = serde_json::from_str::<Record>(&saved.data).ok()?;
            if value.state == STATE_READY
                && value
                    .manifest
                    .provides
                    .iter()
                    .any(|cap| cap == CAPABILITY_TRANSPORT)
            {
                Some((saved.name, value.manifest.title))
            } else {
                None
            }
        })
        .collect();
    Some(host.transports(ready).await)
}

// The stored record, in Go's document order.
/// A plugin's tool as one agent sees it.
#[derive(Clone)]
pub(crate) struct AgentTool {
    pub(crate) plugin: String,
    pub(crate) title: String,
    pub(crate) api: i64,
    pub(crate) name: String,
    pub(crate) description: String,
    /// The parameters as JSON text, in Go's map order.
    pub(crate) parameters: String,
}

/// Go's Manager.Tools: the tools of ready plugins that apply to the chat.
pub(crate) fn agent_tools(state: &State, chat: &str) -> Vec<AgentTool> {
    let rows = plugin_rows(&state.lock().unwrap()).unwrap_or_default();
    let mut out = Vec::new();
    for saved in rows.iter() {
        let Some(record) = &saved.info else {
            continue;
        };
        if record.state != STATE_READY {
            continue;
        }
        if record.kind == KIND_SCOPED && !saved.chats.iter().any(|known| known == chat) {
            continue;
        }
        for tool in &record.manifest.tools {
            out.push(AgentTool {
                plugin: saved.name.clone(),
                title: record.title.clone(),
                api: record.manifest.engines.plugins,
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: serde_json::to_string(&tool.parameters).unwrap_or_default(),
            });
        }
    }
    out
}

/// A plugin that hooks into something, and its title for messages about it.
pub(crate) struct HookPlugin {
    pub(crate) plugin: String,
    pub(crate) title: String,
}

/// The Scoped plugins active in any of `chats` that declare `hook`, in plugin order, whatever their health: like a
/// gate, one that stopped still binds its chats.
pub(crate) fn bound_hooks(state: &State, hook: &str, chats: &[String]) -> Result<Vec<HookPlugin>, ()> {
    let rows = plugin_rows(&state.lock().unwrap()).map_err(|_| ())?;
    let mut out = Vec::new();
    for saved in rows.iter() {
        if !saved.chats.iter().any(|chat| chats.contains(chat)) {
            continue;
        }
        let record = saved.info.as_ref().ok_or(())?;
        if record.manifest.hooks.iter().any(|known| known == hook) {
            out.push(HookPlugin {
                plugin: saved.name.clone(),
                title: record.title.clone(),
            });
        }
    }
    Ok(out)
}

/// The ready plugins that apply to `chat` and declare `hook` (or, with `event`, subscribe to it), in plugin order.
pub(crate) fn ready_hooks(state: &State, hook: &str, chat: &str, event: bool) -> Vec<HookPlugin> {
    let Ok(rows) = plugin_rows(&state.lock().unwrap()) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|saved| {
            let record = saved.info.as_ref()?;
            let declared = if event {
                &record.manifest.events
            } else {
                &record.manifest.hooks
            };
            let applies = record.kind != KIND_SCOPED || saved.chats.iter().any(|known| known == chat);
            (record.state == STATE_READY && applies && declared.iter().any(|known| known == hook)).then(|| {
                HookPlugin {
                    plugin: saved.name.clone(),
                    title: record.title.clone(),
                }
            })
        })
        .collect()
}

/// The ready plugins that provide `capability`, in plugin order.
/// A plugin's title, for text that names it.
pub(crate) fn title(state: &State, name: &str) -> String {
    records(state)
        .ok()
        .and_then(|rows| rows.into_iter().find(|(saved, ..)| saved == name).map(|(_, value, _)| value.title))
        .unwrap_or_default()
}

pub(crate) fn ready_capable(state: &State, capability: &str) -> Vec<String> {
    let Ok(rows) = plugin_rows(&state.lock().unwrap()) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|saved| {
            let record = saved.info.as_ref()?;
            (record.state == STATE_READY && record.manifest.provides.iter().any(|known| known == capability))
                .then(|| saved.name.clone())
        })
        .collect()
}

/// Whether any plugin subscribes to an event, so the server can skip reading them.
pub(crate) fn has_subscribers(store: &polymux_store::Store) -> bool {
    plugin_rows(store).is_ok_and(|rows| {
        rows.iter()
            .any(|row| row.info.as_ref().is_some_and(|record| !record.manifest.events.is_empty()))
    })
}

/// A gate plugin active in a chat, whatever its health: a stopped gate still binds the chat (Go's `gates`).
pub(crate) struct ChatGate {
    pub(crate) plugin: String,
    pub(crate) chat: String,
    pub(crate) title: String,
}

/// Go's Manager.gates: each gate plugin active in the chats, in plugin order, then chat order.
pub(crate) fn chat_gates(state: &State, chats: &[String]) -> Result<Vec<ChatGate>, ()> {
    Ok(chat_gates_at(state, chats)?.1)
}

/// The gates with the row revision they were read at, `None` when the store keeps none.
pub(crate) fn chat_gates_at(
    state: &State,
    chats: &[String],
) -> Result<(Option<u64>, Vec<ChatGate>), ()> {
    let (rev, rows) = rows_at(&state.lock().unwrap()).map_err(|_| ())?;
    Ok((rev, gates_in(&rows, chats)?))
}

/// The plugin rows' revision now, `None` when the store keeps none.
pub(crate) fn plugin_rev(state: &State) -> Option<u64> {
    state.lock().unwrap().plugin_rev().ok()
}

/// The installed plugins' rows, parsed once per change to them.
pub(crate) fn plugin_rows(
    store: &polymux_store::Store,
) -> rusqlite::Result<Arc<Vec<super::hotpath::Row<Record>>>> {
    Ok(rows_at(store)?.1)
}

/// The rows with the revision they were read at, `None` when the store has none.
pub(crate) fn rows_at(
    store: &polymux_store::Store,
) -> rusqlite::Result<(Option<u64>, Arc<Vec<super::hotpath::Row<Record>>>)> {
    static ROWS: super::hotpath::Rows<Record> = super::hotpath::Rows::new();
    ROWS.read(store, |data| serde_json::from_str(data).ok())
}

fn gates_in(rows: &[super::hotpath::Row<Record>], chats: &[String]) -> Result<Vec<ChatGate>, ()> {
    let mut chats = chats.to_vec();
    chats.sort();
    chats.dedup();
    let mut out = Vec::new();
    for saved in rows {
        let active: Vec<&String> = chats
            .iter()
            .filter(|chat| saved.chats.contains(chat))
            .collect();
        if active.is_empty() {
            continue;
        }
        let record = saved.info.as_ref().ok_or(())?;
        if !record
            .manifest
            .provides
            .iter()
            .any(|p| p == CAPABILITY_GATE)
        {
            continue;
        }
        for chat in active {
            out.push(ChatGate {
                plugin: saved.name.clone(),
                chat: chat.clone(),
                title: record.title.clone(),
            });
        }
    }
    Ok(out)
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Record {
    manifest: Manifest,
    state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    issue: String,
    source: String,
    title: String,
    symbol: String,
    kind: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Manifest {
    name: String,
    title: String,
    description: String,
    symbol: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    selected_symbol: String,
    version: String,
    kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    surface: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    page: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    activity: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    hide_close: bool,
    engines: Engines,
    #[serde(skip_serializing_if = "String::is_empty")]
    service: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skills: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    provides: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    settings: Vec<Setting>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hooks: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    events: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Engines {
    plugins: i64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Setting {
    key: String,
    title: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    default: Option<Value>,
}

#[derive(Clone, Serialize)]
struct SettingValue {
    #[serde(flatten)]
    setting: Setting,
    value: Value,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Tool {
    name: String,
    description: String,
    parameters: Value,
}

// contract.Plugin, in Go's document order; its chats answer null when Go's
// request carried none.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Plugin {
    name: String,
    title: String,
    description: String,
    symbol: String,
    selected_symbol: String,
    version: String,
    kind: String,
    surface: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hide_close: Option<bool>,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue: Option<String>,
    source: String,
    chats: Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MarketPlugin {
    name: String,
    title: String,
    description: String,
    symbol: String,
    author: String,
    homepage: String,
    kind: String,
    surface: String,
    version: String,
    source: String,
    compatible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    installed: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct Layout {
    switcher: Option<Vec<String>>,
    buttons: Option<Vec<Option<Vec<String>>>>,
}

#[derive(Serialize)]
struct PluginList {
    installed: Vec<Plugin>,
    layout: Layout,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct InstallRequest {
    name: String,
    version: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateRequest {
    #[serde(default)]
    chats: Option<Vec<String>>,
}

// The index documents, in Go's field order for the cached copy.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Index {
    format: i64,
    title: String,
    plugins: Vec<Entry>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Entry {
    name: String,
    title: String,
    description: String,
    symbol: String,
    author: String,
    homepage: String,
    kind: String,
    surface: String,
    versions: Vec<Release>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Release {
    version: String,
    publish_timestamp: i64,
    engines: Engines,
    source: Source,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Source {
    repository: String,
    commit: String,
    artifacts: std::collections::BTreeMap<String, Artifact>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Artifact {
    url: String,
    sha256: String,
}

/// What a card asking to install a bot-built plugin says about it.
pub(crate) struct Staged {
    pub(crate) name: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) service: bool,
}

/// Go's `Gated`: whether a gate plugin binds any of the chats, assumed when it can't tell.
pub(crate) fn gated(store: &polymux_store::Store, chats: &[String]) -> bool {
    let Ok(rows) = plugin_rows(store) else {
        return true;
    };
    for row in rows.iter() {
        if !row.chats.iter().any(|chat| chats.contains(chat)) {
            continue;
        }
        let Some(value) = &row.info else {
            return true;
        };
        if value
            .manifest
            .provides
            .iter()
            .any(|item| item == CAPABILITY_GATE)
        {
            return true;
        }
    }
    false
}

/// Go's `replaceable`: a bot can't overwrite a plugin that came from an index.
fn replaceable(store: &polymux_store::Store, name: &str) -> Result<(), String> {
    let Ok(rows) = store.plugins() else {
        return Ok(());
    };
    let Some(row) = rows.into_iter().find(|row| row.name == name) else {
        return Ok(());
    };
    match serde_json::from_str::<Record>(&row.data) {
        Ok(value) if value.source.starts_with(LOCAL_SOURCE) => Ok(()),
        _ => Err("A plugin with that name is already installed.".into()),
    }
}

/// A plugin a bot built starts its source with this.
const LOCAL_SOURCE: &str = "Made by ";

/// Go's `Stage`: checks a folder a bot built and keeps a copy until someone confirms it.
pub(crate) fn stage(
    store: &polymux_store::Store,
    plugins: &Path,
    folder: &Path,
) -> Result<Staged, String> {
    let manifest = read_manifest(folder)?;
    if manifest.version.is_empty() {
        return Err("The package needs a version.".into());
    }
    if !manifest.surface.is_empty() && manifest.surface != SURFACE_WEB {
        return Err("A local plugin's screen has to be a web page.".into());
    }
    if manifest
        .provides
        .iter()
        .any(|item| item != CAPABILITY_TOOLS)
    {
        return Err("A local plugin can only offer tools.".into());
    }
    replaceable(store, &manifest.name)?;
    if !manifest.service.is_empty()
        && !std::fs::metadata(folder.join(&manifest.service))
            .is_ok_and(|info| crate::sys::executable(&info, 0o100))
    {
        return Err("The package's service can't run.".into());
    }
    if !manifest.page.is_empty()
        && !std::fs::metadata(folder.join(&manifest.page)).is_ok_and(|info| !info.is_dir())
    {
        return Err("The package's page is missing.".into());
    }
    let target = plugins.join(".pending").join(&manifest.name);
    std::fs::remove_dir_all(&target)
        .or_else(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(err)
            }
        })
        .map_err(|err| err.to_string())?;
    let mut total = 0u64;
    if let Err(error) = copy_tree(folder, &target, &mut total) {
        let _ = std::fs::remove_dir_all(&target);
        return Err(error);
    }
    Ok(Staged {
        name: manifest.name.clone(),
        title: manifest.title.clone(),
        description: manifest.description.clone(),
        service: !manifest.service.is_empty(),
    })
}

fn copy_tree(source: &Path, target: &Path, total: &mut u64) -> Result<(), String> {
    let io = |err: std::io::Error| err.to_string();
    make_dir(target).map_err(io)?;
    let mut entries: Vec<_> = std::fs::read_dir(source)
        .map_err(io)?
        .collect::<Result<_, _>>()
        .map_err(io)?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let kind = entry.file_type().map_err(io)?;
        let into = target.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &into, total)?;
            continue;
        }
        if !kind.is_file() {
            return Err("A local plugin can only hold plain files.".into());
        }
        let info = entry.metadata().map_err(io)?;
        *total += info.len();
        if *total > PACKAGE_LIMIT {
            return Err("The package is too big.".into());
        }
        std::fs::copy(entry.path(), &into).map_err(io)?;
        crate::sys::set_mode(&into, crate::sys::mode(&info) & 0o777).map_err(io)?;
    }
    Ok(())
}

/// Go's `Adopt`: installs a staged plugin once someone confirms it, and turns it on in the
/// chat that asked.
pub(crate) async fn adopt(
    state: &State,
    plugins: &Path,
    host: &Arc<PluginHost>,
    name: &str,
    chat: &str,
    maker: &str,
) -> Result<(), String> {
    let staged = plugins.join(".pending").join(name);
    let known = |state: &State| {
        state
            .lock()
            .unwrap()
            .plugins()
            .is_ok_and(|rows| rows.iter().any(|row| row.name == name))
    };
    // A repeated answer finds its plugin already installed.
    if !staged.exists() && known(state) {
        return Ok(());
    }
    let manifest = read_manifest(&staged)?;
    replaceable(&state.lock().unwrap(), name)?;
    host.stop_service(name).await;
    swap(plugins, name, &staged).map_err(|err| err.to_string())?;
    let value = Record {
        state: STATE_READY.into(),
        source: format!("{LOCAL_SOURCE}{maker}"),
        title: manifest.title.clone(),
        symbol: manifest.symbol.clone(),
        kind: manifest.kind.clone(),
        manifest: manifest.clone(),
        ..Default::default()
    };
    let json = polymux_settings::to_json(&value).ok_or("The plugin could not be saved.")?;
    state
        .lock()
        .unwrap()
        .save_plugin(name, &json)
        .map_err(|err| err.to_string())?;
    if !manifest.service.is_empty() {
        host.launch(&manifest.name, &manifest.service, &manifest.provides);
    }
    let list = installed(state).map_err(|()| "The plugins could not be read.".to_owned())?;
    let mut chats = vec![chat.to_owned()];
    let Some(plugin) = list.iter().find(|item| item.name == name) else {
        return Err("The plugin is unknown.".into());
    };
    if plugin.kind == KIND_GLOBAL {
        return Err("Global plugins apply everywhere.".into());
    }
    if let Value::Array(known) = &plugin.chats {
        chats.extend(
            known
                .iter()
                .filter_map(Value::as_str)
                .filter(|item| *item != chat)
                .map(str::to_owned),
        );
    }
    state
        .lock()
        .unwrap()
        .set_plugin_chats(name, &chats)
        .map_err(|err| err.to_string())
}

#[cfg(test)]
#[path = "plugins_gate_tests.rs"]
mod gate_tests;
