//! The MCP client a session keeps for its connections, over stdio and Streamable HTTP, ported from PiG's mcp package
//! and Polymux's runtime/mcp.go: a handshake, the tool list, and calls that can be cancelled.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

use super::exec::Cancel;

pub(crate) const SUPPORTED_VERSIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// One bound of a request: Go's connect and list limit, and its call limit.
const CONNECT_LIMIT: Duration = Duration::from_secs(30);
const CALL_LIMIT_MS: u64 = 10 * 60 * 1000;

/// What a connection needs, with the headers and environment already filled.
#[derive(Clone, Debug, Default)]
pub(crate) struct Config {
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    /// Layered over the server's own environment, last value winning.
    pub(crate) env: Vec<(String, String)>,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) cwd: PathBuf,
    pub(crate) native_only: bool,
    pub(crate) read_only: bool,
}

impl Config {
    /// Go's allows: a native-only connection hides the browser tools.
    pub(crate) fn allows(&self, name: &str) -> bool {
        let browser = name == "get_browser_state" || name == "page" || name.starts_with("browser_");
        !self.native_only || !browser
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Tool {
    pub(crate) name: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) input_schema: String,
}

#[derive(Clone, Debug)]
pub(crate) enum Block {
    Text(String),
    Image { data: String, mime: String },
}

#[derive(Debug)]
pub(crate) struct Outcome {
    pub(crate) content: Vec<Block>,
    pub(crate) structured: Option<String>,
    pub(crate) is_error: bool,
}

type Answer = Result<Box<RawValue>, String>;
type Waiting = Arc<Mutex<HashMap<i64, oneshot::Sender<Answer>>>>;

fn null_raw() -> Box<RawValue> {
    RawValue::from_string("null".to_owned()).expect("null is JSON")
}

enum Wire {
    Stdio {
        writer: mpsc::UnboundedSender<Option<String>>,
        child: tokio::sync::Mutex<Option<Child>>,
    },
    Http {
        client: reqwest::Client,
        url: String,
        headers: BTreeMap<String, String>,
        session: Mutex<Option<String>>,
        protocol: Mutex<String>,
        issue: mpsc::UnboundedSender<(i64, String)>,
    },
}

pub(crate) struct Client {
    wire: Wire,
    waiting: Waiting,
    next: AtomicI64,
    closed: AtomicBool,
}

fn quote(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn valid_initialize(result: &Value) -> Option<String> {
    let version = result.get("protocolVersion").and_then(Value::as_str)?;
    let info = result.get("serverInfo")?;
    if !result.get("capabilities").is_some_and(Value::is_object)
        || !info.get("name").is_some_and(Value::is_string)
        || !info.get("version").is_some_and(Value::is_string)
        || result
            .get("instructions")
            .is_some_and(|value| !value.is_string())
        || !SUPPORTED_VERSIONS.contains(&version)
    {
        return None;
    }
    Some(version.to_owned())
}

impl Client {
    /// Starts the transport and completes the handshake; the caller bounds the time it takes.
    pub(crate) async fn connect(config: &Config) -> Result<Arc<Client>, String> {
        let waiting: Waiting = Arc::default();
        let wire = if !config.url.is_empty() {
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(quote)?;
            let (issue, queue) = mpsc::unbounded_channel();
            let wire = Wire::Http {
                client,
                url: config.url.clone(),
                headers: config.headers.clone(),
                session: Mutex::new(None),
                protocol: Mutex::new(SUPPORTED_VERSIONS[0].to_owned()),
                issue,
            };
            (wire, Some(queue))
        } else if !config.command.is_empty() {
            let mut command = Command::new(&config.command);
            command
                .args(&config.args)
                .current_dir(&config.cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            for (name, value) in &config.env {
                command.env(name, value);
            }
            let mut child = command.spawn().map_err(quote)?;
            let mut stdin = child.stdin.take().ok_or("MCP server has no stdin")?;
            let stdout = child.stdout.take().ok_or("MCP server has no stdout")?;
            let (writer, mut lines) = mpsc::unbounded_channel::<Option<String>>();
            tokio::spawn(async move {
                while let Some(Some(line)) = lines.recv().await {
                    if stdin.write_all(line.as_bytes()).await.is_err()
                        || stdin.write_all(b"\n").await.is_err()
                        || stdin.flush().await.is_err()
                    {
                        break;
                    }
                }
            });
            let answers = waiting.clone();
            let replies = writer.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    deliver(&answers, &line, &|reply| {
                        let _ = replies.send(Some(reply));
                    });
                }
                // The server ended: whatever still waits will not be answered.
                let mut waiting = answers.lock().unwrap();
                for (_, waiter) in waiting.drain() {
                    let _ = waiter.send(Err("MCP connection closed".to_owned()));
                }
            });
            (
                Wire::Stdio {
                    writer,
                    child: tokio::sync::Mutex::new(Some(child)),
                },
                None,
            )
        } else {
            return Err("MCP server needs a URL or command".into());
        };
        let (wire, queue) = wire;
        let client = Arc::new(Client {
            wire,
            waiting,
            next: AtomicI64::new(1),
            closed: AtomicBool::new(false),
        });
        if let Some(mut queue) = queue {
            let sender = client.clone();
            tokio::spawn(async move {
                while let Some((id, body)) = queue.recv().await {
                    let post = sender.clone();
                    tokio::spawn(async move { post.post(id, body).await });
                    // Requests reach the server in the order they were made.
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            });
        }
        let started = client.initialize().await;
        match started {
            Ok(()) => Ok(client),
            Err(error) => {
                client.close().await;
                Err(error)
            }
        }
    }

    async fn initialize(self: &Arc<Self>) -> Result<(), String> {
        let params = json!({"protocolVersion": SUPPORTED_VERSIONS[0], "capabilities": {},
            "clientInfo": {"name": "Polymux", "version": "0.1"}});
        let raw = tokio::time::timeout(
            CONNECT_LIMIT,
            self.request("initialize", Some(params.to_string()), None, CALL_LIMIT_MS),
        )
        .await
        .map_err(|_| "MCP request timed out after 30000ms".to_owned())??;
        let result: Value = serde_json::from_str(raw.get()).unwrap_or(Value::Null);
        let Some(version) = valid_initialize(&result) else {
            return Err("Invalid MCP initialize result".into());
        };
        if let Wire::Http { protocol, .. } = &self.wire {
            *protocol.lock().unwrap() = version;
        }
        self.notify("notifications/initialized", None).await
    }

    /// Lists every page of tools, as Go's ListTools does.
    pub(crate) async fn list_tools(self: &Arc<Self>) -> Result<Vec<Tool>, String> {
        tokio::time::timeout(CONNECT_LIMIT, self.list_all())
            .await
            .map_err(|_| "MCP request timed out after 30000ms".to_owned())?
    }

    async fn list_all(self: &Arc<Self>) -> Result<Vec<Tool>, String> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: Vec<String> = Vec::new();
        loop {
            let params = cursor
                .as_ref()
                .map(|cursor| json!({"cursor": cursor}).to_string());
            let raw = self
                .request("tools/list", params, None, CALL_LIMIT_MS)
                .await?;
            let page: Value = serde_json::from_str(raw.get()).unwrap_or(Value::Null);
            let Some(Value::Array(items)) = page.get("tools") else {
                return Err("Invalid MCP tools/list result".into());
            };
            for item in items {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or("Invalid MCP tools/list result")?;
                let schema = item
                    .get("inputSchema")
                    .filter(|schema| schema.is_object())
                    .ok_or("Invalid MCP tools/list result")?;
                tools.push(Tool {
                    name: name.to_owned(),
                    title: item
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    description: item
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    input_schema: serde_json::to_string(schema).unwrap_or_default(),
                });
            }
            match page.get("nextCursor").and_then(Value::as_str) {
                Some(next) if !next.is_empty() => {
                    if seen.iter().any(|past| past == next) || seen.len() >= 1000 {
                        return Err("MCP server returned a repeated tools/list cursor".into());
                    }
                    seen.push(next.to_owned());
                    cursor = Some(next.to_owned());
                }
                _ => return Ok(tools),
            }
        }
    }

    /// Starts one tool call. The request is queued before this returns, so calls reach the server in the order
    /// they were started; the future is what the call answers with.
    pub(crate) fn call_tool(
        self: &Arc<Self>,
        name: &str,
        arguments: Option<&str>,
        cancel: Cancel,
    ) -> impl std::future::Future<Output = Result<Outcome, String>> + Send + use<> {
        let params = match arguments {
            Some(arguments) => format!("{{\"name\":{},\"arguments\":{arguments}}}", json!(name)),
            None => format!("{{\"name\":{}}}", json!(name)),
        };
        let pending = self.issue("tools/call", Some(params));
        let client = self.clone();
        async move {
            let raw = client.finish(pending, &cancel, CALL_LIMIT_MS).await?;
            outcome(raw.get())
        }
    }

    async fn request(
        self: &Arc<Self>,
        method: &str,
        params: Option<String>,
        cancel: Option<&Cancel>,
        limit_ms: u64,
    ) -> Result<Box<RawValue>, String> {
        let pending = self.issue(method, params);
        match cancel {
            Some(cancel) => self.finish(pending, cancel, limit_ms).await,
            None => self.finish_unbound(pending, limit_ms).await,
        }
    }

    fn issue(
        self: &Arc<Self>,
        method: &str,
        params: Option<String>,
    ) -> Result<(i64, oneshot::Receiver<Answer>), String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("MCP connection closed".into());
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let body = match params {
            Some(params) => format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":{},\"params\":{params}}}",
                json!(method)
            ),
            None => format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":{}}}",
                json!(method)
            ),
        };
        let (answer, waiter) = oneshot::channel();
        self.waiting.lock().unwrap().insert(id, answer);
        match &self.wire {
            Wire::Stdio { writer, .. } => {
                let _ = writer.send(Some(body));
            }
            Wire::Http { issue, .. } => {
                let _ = issue.send((id, body));
            }
        }
        Ok((id, waiter))
    }

    async fn finish(
        self: &Arc<Self>,
        pending: Result<(i64, oneshot::Receiver<Answer>), String>,
        cancel: &Cancel,
        limit_ms: u64,
    ) -> Result<Box<RawValue>, String> {
        let (id, waiter) = pending?;
        tokio::select! {
            answer = waiter => answer.unwrap_or_else(|_| Err("MCP connection closed".to_owned())),
            reason = cancel.cancelled() => {
                self.abandon(id, &format!("AbortError: {reason}"));
                Err("MCP request aborted".into())
            }
            () = tokio::time::sleep(Duration::from_millis(limit_ms)) => {
                self.abandon(id, &format!("McpTimeoutError: MCP request timed out after {limit_ms}ms"));
                Err(format!("MCP request timed out after {limit_ms}ms"))
            }
        }
    }

    async fn finish_unbound(
        self: &Arc<Self>,
        pending: Result<(i64, oneshot::Receiver<Answer>), String>,
        limit_ms: u64,
    ) -> Result<Box<RawValue>, String> {
        let (id, waiter) = pending?;
        tokio::select! {
            answer = waiter => answer.unwrap_or_else(|_| Err("MCP connection closed".to_owned())),
            () = tokio::time::sleep(Duration::from_millis(limit_ms)) => {
                self.waiting.lock().unwrap().remove(&id);
                Err(format!("MCP request timed out after {limit_ms}ms"))
            }
        }
    }

    /// Stops waiting for a request and tells the server, as the protocol's cancellation does.
    fn abandon(self: &Arc<Self>, id: i64, reason: &str) {
        self.waiting.lock().unwrap().remove(&id);
        let client = self.clone();
        let params = json!({"requestId": id, "reason": reason});
        tokio::spawn(async move {
            let _ = client.notify("notifications/cancelled", Some(params)).await;
        });
    }

    async fn notify(self: &Arc<Self>, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        match &self.wire {
            Wire::Stdio { writer, .. } => {
                writer
                    .send(Some(message.to_string()))
                    .map_err(|_| "MCP connection closed".to_owned())?;
                Ok(())
            }
            Wire::Http { .. } => {
                let response = self.http(message.to_string()).await?;
                if response.status().is_success() {
                    Ok(())
                } else {
                    Err(format!("MCP HTTP error {}", response.status().as_u16()))
                }
            }
        }
    }

    async fn http(&self, body: String) -> Result<reqwest::Response, String> {
        let Wire::Http {
            client,
            url,
            headers,
            session,
            protocol,
            ..
        } = &self.wire
        else {
            return Err("not an HTTP connection".into());
        };
        let mut request = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", protocol.lock().unwrap().clone());
        if let Some(id) = session.lock().unwrap().clone() {
            request = request.header("Mcp-Session-Id", id);
        }
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        request.body(body).send().await.map_err(quote)
    }

    /// One queued HTTP request: its answer is delivered like a line of stdio output.
    async fn post(self: Arc<Self>, id: i64, body: String) {
        let outcome = self.http(body).await;
        let message = match outcome {
            Err(error) => Err(error),
            Ok(response) => {
                if let Wire::Http { session, .. } = &self.wire
                    && let Some(value) = response
                        .headers()
                        .get("mcp-session-id")
                        .and_then(|v| v.to_str().ok())
                {
                    *session.lock().unwrap() = Some(value.to_owned());
                }
                let status = response.status();
                let sse = response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("text/event-stream"));
                match response.bytes().await {
                    Err(error) => Err(quote(error)),
                    Ok(bytes) if !status.is_success() => Err(format!(
                        "MCP HTTP error {}: {}",
                        status.as_u16(),
                        String::from_utf8_lossy(&bytes)
                    )),
                    Ok(bytes) => answer_of(&bytes, sse, id),
                }
            }
        };
        if let Some(waiter) = self.waiting.lock().unwrap().remove(&id) {
            let _ = waiter.send(message);
        }
    }

    pub(crate) async fn close(self: &Arc<Self>) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        for (_, waiter) in self.waiting.lock().unwrap().drain() {
            let _ = waiter.send(Err("MCP connection closed".to_owned()));
        }
        match &self.wire {
            Wire::Stdio { child, writer } => {
                let _ = writer.send(None);
                if let Some(mut child) = child.lock().await.take() {
                    // Closing stdin asks a server to end; one that does not is stopped.
                    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
            }
            Wire::Http {
                client,
                url,
                headers,
                session,
                protocol,
                ..
            } => {
                let id = session.lock().unwrap().take();
                if let Some(id) = id {
                    let mut request = client
                        .delete(url)
                        .header("Mcp-Session-Id", id)
                        .header("MCP-Protocol-Version", protocol.lock().unwrap().clone());
                    for (name, value) in headers {
                        request = request.header(name.as_str(), value.as_str());
                    }
                    let _ = tokio::time::timeout(Duration::from_secs(5), request.send()).await;
                }
            }
        }
    }
}

/// One message from the server, with the result kept as it was written so its key order survives.
#[derive(serde::Deserialize)]
struct Incoming {
    id: Option<Value>,
    method: Option<String>,
    result: Option<Box<RawValue>>,
    error: Option<Value>,
}

fn error_text(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("MCP error")
        .to_owned()
}

fn answer(message: Incoming) -> Answer {
    match message.error {
        Some(error) => Err(error_text(&error)),
        None => Ok(message.result.unwrap_or_else(null_raw)),
    }
}

/// Routes one message the server sent: an answer to a waiting request, or a request of the server's own.
fn deliver(waiting: &Waiting, text: &str, reply: &dyn Fn(String)) {
    if text.trim_start().starts_with('[') {
        if let Ok(items) = serde_json::from_str::<Vec<Box<RawValue>>>(text) {
            for item in items {
                deliver(waiting, item.get(), reply);
            }
        }
        return;
    }
    let Ok(message) = serde_json::from_str::<Incoming>(text) else {
        return;
    };
    if let Some(method) = &message.method {
        // A request of the server's: a ping is answered, nothing else is offered.
        if let Some(id) = &message.id {
            let answer = if method == "ping" {
                json!({"jsonrpc": "2.0", "id": id, "result": {}})
            } else {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
            };
            reply(answer.to_string());
        }
        return;
    }
    let Some(id) = message.id.as_ref().and_then(Value::as_i64) else {
        return;
    };
    let waiter = waiting.lock().unwrap().remove(&id);
    if let Some(waiter) = waiter {
        let _ = waiter.send(answer(message));
    }
}

/// The answer to request id in an HTTP body: one JSON message, a batch, or an event stream.
fn answer_of(bytes: &[u8], sse: bool, id: i64) -> Answer {
    let pick = |text: &str| -> Option<Answer> {
        let items: Vec<Box<RawValue>> = if text.trim_start().starts_with('[') {
            serde_json::from_str(text).ok()?
        } else {
            vec![RawValue::from_string(text.to_owned()).ok()?]
        };
        for item in items {
            let Ok(message) = serde_json::from_str::<Incoming>(item.get()) else {
                continue;
            };
            if message.method.is_none() && message.id.as_ref().and_then(Value::as_i64) == Some(id) {
                return Some(answer(message));
            }
        }
        None
    };
    let text = String::from_utf8_lossy(bytes);
    if !sse {
        if serde_json::from_str::<Value>(&text).is_err() {
            return Err("MCP server sent invalid JSON".into());
        }
        return pick(&text).unwrap_or_else(|| Err("MCP server did not answer the request".into()));
    }
    let mut data: Vec<&str> = Vec::new();
    for line in text.lines().chain(std::iter::once("")) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if !data.is_empty() {
                let joined = data.join("\n");
                data.clear();
                if let Some(found) = pick(&joined) {
                    return found;
                }
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
            data.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    Err("MCP server did not answer the request".into())
}

#[derive(serde::Deserialize)]
struct CallResult {
    content: Option<Value>,
    #[serde(rename = "structuredContent")]
    structured: Option<Box<RawValue>>,
    #[serde(rename = "isError")]
    is_error: Option<Value>,
}

/// Removes the whitespace outside strings, as encoding/json's Compact does.
pub(crate) fn compact(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let (mut in_string, mut escaped) = (false, false);
    for c in raw.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if !matches!(c, ' ' | '\t' | '\n' | '\r') {
            out.push(c);
        }
    }
    out
}

/// Go's validateCallToolResult and ToLLMContent: the blocks a model sees, the structured content and the error flag.
fn outcome(raw: &str) -> Result<Outcome, String> {
    let invalid = || "Invalid MCP tools/call result".to_owned();
    let result: CallResult = serde_json::from_str(raw).map_err(|_| invalid())?;
    let blocks = match &result.content {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return Err(invalid()),
    };
    let structured = result
        .structured
        .as_ref()
        .map(|value| compact(value.get()))
        .filter(|value| value != "null");
    let mut content: Vec<Block> = blocks.iter().map(block).collect();
    if content.is_empty()
        && let Some(structured) = &structured
    {
        let text = match super::js::parse(structured) {
            Some(value) => super::validate::pretty(&value),
            None => structured.clone(),
        };
        content.push(Block::Text(text));
    }
    Ok(Outcome {
        content,
        structured,
        is_error: matches!(result.is_error, Some(Value::Bool(true))),
    })
}

fn member(block: &Value, name: &str) -> String {
    match block.get(name) {
        None => "undefined".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) => "null".to_owned(),
        Some(other) => other.to_string(),
    }
}

fn block(block: &Value) -> Block {
    match member(block, "type").as_str() {
        "text" => Block::Text(member(block, "text")),
        "image" => Block::Image {
            data: member(block, "data"),
            mime: member(block, "mimeType"),
        },
        "audio" => Block::Text(format!("[audio {} omitted]", member(block, "mimeType"))),
        "resource_link" => Block::Text(format!(
            "{}: {}",
            member(block, "name"),
            member(block, "uri")
        )),
        "resource" => {
            let Some(resource) = block.get("resource").filter(|r| r.is_object()) else {
                return Block::Text("[unsupported MCP content resource]".into());
            };
            if resource.get("text").is_some() {
                return Block::Text(member(resource, "text"));
            }
            let mime = match resource.get("mimeType") {
                Some(Value::Null) | None => "unknown type".to_owned(),
                Some(_) => member(resource, "mimeType"),
            };
            if mime.starts_with("image/") {
                return Block::Image {
                    data: member(resource, "blob"),
                    mime,
                };
            }
            Block::Text(format!(
                "[binary resource {} ({mime}) omitted]",
                member(resource, "uri")
            ))
        }
        other => Block::Text(format!("[unsupported MCP content {other}]")),
    }
}
