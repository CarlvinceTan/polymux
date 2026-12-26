use super::hotpath::client;
use crate::sys::{DirBuilderExt, OpenOptionsExt};
use crate::{Body, State, full, response};
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{HeaderMap, Request, Response, StatusCode, header};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, OpenOptions},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    process::Command,
    sync::{Notify, watch},
};

const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const HEALTHY_AFTER: Duration = Duration::from_secs(60);
const RESTART_LIMIT: usize = 5;
const RESTART_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
];
const QUICK_WAIT: Duration = Duration::from_secs(3);
const QUICK_LIMIT: usize = 64 << 10;

#[derive(Clone, Default)]
pub(crate) struct Publish {
    pub(crate) api: String,
    pub(crate) device: String,
    /// Issues channel plugins their restricted client tokens.
    pub(crate) clients: Option<crate::auth::Auth>,
}

#[derive(Clone, Default, Debug, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Transport {
    pub(crate) plugin: String,
    pub(crate) title: String,
    pub(crate) state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) api: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) device: String,
}

pub(crate) struct PluginHost {
    state: State,
    dir: PathBuf,
    publish: Publish,
    services: Mutex<HashMap<String, Arc<ServiceHandle>>>,
}

struct ServiceHandle {
    endpoint: RwLock<Option<(String, String)>>,
    stop: watch::Sender<bool>,
    done: Notify,
    finished: AtomicBool,
}

impl ServiceHandle {
    fn new() -> (Arc<Self>, watch::Receiver<bool>) {
        let (stop, rx) = watch::channel(false);
        (
            Arc::new(Self {
                endpoint: RwLock::new(None),
                stop,
                done: Notify::new(),
                finished: AtomicBool::new(false),
            }),
            rx,
        )
    }

    fn publish(&self, endpoint: Option<(String, String)>) {
        super::hotpath::policy_changed();
        *self.endpoint.write().unwrap() = endpoint;
        super::hotpath::policy_changed();
    }

    fn current(&self) -> Option<(String, String)> {
        self.endpoint.read().unwrap().clone()
    }

    async fn shutdown(&self) {
        self.stop.send_replace(true);
        let notified = self.done.notified();
        if !self.finished.load(Ordering::Acquire) {
            notified.await;
        }
    }

    fn mark_done(&self) {
        self.finished.store(true, Ordering::Release);
        self.done.notify_waiters();
    }
}

static HOST: OnceLock<Arc<PluginHost>> = OnceLock::new();

/// A plugin tool's answer, which goes back to the model.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct ToolResult {
    pub(crate) text: String,
    pub(crate) images: Vec<ToolImage>,
    #[serde(rename = "isError")]
    pub(crate) is_error: bool,
    pub(crate) structured: Option<Box<serde_json::value::RawValue>>,
}

/// A gate plugin's answer to POST /gate: anything short of an allow blocks the call.
#[derive(Default)]
pub(crate) struct GateAnswer {
    pub(crate) allow: bool,
    pub(crate) reason: String,
    pub(crate) ask: Option<GateAsk>,
    /// The plugin says this answer depends only on the call and its own rules, so it may be reused until either moves.
    pub(crate) cache: bool,
}

#[derive(Default)]
pub(crate) struct GateAsk {
    pub(crate) title: String,
    pub(crate) detail: String,
    pub(crate) options: Vec<GateOption>,
}

#[derive(Default)]
pub(crate) struct GateOption {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) outcome: String,
}

/// A member of a JSON object the way Go's decoder finds a struct field: by its exact name, else ignoring case.
fn member<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    name: &str,
) -> Option<&'a serde_json::Value> {
    object.get(name).or_else(|| {
        object
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    })
}

/// Go's decoding of a string field: absent and null leave it empty, any other type is an error.
fn text(object: &serde_json::Map<String, serde_json::Value>, name: &str) -> Option<String> {
    match member(object, name) {
        None | Some(serde_json::Value::Null) => Some(String::new()),
        Some(serde_json::Value::String(text)) => Some(text.clone()),
        Some(_) => None,
    }
}

/// Go's decoding of a struct: null is a zero value, an object fills what it names, anything else is an error.
fn object(
    value: &serde_json::Value,
) -> Option<std::borrow::Cow<'_, serde_json::Map<String, serde_json::Value>>> {
    match value {
        serde_json::Value::Null => Some(std::borrow::Cow::Owned(Default::default())),
        serde_json::Value::Object(map) => Some(std::borrow::Cow::Borrowed(map)),
        _ => None,
    }
}

/// `bytes` as text the way Go's JSON decoder reads strings: every byte that is not valid UTF-8 becomes U+FFFD on its
/// own, where `String::from_utf8_lossy` folds a truncated sequence into one.
fn go_lossy(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                text.push_str(valid);
                return text;
            }
            Err(error) => {
                let (valid, bad) = rest.split_at(error.valid_up_to());
                text.push_str(std::str::from_utf8(valid).unwrap_or_default());
                text.push('\u{FFFD}');
                rest = &bad[1..];
            }
        }
    }
}

impl GateAnswer {
    /// Go's `json.Unmarshal` into `plugins.Decision`: fields match without regard to case, null leaves a field
    /// empty, and a field of the wrong type fails the whole answer.
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        // Go's decoder reads each byte of invalid UTF-8 inside a string as U+FFFD, one for each byte.
        let value: serde_json::Value = serde_json::from_str(&go_lossy(bytes)).ok()?;
        let top = object(&value)?;
        let allow = match member(&top, "allow") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(allow)) => *allow,
            Some(_) => return None,
        };
        let reason = text(&top, "reason")?;
        let cache = match member(&top, "cache") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(cache)) => *cache,
            Some(_) => return None,
        };
        let ask = match member(&top, "ask") {
            None | Some(serde_json::Value::Null) => None,
            Some(ask) => {
                let ask = object(ask)?;
                let options = match member(&ask, "options") {
                    None | Some(serde_json::Value::Null) => Vec::new(),
                    Some(serde_json::Value::Array(items)) => items
                        .iter()
                        .map(|item| {
                            let item = object(item)?;
                            Some(GateOption {
                                id: text(&item, "id")?,
                                label: text(&item, "label")?,
                                outcome: text(&item, "outcome")?,
                            })
                        })
                        .collect::<Option<Vec<_>>>()?,
                    Some(_) => return None,
                };
                Some(GateAsk {
                    title: text(&ask, "title")?,
                    detail: text(&ask, "detail")?,
                    options,
                })
            }
        };
        Some(Self {
            allow,
            reason,
            ask,
            cache,
        })
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct ToolImage {
    pub(crate) data: String,
    #[serde(rename = "mimeType")]
    pub(crate) mime: String,
}

/// How many pictures one call can add to the context, and how large its structured output may be.
const MAX_TOOL_IMAGES: usize = 4;
const MAX_STRUCTURED: usize = 1 << 20;

impl PluginHost {
    /// The host the running server owns, for the turns that call plugin tools.
    pub(crate) fn current() -> Option<Arc<PluginHost>> {
        HOST.get().cloned()
    }

    /// Go's CallTool: POST /tools/{tool} on the plugin's service, with the bounds its API version gets.
    pub(crate) async fn call_tool(
        &self,
        plugin: &str,
        tool: &str,
        api: i64,
        chat: &str,
        agent: &str,
        args: &str,
    ) -> Result<ToolResult, String> {
        let unit = self
            .services
            .lock()
            .unwrap()
            .get(plugin)
            .cloned()
            .ok_or("this plugin isn't running")?;
        let (address, token) = unit.current().ok_or("service isn't running")?;
        let (wait, limit) = if api >= 7 {
            (Duration::from_secs(600), 16usize << 20)
        } else {
            (QUICK_WAIT, QUICK_LIMIT)
        };
        let body = format!(
            "{{\"chat\":{},\"agent\":{},\"args\":{}}}",
            serde_json::to_string(chat).unwrap_or_default(),
            serde_json::to_string(agent).unwrap_or_default(),
            if args.trim().is_empty() { "null" } else { args }
        );
        let response = client()
            .post(format!("http://{address}/tools/{tool}"))
            .timeout(wait)
            .header("Authorization", format!("Bearer {token}"))
            .body(body)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(format!("service answered {}", response.status().as_u16()));
        }
        let bytes = response.bytes().await.map_err(|error| error.to_string())?;
        let bytes = &bytes[..bytes.len().min(limit)];
        let mut result: ToolResult =
            serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        result
            .images
            .retain(|image| !image.data.is_empty() && image.mime.starts_with("image/"));
        result.images.truncate(MAX_TOOL_IMAGES);
        if let Some(structured) = &result.structured
            && (structured.get().len() > MAX_STRUCTURED || structured.get() == "null")
        {
            result.structured = None;
        }
        Ok(result)
    }

    /// Go's `service.post(ctx, "/gate", call, &decision, quick)`: a gate plugin's answer, or nothing when its service
    /// isn't running or answers badly.
    pub(crate) async fn post_gate(&self, plugin: &str, body: String) -> Option<GateAnswer> {
        let unit = self.services.lock().unwrap().get(plugin).cloned()?;
        let (address, token) = unit.current()?;
        let bytes = super::hotpath::post(&address, &token, "/gate", body, QUICK_WAIT, QUICK_LIMIT).await?;
        GateAnswer::decode(&bytes)
    }

    /// POSTs to a hook or event route on a plugin's service: the answer's bytes, or nothing when it isn't running or
    /// doesn't answer 200 within `wait`.
    pub(crate) async fn post_hook(
        &self,
        plugin: &str,
        path: &str,
        body: String,
        wait: Duration,
    ) -> Option<Bytes> {
        let unit = self.services.lock().unwrap().get(plugin).cloned()?;
        let (address, token) = unit.current()?;
        super::hotpath::post(&address, &token, path, body, wait, QUICK_LIMIT).await
    }

    pub(crate) fn new(state: State, data: &Path, publish: Publish) -> Arc<Self> {
        let host = Arc::new(Self {
            state,
            dir: data.join("plugins"),
            publish,
            services: Mutex::new(HashMap::new()),
        });
        let _ = HOST.set(host.clone());
        host
    }

    pub(crate) fn launch(self: &Arc<Self>, name: &str, service_rel: &str, provides: &[String]) {
        if service_rel.is_empty() {
            return;
        }
        let home = self.dir.join(name);
        let root = home.join("package");
        let binary = super::plugins_api::service_file(&root, service_rel);
        let data = home.join("data");
        let mut env = vec![(
            "POLYMUX_PLUGIN_SETTINGS".to_owned(),
            data.join("settings.json").to_string_lossy().into_owned(),
        )];
        if let Some(driver) = bundled_driver() {
            env.push(("POLYMUX_CUA_DRIVER".to_owned(), driver));
        }
        if provides.iter().any(|cap| cap == super::plugins_api::CAPABILITY_CHANNEL)
            && let Some(token) = self.publish.clients.as_ref().and_then(|auth| auth.issue_client(name))
        {
            env.push(("POLYMUX_CLIENT_API".to_owned(), self.publish.api.clone()));
            env.push(("POLYMUX_CLIENT_TOKEN".to_owned(), token.to_string()));
        }
        if provides.iter().any(|cap| cap == "transport") {
            env.push(("POLYMUX_PUBLISH_API".to_owned(), self.publish.api.clone()));
            env.push((
                "POLYMUX_PUBLISH_DEVICE".to_owned(),
                self.publish.device.clone(),
            ));
        }
        let (handle, stop_rx) = ServiceHandle::new();
        self.services
            .lock()
            .unwrap()
            .insert(name.to_owned(), handle.clone());
        let host = self.clone();
        let name = name.to_owned();
        tokio::spawn(async move {
            supervise(host, handle, stop_rx, name, binary, root, data, env).await;
        });
    }

    /// Revokes a removed channel plugin's client token.
    pub(crate) fn forget_client(&self, name: &str) {
        if let Some(auth) = &self.publish.clients {
            auth.remove_client(name);
        }
    }

    pub(crate) async fn stop_service(&self, name: &str) {
        let unit = self.services.lock().unwrap().remove(name);
        if let Some(unit) = unit {
            unit.shutdown().await;
        }
    }

    pub(crate) async fn stop_all(&self) {
        let units: Vec<Arc<ServiceHandle>> = {
            let mut map = self.services.lock().unwrap();
            map.drain().map(|(_, unit)| unit).collect()
        };
        for unit in &units {
            unit.stop.send_replace(true);
        }
        for unit in units {
            unit.shutdown().await;
        }
    }

    pub(crate) async fn forward(
        &self,
        name: &str,
        clean_path: &str,
        request: Request<Incoming>,
    ) -> Option<Response<Body>> {
        let unit = self.services.lock().unwrap().get(name).cloned()?;
        let (address, token) = unit.current()?;
        // A request that may change the plugin's rules retires the gate decisions cached under them.
        let reads = matches!(*request.method(), hyper::Method::GET | hyper::Method::HEAD);
        if !reads {
            super::hotpath::policy_changed();
        }
        let reply = proxy_request(&address, &token, clean_path, request).await;
        if !reads {
            super::hotpath::policy_changed();
        }
        Some(reply)
    }

    pub(crate) async fn transports(&self, ready: Vec<(String, String)>) -> Vec<Transport> {
        let mut handles = Vec::new();
        {
            let map = self.services.lock().unwrap();
            for (name, title) in ready {
                if let Some(unit) = map.get(&name).cloned() {
                    handles.push((name, title, unit));
                }
            }
        }
        let mut tasks = tokio::task::JoinSet::new();
        for (name, title, unit) in handles {
            tasks.spawn(async move {
                let mut report = match query_transport(&unit).await {
                    Ok(report) => report,
                    Err(()) => Transport {
                        state: "error".into(),
                        message: "The plugin isn't responding.".into(),
                        ..Default::default()
                    },
                };
                report.plugin = name;
                report.title = title;
                report
            });
        }
        let mut out = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            if let Ok(report) = joined {
                out.push(report);
            }
        }
        out.sort_by(|a, b| a.plugin.cmp(&b.plugin));
        out
    }
}

#[allow(clippy::too_many_arguments)]
async fn supervise(
    host: Arc<PluginHost>,
    handle: Arc<ServiceHandle>,
    mut stop: watch::Receiver<bool>,
    name: String,
    binary: PathBuf,
    root: PathBuf,
    data: PathBuf,
    extra_env: Vec<(String, String)>,
) {
    let mut failures = 0usize;
    loop {
        if *stop.borrow() {
            break;
        }
        let began = Instant::now();
        let outcome = run_once(
            &host, &handle, &mut stop, &name, &binary, &root, &data, &extra_env,
        )
        .await;
        handle.publish(None);
        if *stop.borrow() || outcome.is_ok() {
            break;
        }
        if began.elapsed() > HEALTHY_AFTER {
            failures = 0;
        }
        failures += 1;
        if failures >= RESTART_LIMIT {
            set_health(&host.state, &name, "failed", "The plugin stopped working.");
            break;
        }
        let delay = RESTART_DELAYS[(failures - 1).min(RESTART_DELAYS.len() - 1)];
        tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => break,
            _ = tokio::time::sleep(delay) => {}
        }
    }
    handle.mark_done();
}

#[allow(clippy::too_many_arguments)]
async fn run_once(
    host: &PluginHost,
    handle: &ServiceHandle,
    stop: &mut watch::Receiver<bool>,
    name: &str,
    binary: &Path,
    root: &Path,
    data: &Path,
    extra_env: &[(String, String)],
) -> Result<(), ()> {
    let port = free_port().ok_or(())?;
    let token = random_hex().ok_or(())?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data)
        .map_err(|_| ())?;
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(data.join("service.log"))
        .map_err(|_| ())?;
    let err_file = log_file.try_clone().map_err(|_| ())?;
    let mut cmd = Command::new(binary);
    cmd.current_dir(root)
        .env_clear()
        .env("HOME", std::env::var_os("HOME").unwrap_or_default())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("TMPDIR", std::env::temp_dir())
        .env("POLYMUX_PLUGIN_PORT", port.to_string())
        .env("POLYMUX_PLUGIN_TOKEN", &token)
        .env("POLYMUX_PLUGIN_DATA", data)
        .env("POLYMUX_PLUGIN_ROOT", root)
        .stdout(log_file)
        .stderr(err_file);
    // Windows programs need these to load system libraries and find their profile.
    #[cfg(windows)]
    for name in [
        "SystemRoot",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    let event = {
        let name = format!(r"Local\polymux-plugin-{}", random_hex().ok_or(())?);
        cmd.env(crate::sys::STOP_EVENT, &name);
        cmd.creation_flags(crate::sys::SUSPENDED);
        crate::sys::create_event(&name).map_err(|_| ())?
    };
    let mut child = cmd.spawn().map_err(|_| ())?;
    let _group = crate::sys::adopt(child.id()).map_err(|_| ())?;
    #[cfg(windows)]
    crate::sys::stop_with(&_group, event);
    let pid = child.id();
    let address = format!("127.0.0.1:{port}");
    enum StartOutcome {
        Exited,
        Stopped,
        Ready(bool),
    }
    let started = tokio::select! {
        _ = child.wait() => StartOutcome::Exited,
        _ = stop.wait_for(|stopped| *stopped) => StartOutcome::Stopped,
        healthy = wait_healthy(&address, &token) => StartOutcome::Ready(healthy),
    };
    match started {
        StartOutcome::Exited => return Err(()),
        StartOutcome::Stopped => {
            terminate_child(&mut child, pid).await;
            return Ok(());
        }
        StartOutcome::Ready(false) => {
            terminate_child(&mut child, pid).await;
            return Err(());
        }
        StartOutcome::Ready(true) => {}
    }
    handle.publish(Some((address, token)));
    set_health(&host.state, name, "ready", "");
    let stopped = tokio::select! {
        _ = child.wait() => false,
        _ = stop.wait_for(|stopped| *stopped) => true,
    };
    if stopped {
        terminate_child(&mut child, pid).await;
        Ok(())
    } else {
        Err(())
    }
}

async fn terminate_child(child: &mut tokio::process::Child, pid: Option<u32>) {
    if let Some(pid) = pid {
        crate::sys::terminate_group(pid);
    } else {
        let _ = child.start_kill();
    }
    if tokio::time::timeout(STOP_TIMEOUT, child.wait())
        .await
        .is_err()
    {
        if let Some(pid) = pid {
            crate::sys::kill_group(pid);
        } else {
            let _ = child.start_kill();
        }
        let _ = child.wait().await;
    }
}

async fn wait_healthy(address: &str, token: &str) -> bool {
    let url = format!("http://{address}/health");
    let deadline = Instant::now() + READY_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(resp) = client()
            .get(&url)
            .timeout(Duration::from_secs(2))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            && resp.status() == reqwest::StatusCode::OK
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

async fn query_transport(unit: &ServiceHandle) -> Result<Transport, ()> {
    let (address, token) = unit.current().ok_or(())?;
    let resp = client()
        .get(format!("http://{address}/transport"))
        .timeout(QUICK_WAIT)
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|_| ())?;
    if resp.status() != reqwest::StatusCode::OK {
        return Err(());
    }
    let body = resp.bytes().await.map_err(|_| ())?;
    if body.len() > QUICK_LIMIT {
        return Err(());
    }
    serde_json::from_slice::<Transport>(&body).map_err(|_| ())
}

async fn proxy_request(
    address: &str,
    token: &str,
    clean_path: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    let method = request.method().clone();
    let mut url = format!("http://{address}{clean_path}");
    if let Some(query) = request.uri().query() {
        url.push('?');
        url.push_str(query);
    }
    let req_headers = request.headers().clone();
    let Ok(body) = request.into_body().collect().await else {
        return bad_gateway();
    };
    let mut builder = client().request(method, &url);
    for (name, value) in &req_headers {
        if is_hop_by_hop(name.as_str())
            || name == header::HOST
            || name == header::COOKIE
            || name == header::AUTHORIZATION
        {
            continue;
        }
        builder = builder.header(name, value);
    }
    builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    let bytes: Bytes = body.to_bytes();
    if !bytes.is_empty() {
        builder = builder.body(bytes);
    }
    let Ok(upstream) = builder.send().await else {
        return bad_gateway();
    };
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers: HeaderMap = upstream.headers().clone();
    let Ok(payload) = upstream.bytes().await else {
        return bad_gateway();
    };
    let mut reply = Response::builder().status(status);
    for (name, value) in &headers {
        if is_hop_by_hop(name.as_str()) || name == header::CONTENT_LENGTH {
            continue;
        }
        reply = reply.header(name, value);
    }
    reply.body(full(payload)).unwrap_or_else(|_| bad_gateway())
}

fn bad_gateway() -> Response<Body> {
    response(
        StatusCode::BAD_GATEWAY,
        "text/plain; charset=utf-8",
        full("{\"code\":\"unavailable\",\"message\":\"The plugin isn't responding.\"}\n"),
    )
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "proxy-connection"
    )
}

fn set_health(state: &State, name: &str, new_state: &str, issue: &str) {
    let Ok(rows) = state.lock().unwrap().plugins() else {
        return;
    };
    for saved in rows {
        if saved.name != name {
            continue;
        }
        let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(&saved.data) else {
            continue;
        };
        let Some(obj) = doc.as_object_mut() else {
            continue;
        };
        let cur_state = obj.get("state").and_then(|v| v.as_str()).unwrap_or("");
        let cur_issue = obj.get("issue").and_then(|v| v.as_str()).unwrap_or("");
        if cur_state == new_state && cur_issue == issue {
            continue;
        }
        obj.insert("state".into(), serde_json::Value::String(new_state.into()));
        if issue.is_empty() {
            obj.remove("issue");
        } else {
            obj.insert("issue".into(), serde_json::Value::String(issue.into()));
        }
        if let Some(json) = polymux_settings::to_json(&doc) {
            let _ = state.lock().unwrap().save_plugin(name, &json);
        }
    }
}

fn bundled_driver() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let path = exe.parent()?.join("cua-driver");
    let meta = fs::metadata(&path).ok()?;
    if meta.is_file() && crate::sys::executable(&meta, 0o111) {
        Some(path.to_string_lossy().into_owned())
    } else {
        None
    }
}

fn free_port() -> Option<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    Some(listener.local_addr().ok()?.port())
}

fn random_hex() -> Option<String> {
    let mut bytes = [0u8; 32];
    SystemRandom::new().fill(&mut bytes).ok()?;
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    Some(out)
}

#[cfg(test)]
mod gate_answer_tests {
    use super::GateAnswer;

    #[test]
    fn reads_a_decision_like_go() {
        let decode = |text: &str| GateAnswer::decode(text.as_bytes());
        // Fields match without regard to case; null and unknown members are ignored.
        let answer = decode(r#"{"Allow":true,"REASON":null,"extra":[1]}"#).unwrap();
        assert!(answer.allow && answer.reason.is_empty() && answer.ask.is_none());
        // A null document is the empty decision.
        assert!(!decode("null").unwrap().allow);
        // A field of the wrong type, or a document that is not an object, fails.
        assert!(decode(r#"{"allow":"yes"}"#).is_none());
        assert!(decode("[]").is_none());
        assert!(decode(r#"{"ask":{"title":5}}"#).is_none());
        assert!(decode(r#"{"ask":{"options":{"id":"a"}}}"#).is_none());
        let ask = decode(r#"{"Ask":{"TITLE":"Run?","detail":null,"Options":[null,{"ID":"a","outcome":"allow"}]}}"#)
            .unwrap()
            .ask
            .unwrap();
        assert_eq!(
            (ask.title.as_str(), ask.detail.as_str(), ask.options.len()),
            ("Run?", "", 2)
        );
        assert_eq!(ask.options[1].id, "a");
    }
}

#[cfg(test)]
mod lossy_tests {
    use super::{GateAnswer, go_lossy};

    #[test]
    fn each_invalid_byte_is_its_own_replacement_character() {
        // A lone continuation byte, a truncated three-byte sequence and an encoded surrogate, as Go decodes them.
        let bytes = b"a\xffb\xe2\x82c\xed\xa0\x80d";
        assert_eq!(
            go_lossy(bytes),
            "a\u{FFFD}b\u{FFFD}\u{FFFD}c\u{FFFD}\u{FFFD}\u{FFFD}d"
        );
        assert_eq!(go_lossy("héllo".as_bytes()), "héllo");
    }

    #[test]
    fn a_gate_answer_with_bad_bytes_in_its_reason_still_decodes() {
        let answer = GateAnswer::decode(b"{\"allow\": false, \"reason\": \"Off \xff end\"}")
            .expect("decodes");
        assert!(!answer.allow);
        assert_eq!(answer.reason, "Off \u{FFFD} end");
    }
}

#[cfg(test)]
impl PluginHost {
    /// The process's host for tests, made on first use.
    pub(crate) fn for_tests(state: State) -> Arc<Self> {
        Self::current().unwrap_or_else(|| {
            Self::new(state, &std::env::temp_dir().join("polymux-plugin-tests"), Publish::default())
        })
    }

    /// Points a plugin's service at a running stub, as a started service would be.
    pub(crate) fn serve_stub(&self, name: &str, address: String) {
        let (handle, _stop) = ServiceHandle::new();
        handle.publish(Some((address, "token".to_owned())));
        self.services.lock().unwrap().insert(name.to_owned(), handle);
    }
}
