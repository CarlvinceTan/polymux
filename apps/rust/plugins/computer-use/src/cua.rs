//! The cua-driver driver: the desktop and the browser through one long-lived `cua-driver mcp`
//! session. One lane owns the connection, including initialization. No action is retried.

use crate::spec::{Args, Image, Spec, ToolResult};
use polymux_plugin_kit::json::{compacted, go_json, go_numbers, raw_field};
use polymux_plugin_kit::proc::spawn_error;
use polymux_plugin_kit::random_text;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::{Instant, sleep, timeout, timeout_at};

/// Labels embedded output; it is advisory, since trust comes from the process chain.
const HOST_ID: &str = "com.flarehq.polymux.server";
const LINE_LIMIT: u64 = 16 << 20;
pub const DEADLINE: &str = "context deadline exceeded";
const CANCELED: &str =
    "driver call canceled; a dispatched action may already have run: context deadline exceeded";

pub struct Cua {
    pub command: String,
    /// Runs the driver inside this process's TCC chain, so Polymux Server's own Accessibility and
    /// Screen Recording grants apply and CuaDriver.app needs none.
    pub embedded: bool,
    pub lane: Mutex<Option<Connection>>,
}

pub struct Connection {
    child: Child,
    /// The embedded daemon the proxy talks to, if any.
    pub daemon: Option<Child>,
    /// The private folder holding the daemon's socket.
    pub dir: Option<tempfile::TempDir>,
    stdin: ChildStdin,
    lines: BufReader<ChildStdout>,
    next: i64,
    session: String,
}

#[derive(Debug, Deserialize)]
pub struct DriverTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "inputSchema", deserialize_with = "raw_field")]
    pub schema: Option<Box<RawValue>>,
}

pub fn driver_path() -> String {
    if let Ok(path) = std::env::var("POLYMUX_CUA_DRIVER")
        && !path.is_empty()
    {
        return path;
    }
    if let Some(path) = polymux_plugin_kit::proc::which("cua-driver") {
        return path.to_string_lossy().into_owned();
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    [
        PathBuf::from("/Applications/CuaDriver.app/Contents/MacOS/cua-driver"),
        home.join(".local/bin/cua-driver"),
        PathBuf::from("/opt/homebrew/bin/cua-driver"),
        PathBuf::from("/usr/local/bin/cua-driver"),
    ]
    .into_iter()
    .find(|path| path.exists())
    .map_or_else(
        || "cua-driver".into(),
        |path| path.to_string_lossy().into_owned(),
    )
}

/// Runs `serve --embedded` as a direct child, which keeps it in this process's TCC chain, and
/// waits until its private socket accepts connections.
async fn start_daemon(command: &str) -> Result<(Child, tempfile::TempDir), String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .prefix("polymux-cua-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|error| polymux_plugin_kit::os_error(&error))?;
    let socket = dir.path().join("driver.sock");
    let mut daemon = Command::new(command)
        .args(["serve", "--embedded", "--socket"])
        .arg(&socket)
        .env("CUA_DRIVER_EMBEDDED", "1")
        .env("CUA_DRIVER_HOST_BUNDLE_ID", HOST_ID)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("can't start cua-driver: {}", spawn_error(command, &error)))?;
    for _ in 0..100 {
        if UnixStream::connect(&socket).await.is_ok() {
            return Ok((daemon, dir));
        }
        if let Ok(Some(_)) = daemon.try_wait() {
            return Err("cua-driver stopped before it was ready".into());
        }
        sleep(Duration::from_millis(100)).await;
    }
    let _ = daemon.start_kill();
    Err("cua-driver did not become ready".into())
}

async fn launch(command: &str, embedded: bool) -> Result<Connection, String> {
    let mut args = vec!["mcp".to_string()];
    let (daemon, dir) = if embedded {
        let (daemon, dir) = start_daemon(command).await?;
        args.extend(["--embedded".into(), "--socket".into()]);
        args.push(
            dir.path()
                .join("driver.sock")
                .to_string_lossy()
                .into_owned(),
        );
        (Some(daemon), Some(dir))
    } else {
        (None, None)
    };
    let mut cmd = Command::new(command);
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if embedded {
        cmd.env("CUA_DRIVER_EMBEDDED", "1")
            .env("CUA_DRIVER_HOST_BUNDLE_ID", HOST_ID);
    }
    let mut child = cmd
        .spawn()
        .map_err(|error| format!("can't start cua-driver: {}", spawn_error(command, &error)))?;
    let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    Ok(Connection {
        child,
        daemon,
        dir,
        stdin,
        lines: BufReader::new(stdout),
        next: 0,
        session: format!("polymux-{}", random_text()),
    })
}

#[derive(Deserialize)]
struct Reply {
    #[serde(default, deserialize_with = "raw_field")]
    id: Option<Box<RawValue>>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default, deserialize_with = "raw_field")]
    result: Option<Box<RawValue>>,
    #[serde(default)]
    error: Option<Failure>,
}

#[derive(Deserialize)]
struct Failure {
    #[serde(default)]
    message: Option<String>,
}

impl Connection {
    /// Sends one JSON-RPC request and returns the raw text of its result ("" when it had none).
    async fn send(&mut self, method: &str, params: &Value) -> Result<String, String> {
        self.next += 1;
        let id = self.next;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.write(&go_json(&request)).await?;
        loop {
            let mut line = Vec::new();
            let read = (&mut self.lines)
                .take(LINE_LIMIT + 1)
                .read_until(b'\n', &mut line)
                .await
                .map_err(|error| polymux_plugin_kit::os_error(&error))?;
            if read == 0 {
                return Err("cua-driver stopped".into());
            }
            if line.last() == Some(&b'\n') {
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
            } else if line.len() as u64 > LINE_LIMIT {
                return Err("bufio.Scanner: token too long".into());
            }
            let reply: Reply = if line.is_empty() {
                return Err("unexpected end of JSON input".into());
            } else {
                serde_json::from_slice(&line).map_err(|error| error.to_string())?
            };
            if reply.method.as_deref().is_some_and(|m| !m.is_empty()) {
                if let Some(id) = reply.id {
                    let refusal = format!(
                        "{{\"error\":{{\"code\":-32601,\"message\":\"Not supported\"}},\"id\":{},\"jsonrpc\":\"2.0\"}}",
                        compacted(&id).get()
                    );
                    self.write(&refusal).await?;
                }
                continue;
            }
            if reply.id.as_ref().map(|id| id.get()) != Some(id.to_string().as_str()) {
                continue;
            }
            if let Some(error) = reply.error {
                return Err(error.message.unwrap_or_default());
            }
            return Ok(reply
                .result
                .map(|r| r.get().to_string())
                .unwrap_or_default());
        }
    }

    async fn write(&mut self, text: &str) -> Result<(), String> {
        let line = format!("{text}\n");
        let sent = async {
            self.stdin.write_all(line.as_bytes()).await?;
            self.stdin.flush().await
        };
        sent.await
            .map_err(|error| polymux_plugin_kit::os_error(&error))
    }

    async fn initialize(&mut self) -> Result<(), String> {
        let params = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "polymux-computer-use", "version": "1"},
        });
        self.send("initialize", &params).await?;
        self.write(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await
    }

    /// Stops the proxy and its embedded daemon and removes the socket folder.
    fn interrupt(&mut self) {
        if let Some(daemon) = &mut self.daemon {
            let _ = daemon.start_kill();
        }
        self.dir.take();
        let _ = self.child.start_kill();
    }

    async fn stop(mut self) {
        self.interrupt();
        let _ = self.child.wait().await;
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.interrupt();
    }
}

impl Cua {
    pub fn new(command: String, embedded: bool) -> Cua {
        Cua {
            command,
            embedded,
            lane: Mutex::new(None),
        }
    }

    /// Runs one JSON-RPC request on the driver's lane, starting the driver if it isn't running.
    /// Past `deadline` the driver is stopped, since a call can't be taken back.
    pub async fn request(
        &self,
        deadline: Instant,
        method: &str,
        params: Value,
    ) -> Result<String, String> {
        let guard = timeout_at(deadline, self.lane.lock())
            .await
            .map_err(|_| DEADLINE.to_string())?;
        if Instant::now() >= deadline {
            return Err(DEADLINE.into());
        }
        let mut slot = Slot { guard, armed: true };
        let fresh = slot.guard.is_none();
        if fresh {
            *slot.guard = Some(launch(&self.command, self.embedded).await?);
        }
        let outcome = timeout_at(deadline, async {
            let conn = slot.guard.as_mut().unwrap();
            if fresh {
                conn.initialize().await?;
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let mut params = params;
            if method == "tools/call"
                && let Some(args) = params.get_mut("arguments").and_then(Value::as_object_mut)
            {
                args.insert("session".into(), conn.session.clone().into());
            }
            conn.send(method, &params).await.map(Some)
        })
        .await;
        match outcome {
            Ok(Ok(Some(result))) => {
                slot.armed = false;
                Ok(result)
            }
            Ok(Err(error)) => {
                slot.stop().await;
                Err(error)
            }
            Ok(Ok(None)) | Err(_) => {
                slot.stop().await;
                Err(CANCELED.into())
            }
        }
    }

    pub async fn tools(&self, deadline: Instant) -> Result<Vec<DriverTool>, String> {
        let answer = self.request(deadline, "tools/list", json!({})).await?;
        #[derive(Deserialize)]
        struct Listed {
            #[serde(default)]
            tools: Option<Vec<DriverTool>>,
        }
        serde_json::from_str::<Listed>(&answer)
            .map(|listed| listed.tools.unwrap_or_default())
            .map_err(|_| "cua-driver sent a tool list that can't be read".to_string())
    }

    pub async fn call(
        &self,
        deadline: Instant,
        tool: &str,
        mut args: Args,
    ) -> Result<ToolResult, String> {
        if tool == "browser_prepare" && args.get("allow_launch") == Some(&Value::Bool(true)) {
            args.insert("profile".into(), json!({"mode": "isolated_new"}));
        }
        let mut arguments = Value::Object(args);
        go_numbers(&mut arguments);
        let answer = self
            .request(
                deadline,
                "tools/call",
                json!({"name": tool, "arguments": arguments}),
            )
            .await?;
        Ok(render(&answer))
    }

    /// Ends the driver's session and stops it.
    pub async fn close(&self) {
        let mut lane = self.lane.lock().await;
        if let Some(mut conn) = lane.take() {
            let params = json!({"name": "end_session", "arguments": {"session": conn.session}});
            let _ = timeout(Duration::from_secs(1), conn.send("tools/call", &params)).await;
            conn.stop().await;
        }
    }
}

/// The lane held for one request. If the request is dropped part-way, the connection is stopped,
/// since the driver may be in the middle of an action.
struct Slot<'a> {
    guard: MutexGuard<'a, Option<Connection>>,
    armed: bool,
}

impl Slot<'_> {
    async fn stop(&mut self) {
        self.armed = false;
        if let Some(conn) = self.guard.take() {
            conn.stop().await;
        }
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.guard.take();
        }
    }
}

/// Turns an MCP tool result into text and pictures.
pub fn render(answer: &str) -> ToolResult {
    #[derive(Deserialize)]
    struct Answer {
        #[serde(default)]
        content: Option<Vec<Block>>,
        #[serde(default, rename = "structuredContent", deserialize_with = "raw_field")]
        structured: Option<Box<RawValue>>,
        #[serde(default, rename = "isError")]
        is_error: Option<bool>,
    }
    #[derive(Deserialize)]
    struct Block {
        #[serde(default, rename = "type")]
        kind: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        data: Option<String>,
        #[serde(default, rename = "mimeType")]
        mime_type: Option<String>,
    }
    let Ok(result) = serde_json::from_str::<Answer>(answer) else {
        return ToolResult::error("cua-driver sent an answer that can't be read.");
    };
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for block in result.content.unwrap_or_default() {
        match block.kind.as_deref() {
            Some("text") => texts.push(block.text.unwrap_or_default()),
            Some("image") => images.push(Image {
                data: block.data.unwrap_or_default(),
                mime_type: block.mime_type.unwrap_or_default(),
            }),
            _ => {}
        }
    }
    let structured = result.structured.filter(|raw| raw.get() != "null");
    if texts.is_empty()
        && let Some(raw) = &structured
    {
        texts.push(raw.get().to_string());
    }
    let is_error = result.is_error.unwrap_or(false);
    let mut text = texts.join("\n");
    if is_error {
        text = format!("Error: {text}");
    }
    if text.is_empty() {
        text = "Done.".into();
    }
    ToolResult {
        text,
        images,
        structured: structured.map(|raw| compacted(&raw)),
        is_error,
    }
}

/// What the model may ask cua-driver for. Only single, inspectable calls are exposed: no scripts,
/// nested steps, clipboard, file transfer, process termination or driver configuration.
pub static SPEC: Spec = Spec {
    reads: &[
        ("list_apps", ""),
        ("list_windows", "app pid"),
        ("get_screen_size", ""),
        ("get_desktop_state", "max_image_dimension"),
        (
            "get_window_state",
            "pid window_id query since max_elements max_depth tree_format include_screenshot include_accessibility_tree max_image_dimension",
        ),
        (
            "get_browser_state",
            "pid window_id tab_id target_id query include_screenshot snapshot_format scope_ref continuation",
        ),
    ],
    actions: &[
        ("launch_app", "bundle_id"),
        ("click", "pid window_id element_token x y"),
        ("type_text", "pid window_id element_token text"),
        ("press_key", "pid window_id element_token key modifiers"),
        ("scroll", "pid window_id x y direction amount"),
        ("browser_prepare", "pid window_id strategy allow_launch"),
        ("browser_navigate", "tab_id target_id url"),
        ("browser_click", "tab_id target_id ref x y"),
        ("browser_type", "tab_id target_id ref text"),
    ],
    check,
    missing: "If a call says cua-driver lacks permission, tell the user to grant Accessibility and Screen Recording to Polymux Server under Settings > General > Permissions on that computer.",
};

fn positive(args: &Args, key: &str) -> bool {
    args.get(key)
        .and_then(Value::as_f64)
        .is_some_and(|value| value > 0.0 && value <= f64::from(u32::MAX) && value.fract() == 0.0)
}

fn check(tool: &str, args: &Args) -> String {
    match tool {
        "click" | "type_text" | "press_key" | "scroll" | "get_window_state" => {
            if !positive(args, "pid") || !positive(args, "window_id") {
                return "An exact pid and window_id are required.".into();
            }
        }
        "browser_prepare" => {
            let launch = args.get("allow_launch") == Some(&Value::Bool(true)) && args.len() == 1;
            if !launch {
                let strategy = args.get("strategy").and_then(Value::as_object);
                let exact = args.len() == 3
                    && strategy.is_some_and(|s| {
                        s.len() == 1 && s.get("kind") == Some(&Value::from("existing_profile"))
                    })
                    && positive(args, "pid")
                    && positive(args, "window_id");
                if !exact {
                    return "Prepare an isolated browser with allow_launch:true, or specify an exact window and the existing_profile strategy.".into();
                }
            }
        }
        "browser_navigate" | "browser_click" | "browser_type" => {
            let text = |key: &str| {
                args.get(key)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            if text("target_id").is_empty() || text("tab_id").is_empty() {
                return "An exact target_id and tab_id are required.".into();
            }
        }
        _ => {}
    }
    if tool == "browser_navigate" {
        let raw = args.get("url").and_then(Value::as_str).unwrap_or("");
        if !crate::url::is_http(raw) {
            return "Browser navigation requires an HTTP(S) URL without credentials.".into();
        }
    }
    String::new()
}
