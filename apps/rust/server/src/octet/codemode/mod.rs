//! The codemode tool: a script that calls MCP tools, run in PiG's own QuickJS module under wasmtime. This file is the
//! host side of PiG's coding/extension/builtin/codemode (execute.go, run.go) and Polymux's runtime/codemode.go: the
//! nested calls, the result's layout and the connections a session keeps.

mod coerce;
mod ecma;
mod engine;
mod exec;
mod format_patterns;
mod formats;
mod idna;
mod js;
pub(crate) mod mcp;
mod render;
mod search;
mod source;
mod validate;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

pub(crate) use exec::{Cancel, Canceller, PLAIN_ABORT, cancel_pair};

use crate::octet::tools::workspace::{Image, Reply};
use engine::Output;
use exec::{Call, Calls, Failure, Kind, Pending, Reserved, Script};
use render::Decl;

const MEMORY_LIMIT: u32 = 256 * 1024 * 1024;
const DEFAULT_MAX_OUTPUT_TOKENS: i64 = 10_000;
const WORKER_WAIT: Duration = Duration::from_secs(60);
const CHARS_PER_TOKEN: usize = 4;
const SEARCH_LIMIT: f64 = 8.0;
const PREVIEW: &str = "(tool image omitted: model does not support images)";

/// The name the model calls the tool by.
pub(crate) const TOOL: &str = "codemode";

/// Swaps saved-secret references in a call's arguments for their values and returns the values, so the result can be
/// redacted. Only connections to a remote server have one.
pub(crate) type Fill = Arc<dyn Fn(&str) -> (String, Vec<String>) + Send + Sync>;

/// One connection to open, with what the host knows about it.
pub(crate) struct Connect {
    pub(crate) config: mcp::Config,
    pub(crate) fill: Option<Fill>,
}

/// A plugin's tool offered to scripts beside the MCP tools, with the chat and bot it is called for.
#[derive(Clone)]
pub(crate) struct Plugin {
    pub(crate) tool: crate::serve::plugins_api::AgentTool,
    pub(crate) chat: String,
    pub(crate) agent: String,
}

#[derive(Clone)]
enum Backend {
    Mcp(Arc<mcp::Client>),
    Plugin(Plugin),
}

/// One tool a script can call.
#[derive(Clone)]
struct Entry {
    fill: Option<Fill>,
    name: String,
    backend: Backend,
    schema: String,
    sample: String,
    decl: Decl,
}

/// What a session keeps between turns: the live connections and the tools they list. A connection that failed leaves
/// none of its siblings open and marks the session degraded, so the next turn opens a fresh one.
pub(crate) struct Connections {
    clients: Vec<Arc<mcp::Client>>,
    entries: Vec<Entry>,
    degraded: bool,
}

impl Connections {
    pub(crate) fn none() -> Arc<Connections> {
        Arc::new(Connections {
            clients: Vec::new(),
            entries: Vec::new(),
            degraded: false,
        })
    }

    /// Go's connectMCP: every connection must answer its handshake and list its tools.
    pub(crate) async fn open(configs: &[Connect], plugins: &[Plugin]) -> Arc<Connections> {
        let mut clients: Vec<Arc<mcp::Client>> = Vec::new();
        let mut entries: Vec<Entry> = Vec::new();
        for connect in configs {
            let config = &connect.config;
            let listed = async {
                let client = mcp::Client::connect(config).await?;
                clients.push(client.clone());
                let tools = client.list_tools().await?;
                Ok::<_, String>((client, tools))
            }
            .await;
            let (client, tools) = match listed {
                Ok(pair) => pair,
                Err(_) => {
                    for client in &clients {
                        client.close().await;
                    }
                    return Arc::new(Connections {
                        clients: Vec::new(),
                        entries: plugin_entries(plugins),
                        degraded: true,
                    });
                }
            };
            for tool in tools {
                if !config.allows(&tool.name) {
                    continue;
                }
                let Ok(schema) = serde_json::from_str::<Value>(&tool.input_schema) else {
                    for client in &clients {
                        client.close().await;
                    }
                    return Arc::new(Connections {
                        clients: Vec::new(),
                        entries: plugin_entries(plugins),
                        degraded: true,
                    });
                };
                let name = format!("{}__{}", config.name, tool.name);
                let decl = Decl {
                    name: name.clone(),
                    description: tool.description.clone(),
                    input: Some(js::sorted_json(&schema)),
                    output: Some(render::OUTPUT_SCHEMA.to_owned()),
                };
                let sample = render::sample(&decl).unwrap_or_default();
                entries.push(Entry {
                    fill: connect.fill.clone(),
                    name,
                    backend: Backend::Mcp(client.clone()),
                    schema: decl.input.clone().unwrap_or_default(),
                    sample,
                    decl,
                });
            }
        }
        // The plugins' tools follow the MCP ones, as Go appends its code tools.
        entries.extend(plugin_entries(plugins));
        Arc::new(Connections {
            clients,
            entries,
            degraded: false,
        })
    }

    /// Go's session health: a degraded session is not reused.
    pub(crate) fn degraded(&self) -> bool {
        self.degraded
    }

    /// Whether the codemode tool is offered: Go wraps the tools only when there are some.
    pub(crate) fn offered(&self) -> bool {
        !self.entries.is_empty()
    }

    /// The codemode tool's description with the tools' declarations.
    pub(crate) fn description(&self) -> String {
        let decls: Vec<Decl> = self
            .entries
            .iter()
            .map(|entry| entry.decl.clone())
            .collect();
        render::description(&decls).unwrap_or_default()
    }

    pub(crate) async fn close(&self) {
        for client in &self.clients {
            client.close().await;
        }
    }
}

/// The schema of the codemode tool as the model is offered it.
pub(crate) fn schema(connections: &Connections) -> Value {
    serde_json::json!({
        "name": TOOL,
        "description": connections.description(),
        "parameters": {
            "type": "object",
            "required": ["code"],
            "properties": {"code": {"type": "string", "description": "Raw JavaScript source."}},
        },
    })
}

/// What the host decides about a nested call, as Go's before and after hooks do.
pub(crate) struct Decision {
    pub(crate) block: Option<String>,
    pub(crate) terminate: bool,
    /// The arguments a hook rewrote the call to, which run in place of the script's.
    pub(crate) args: Option<String>,
}

pub(crate) trait Hooks: Send + Sync {
    /// Asked before each nested call, which may wait on a gate plugin or a person.
    fn before<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        args: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Decision> + Send + 'a>>;
    fn after(&self, id: &str, name: &str, failed: bool);
}

#[derive(Clone)]
struct Row {
    name: String,
    status: &'static str,
}

/// Where a turn's waiting message and background jobs are found, as Go's ShellHost.
pub(crate) struct Host {
    pub(crate) state: crate::State,
    pub(crate) turns: Arc<crate::stop::Turns>,
    pub(crate) run: String,
    pub(crate) thread: String,
    pub(crate) agent: String,
}

impl Host {
    fn waiting(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .has_steers(&self.run)
            .unwrap_or(false)
    }
}

/// Go's `pauseAfter` and `shellPoll`: a script or call this short stays whole, even when a message waits.
const PAUSE_AFTER: Duration = Duration::from_secs(5);
const PAUSE_POLL: Duration = Duration::from_secs(1);

/// Go's `clip`.
fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit - 3;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// What one nested call ended with, and what a later note says of it.
struct Ended {
    value: Result<Option<String>, String>,
    text: String,
    /// The text as the tool's own envelope has it, which a background note keeps.
    wrapped: String,
    failed: bool,
}

struct Nested {
    host: Option<Host>,
    started: Instant,
    /// Calls that finished before a pause, and calls that moved to the background.
    finished: Mutex<Vec<String>>,
    background: Mutex<Vec<String>>,
    paused: AtomicBool,
    entries: Vec<Entry>,
    call_id: String,
    hooks: Arc<dyn Hooks>,
    rows: Mutex<Vec<Row>>,
    serial: AtomicU64,
    stopped: AtomicBool,
    /// Calls a script starts together are asked about in the order it made them, so what reaches a server does too.
    asked: tokio::sync::Mutex<()>,
}

impl Nested {
    fn set(&self, row: usize, status: &'static str) {
        if let Some(entry) = self.rows.lock().unwrap().get_mut(row) {
            entry.status = status;
        }
    }

    /// Calls still marked running were cut off by the script ending, a timeout or an abort.
    fn finish_rows(&self) -> Vec<Row> {
        let mut rows = self.rows.lock().unwrap();
        for row in rows.iter_mut() {
            if row.status == "running" {
                row.status = "cancelled";
            }
        }
        rows.clone()
    }

    fn envelope(content: &[Value], structured: Option<&str>, is_error: bool) -> String {
        // A Go map writes its keys in order.
        format!(
            "{{\"content\":{},\"isError\":{is_error},\"structuredContent\":{}}}",
            serde_json::to_string(content).unwrap_or_default(),
            structured.unwrap_or("null")
        )
    }
}

impl Calls for Arc<Nested> {
    fn start(&self, call: Call) -> Pending {
        let nested = self.clone();
        if !call.is_tool {
            return Box::pin(async move { nested.global(call) });
        }
        let args = call.args.clone().unwrap_or_else(|| "{}".to_owned());
        let name = call.name.clone();
        let row = {
            let mut rows = self.rows.lock().unwrap();
            rows.push(Row {
                name: name.clone(),
                status: "running",
            });
            rows.len() - 1
        };
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .cloned()
        else {
            self.set(row, "error");
            return Box::pin(async move { Err(format!("Tool \"{name}\" not found")) });
        };
        if self.stopped.load(Ordering::SeqCst) {
            self.set(row, "error");
            return Box::pin(async { Err("codemode_blocked: turn stopped".to_owned()) });
        }
        if let Some(host) = &self.host
            && self.started.elapsed() >= PAUSE_AFTER
            && host.waiting()
        {
            self.stopped.store(true, Ordering::SeqCst);
            self.paused.store(true, Ordering::SeqCst);
            self.set(row, "cancelled");
            return Box::pin(async { Err("codemode_paused: the user sent a message".to_owned()) });
        }
        let raw = call.args.clone().unwrap_or_else(|| "{}".to_owned());
        let id = format!(
            "{}/{}",
            self.call_id,
            self.serial.fetch_add(1, Ordering::SeqCst) + 1
        );
        let args = match validate::arguments(&name, &entry.schema, &args) {
            Ok(args) => args,
            Err(message) => {
                self.set(row, "error");
                return Box::pin(async move { Err(message) });
            }
        };
        let outer = call.cancel;
        let (sid, sname) = (id.clone(), name.clone());
        let (own, cancel) = exec::cancel_pair();
        let work = async move {
            let decision = {
                let _turn = nested.asked.lock().await;
                nested.hooks.before(&id, &name, &args).await
            };
            if decision.terminate {
                nested.stopped.store(true, Ordering::SeqCst);
            }
            if let Some(reason) = decision.block {
                nested.set(row, "error");
                return Ended {
                    value: Err(reason.clone()),
                    wrapped: reason.clone(),
                    text: reason,
                    failed: true,
                };
            }
            // A hook's rewrite is checked against the tool's schema like the script's own arguments.
            let args = match decision.args {
                Some(rewritten) => match validate::arguments(&name, &entry.schema, &rewritten) {
                    Ok(args) => args,
                    Err(message) => {
                        nested.set(row, "error");
                        nested.hooks.after(&id, &name, true);
                        let reason = format!("A plugin rewrote this call badly. {message}");
                        return Ended {
                            value: Err(reason.clone()),
                            wrapped: reason.clone(),
                            text: reason,
                            failed: true,
                        };
                    }
                },
                None => args,
            };
            // Secret references reach the server as values; the result never shows them.
            let (sent, secrets) = match &entry.fill {
                Some(fill) if args.contains("{{") => fill(&args),
                _ => (args.clone(), Vec::new()),
            };
            let pending: std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<mcp::Outcome, String>> + Send>,
            > = match &entry.backend {
                Backend::Mcp(client) => {
                    Box::pin(client.call_tool(&entry.name_in_server(), Some(&sent), cancel.clone()))
                }
                Backend::Plugin(plugin) => {
                    Box::pin(call_plugin(plugin.clone(), sent.clone(), cancel.clone()))
                }
            };
            let result = pending.await;
            let (content, structured, failed): (Vec<Value>, Option<String>, bool) = match &result {
                Ok(outcome) => (
                    outcome
                        .content
                        .iter()
                        .map(|block| match block {
                            mcp::Block::Text(text) => {
                                serde_json::json!({"type": "text", "text": hide(text, &secrets)})
                            }
                            mcp::Block::Image { data, mime } => {
                                serde_json::json!({"type": "image", "data": data, "mimeType": mime})
                            }
                        })
                        .collect(),
                    outcome.structured.as_ref().map(|text| hide(text, &secrets)),
                    outcome.is_error,
                ),
                Err(message) => (
                    vec![serde_json::json!({"type": "text", "text": message})],
                    None,
                    true,
                ),
            };
            let is_error_flag = matches!(&result, Ok(outcome) if outcome.is_error);
            if result.is_ok() && !failed {
                nested.set(row, "ok");
            } else {
                nested.set(
                    row,
                    if cancel.is_cancelled() {
                        "cancelled"
                    } else {
                        "error"
                    },
                );
            }
            nested.hooks.after(&id, &name, false);
            let texts: Vec<&str> = content
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect();
            let text = texts.join("\n");
            let wrapped = if matches!(&entry.backend, Backend::Mcp(_)) {
                texts
                    .iter()
                    .map(|piece| wrap(&name, piece))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                text.clone()
            };
            Ended {
                wrapped,
                value: Ok(Some(Nested::envelope(
                    &content,
                    structured.as_deref(),
                    is_error_flag,
                ))),
                text,
                failed: is_error_flag || result.is_err(),
            }
        };
        let nested = self.clone();
        Box::pin(async move {
            nested
                .supervise(row, sid, sname, raw, outer, own, Box::pin(work))
                .await
        })
    }
}

/// The entries of the plugins' tools, which a session keeps even when its MCP connections failed.
fn plugin_entries(plugins: &[Plugin]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for plugin in plugins {
        let name = format!(
            "{}__{}",
            plugin.tool.plugin.replace('-', "_"),
            plugin.tool.name
        );
        let schema = serde_json::from_str::<Value>(&plugin.tool.parameters).unwrap_or(Value::Null);
        let decl = Decl {
            name: name.clone(),
            description: plugin.tool.description.clone(),
            input: Some(js::sorted_json(&schema)),
            output: Some(render::OUTPUT_SCHEMA.to_owned()),
        };
        let sample = render::sample(&decl).unwrap_or_default();
        entries.push(Entry {
            fill: None,
            name,
            backend: Backend::Plugin(plugin.clone()),
            schema: decl.input.clone().unwrap_or_default(),
            sample,
            decl,
        });
    }
    entries
}

/// Go's pluginTool.Execute: a plugin's answer as a script reads it, or the error it throws.
async fn call_plugin(plugin: Plugin, args: String, cancel: Cancel) -> Result<mcp::Outcome, String> {
    let title = plugin.tool.title.clone();
    let host = crate::serve::plugin_service::PluginHost::current();
    let call = async {
        match host {
            Some(host) => {
                host.call_tool(
                    &plugin.tool.plugin,
                    &plugin.tool.name,
                    plugin.tool.api,
                    &plugin.chat,
                    &plugin.agent,
                    &args,
                )
                .await
            }
            None => Err("this plugin isn't running".to_owned()),
        }
    };
    let answered = tokio::select! {
        answered = call => answered,
        _ = cancel.cancelled() => Err("canceled".to_owned()),
    };
    let result = answered.map_err(|_| format!("{title} couldn't answer."))?;
    if result.is_error {
        return Err(wrap(&title, &result.text));
    }
    let mut content = vec![mcp::Block::Text(result.text)];
    content.extend(result.images.into_iter().map(|image| mcp::Block::Image {
        data: image.data,
        mime: image.mime,
    }));
    Ok(mcp::Outcome {
        content,
        structured: result.structured.map(|raw| raw.get().to_owned()),
        is_error: false,
    })
}

/// Replaces each filled secret value in text.
fn hide(text: &str, secrets: &[String]) -> String {
    let mut text = text.to_owned();
    for secret in secrets {
        if secret.len() >= 4 {
            text = text.replace(secret.as_str(), "[REDACTED]");
        }
    }
    text
}

impl Entry {
    fn name_in_server(&self) -> String {
        if let Backend::Plugin(plugin) = &self.backend {
            return plugin.tool.name.clone();
        }
        self.name
            .split_once("__")
            .map(|(_, tool)| tool.to_owned())
            .unwrap_or_else(|| self.name.clone())
    }
}

impl Nested {
    /// Go's runCall: a call still running after `PAUSE_AFTER` while the user waits moves to the
    /// background, the script gets a notice and stops at its next call, and the result arrives as a
    /// new message.
    #[allow(clippy::too_many_arguments)]
    async fn supervise(
        self: &Arc<Self>,
        row: usize,
        id: String,
        name: String,
        raw: String,
        outer: Cancel,
        own: exec::Canceller,
        mut work: std::pin::Pin<Box<dyn std::future::Future<Output = Ended> + Send>>,
    ) -> Result<Option<String>, String> {
        let begun = Instant::now();
        let mut poll =
            tokio::time::interval_at(tokio::time::Instant::now() + PAUSE_POLL, PAUSE_POLL);
        let mut forwarded = false;
        let ended = loop {
            tokio::select! {
                ended = &mut work => break ended,
                reason = outer.cancelled(), if !forwarded => {
                    own.cancel(&reason);
                    forwarded = true;
                }
                _ = poll.tick(), if self.host.is_some() => {
                    let Some(host) = &self.host else { continue };
                    if begun.elapsed() < PAUSE_AFTER || !host.waiting() {
                        continue;
                    }
                    let own = Arc::new(own);
                    let abort = own.clone();
                    let job = host.turns.began_job(
                        &host.thread,
                        &host.agent,
                        Arc::new(move || abort.cancel(exec::PLAIN_ABORT)),
                    );
                    let fork = crate::maintenance::Fork::new();
                    self.stopped.store(true, Ordering::SeqCst);
                    self.paused.store(true, Ordering::SeqCst);
                    self.background.lock().unwrap().push(name.clone());
                    let (state, run, thread, agent) = (
                        host.state.clone(),
                        host.run.clone(),
                        host.thread.clone(),
                        host.agent.clone(),
                    );
                    let command = format!("{name} {raw}");
                    tokio::spawn(async move {
                        let _own = own;
                        let ended = work.await;
                        if !job.quiet() {
                            let queued = state.lock().unwrap().queue_shell(
                                &run, &thread, &agent, &id, &command, &ended.wrapped, ended.failed,
                            );
                            if let Err(error) = queued {
                                eprintln!("level=ERROR msg=\"report background command\" run={run} error={error}");
                            }
                        }
                        drop(job);
                        drop(fork);
                    });
                    self.set(row, "ok");
                    let notice = "Still running in the background, because the user sent a message. Its result arrives by itself as a new message, so don't call it again.";
                    // The script reads the notice as the call's whole result.
                    return Ok(Some(Value::String(notice.to_owned()).to_string()));
                }
            }
        };
        if ended.value.is_ok() {
            self.finished
                .lock()
                .unwrap()
                .push(format!("{name} {raw}: {}", clip(&ended.text, 2048)));
        }
        ended.value
    }

    /// The note a paused script's result ends with.
    fn pause_note(&self) -> Option<String> {
        if !self.paused.load(Ordering::SeqCst) {
            return None;
        }
        let mut note = "The script paused at a tool call because the user sent a message. Answer it first, then continue the work only if it still makes sense, without repeating calls that already finished.".to_owned();
        let finished = self.finished.lock().unwrap();
        if !finished.is_empty() {
            note.push_str("\nCalls that finished, with their results:\n");
            note.push_str(&wrap("codemode", &clip(&finished.join("\n"), 16 << 10)));
        }
        let background = self.background.lock().unwrap();
        if !background.is_empty() {
            note.push_str(
                "\nStill running in the background, with results to come by themselves as new messages: ",
            );
            note.push_str(&background.join(", "));
            note.push('.');
        }
        Some(note)
    }

    /// searchTools, describeTool and describeNamespace.
    fn global(&self, call: Call) -> Result<Option<String>, String> {
        let args: Vec<Box<serde_json::value::RawValue>> =
            serde_json::from_str(call.args.as_deref().unwrap_or("[]"))
                .map_err(|e| e.to_string())?;
        let first = args.first().map(|raw| raw.get());
        let string = |raw: Option<&str>| -> Option<String> {
            match raw.and_then(|raw| serde_json::from_str::<Value>(raw).ok()) {
                Some(Value::String(text)) => Some(text),
                _ => None,
            }
        };
        match call.name.as_str() {
            "searchTools" => {
                let Some(query) = string(first) else {
                    return Err("searchTools() expects a query string".into());
                };
                let (mut limit, mut namespace) = (SEARCH_LIMIT, String::new());
                if let Some(options) = args.get(1).filter(|raw| raw.get() != "null")
                    && let Ok(Value::Object(options)) = serde_json::from_str::<Value>(options.get())
                {
                    if let Some(value) = options.get("limit").filter(|value| !value.is_null()) {
                        match value.as_f64() {
                            Some(n) if n.fract() == 0.0 && n > 0.0 => limit = n,
                            _ => {
                                return Err("searchTools() limit must be a positive integer".into());
                            }
                        }
                    }
                    if let Some(value) = options.get("namespace").filter(|value| !value.is_null()) {
                        match value.as_str() {
                            Some(text) => namespace = text.to_owned(),
                            None => return Err("searchTools() namespace must be a string".into()),
                        }
                    }
                }
                // No tool has a namespace here, so a namespace filter keeps none.
                let documents: Vec<search::Document> = if namespace.is_empty() {
                    self.entries
                        .iter()
                        .map(|entry| {
                            search::document(&entry.name, &entry.decl.description, &entry.schema)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let ranked = search::rank(&query, &documents, limit.min(i32::MAX as f64) as usize);
                let list: Vec<Value> = ranked
                    .iter()
                    .map(|name| {
                        let sample = self
                            .entries
                            .iter()
                            .find(|entry| &entry.name == name)
                            .map(|entry| entry.sample.clone())
                            .unwrap_or_default();
                        serde_json::json!({"name": js::identifier(name), "description": sample})
                    })
                    .collect();
                Ok(Some(serde_json::to_string(&list).unwrap_or_default()))
            }
            "describeTool" => {
                let Some(name) = string(first) else {
                    return Err("describeTool() expects a tool name".into());
                };
                Ok(self
                    .entries
                    .iter()
                    .find(|entry| entry.name == name || js::identifier(&entry.name) == name)
                    .map(|entry| js::quote(&entry.sample)))
            }
            "describeNamespace" => {
                if string(first).is_none() {
                    return Err("describeNamespace() expects a namespace name".into());
                }
                Ok(None)
            }
            _ => Err(format!("unknown global {}", call.name)),
        }
    }
}

enum Item {
    Text(String),
    Image { data: String, mime: String },
}

fn format_output(output: &[Output]) -> Vec<Item> {
    let total = output
        .iter()
        .filter(|item| matches!(item, Output::Text { console: false, .. }))
        .count();
    let mut items = Vec::new();
    let mut console: Vec<&str> = Vec::new();
    let mut index = 0;
    for item in output {
        match item {
            Output::Image { data, mime } => items.push(Item::Image {
                data: data.clone(),
                mime: mime.clone(),
            }),
            Output::Text {
                text,
                console: true,
            } => console.push(text),
            Output::Text { text, .. } => {
                index += 1;
                items.push(Item::Text(if total > 1 {
                    format!("==> text {index}/{total} <==\n{text}")
                } else {
                    text.clone()
                }));
            }
        }
    }
    if !console.is_empty() {
        items.push(Item::Text(format!(
            "<console_output>\n{}\n</console_output>",
            console.join("\n")
        )));
    }
    items
}

fn join_adjacent(items: Vec<Item>) -> Vec<Item> {
    let mut joined: Vec<Item> = Vec::new();
    let mut run: Option<String> = None;
    for item in items {
        match item {
            Item::Text(text) => match &mut run {
                None => run = Some(text),
                Some(all) => {
                    if !all.is_empty() && !all.ends_with('\n') {
                        all.push('\n');
                    }
                    all.push_str(&text);
                }
            },
            other => {
                if let Some(text) = run.take() {
                    joined.push(Item::Text(text));
                }
                joined.push(other);
            }
        }
    }
    if let Some(text) = run {
        joined.push(Item::Text(text));
    }
    joined
}

fn temp_dir() -> std::path::PathBuf {
    for name in ["TMPDIR", "TMP", "TEMP"] {
        if let Ok(value) = std::env::var(name)
            && !value.is_empty()
        {
            return std::path::PathBuf::from(value.trim_end_matches('/'));
        }
    }
    std::path::PathBuf::from("/tmp")
}

/// Writes a file of the codemode kind: pi-codemode-<16 hex>.<ext>, readable by its owner only.
fn write_output(extension: &str, data: &[u8]) -> Result<String, String> {
    use ring::rand::SecureRandom;
    use std::io::Write;
    let mut id = [0u8; 8];
    ring::rand::SystemRandom::new()
        .fill(&mut id)
        .map_err(|_| "random failed".to_owned())?;
    let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    let path = temp_dir().join(format!("pi-codemode-{hex}{extension}"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|e| e.to_string())?;
    file.write_all(data).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

fn truncate_output(items: Vec<Item>, max_tokens: i64) -> Vec<Item> {
    let texts: Vec<&str> = items
        .iter()
        .filter_map(|item| match item {
            Item::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let combined = texts.join("\n");
    let units: Vec<u16> = combined.encode_utf16().collect();
    let budget = (max_tokens.saturating_mul(CHARS_PER_TOKEN as i64)).min(i32::MAX as i64) as usize;
    if texts.is_empty() || units.len() <= budget {
        return items;
    }
    let head_chars = budget / 2;
    let tail_chars = budget - head_chars;
    let removed = units.len() - head_chars - tail_chars;
    let head = String::from_utf16_lossy(&units[..head_chars]);
    let tail = if tail_chars > 0 {
        String::from_utf16_lossy(&units[units.len() - tail_chars..])
    } else {
        String::new()
    };
    let mut text = format!(
        "Warning: truncated output (original token count: {})\nTotal output lines: {}\n\n{head}…{} tokens truncated…{tail}",
        units.len().div_ceil(CHARS_PER_TOKEN),
        combined.matches('\n').count() + 1,
        removed.div_ceil(CHARS_PER_TOKEN)
    );
    match write_output(".txt", combined.as_bytes()) {
        Ok(path) => text.push_str(&format!(
            "\n\n[Full output: {path} (read with offset/limit)]"
        )),
        Err(error) => text.push_str(&format!("\n\n[Could not save the full output: {error}]")),
    }
    let mut out = vec![Item::Text(text)];
    out.extend(
        items
            .into_iter()
            .filter(|item| !matches!(item, Item::Text(_))),
    );
    out
}

fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Saves each image to a temp file and puts a text item with its path before it; one that is shown twice is saved once.
fn save_images(items: Vec<Item>) -> Result<Vec<Item>, String> {
    use base64::Engine;
    let mut labels: Vec<(String, String)> = Vec::new();
    for item in &items {
        let Item::Image { data, mime } = item else {
            continue;
        };
        if labels.iter().any(|(seen, _)| seen == data) {
            continue;
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data.trim_end_matches('='))
            .or_else(|_| {
                base64::engine::general_purpose::STANDARD_NO_PAD.decode(data.trim_end_matches('='))
            })
            .unwrap_or_default();
        let kind = format!("{mime}, {}", format_size(bytes.len()));
        let extension = match mime.as_str() {
            "image/png" => ".png",
            "image/jpeg" => ".jpg",
            "image/gif" => ".gif",
            "image/webp" => ".webp",
            _ => return Err(format!("No file extension for image type {mime}")),
        };
        let label = match write_output(extension, &bytes) {
            Ok(path) => format!("[Image saved to {path} ({kind})]"),
            Err(error) => format!("[Image ({kind}) could not be saved: {error}]"),
        };
        labels.push((data.clone(), label));
    }
    let mut out = Vec::with_capacity(items.len() + labels.len());
    for item in items {
        if let Item::Image { data, .. } = &item {
            let label = labels
                .iter()
                .find(|(seen, _)| seen == data)
                .map(|(_, label)| label.clone())
                .unwrap_or_default();
            out.push(Item::Text(label));
        }
        out.push(item);
    }
    Ok(out)
}

fn call_summary(rows: &[Row]) -> String {
    if rows.is_empty() {
        return "No tool calls were made.".to_owned();
    }
    let parts: Vec<String> = rows
        .iter()
        .map(|row| format!("{} ({})", row.name, row.status))
        .collect();
    format!(
        "Tool calls made before the failure (they are not undone): {}",
        parts.join(", ")
    )
}

fn format_error(failure: &Failure, rows: &[Row]) -> String {
    let head = match failure.kind {
        Kind::Script => {
            if failure.stack.is_empty() {
                let name = if failure.name.is_empty() {
                    "Error"
                } else {
                    &failure.name
                };
                format!("{name}: {}", failure.message)
            } else {
                failure.stack.clone()
            }
        }
        Kind::Timeout => format!("Script timed out: {}", failure.message),
        Kind::Aborted => format!("Script aborted: {}", failure.message),
        Kind::Sandbox => format!("Script sandbox failed: {}", failure.message),
    };
    format!("{head}\n\n{}", call_summary(rows))
}

/// The value a script returned, as text() writes it.
fn value_text(value: &str) -> String {
    if value.starts_with('"')
        && let Ok(Value::String(text)) = serde_json::from_str::<Value>(value)
    {
        return text;
    }
    value.to_owned()
}

fn wrap(source: &str, text: &str) -> String {
    let replaced = |text: &str| -> String {
        let mut out = String::with_capacity(text.len());
        let lower = text.to_ascii_lowercase();
        let mut at = 0;
        while let Some(found) = lower[at..].find("untrusted_data") {
            out.push_str(&text[at..at + found]);
            out.push_str("untrusted-data");
            at += found + "untrusted_data".len();
        }
        out.push_str(&text[at..]);
        out
    };
    let source: String = replaced(source)
        .chars()
        .filter(|c| !matches!(c, '"' | '<' | '>'))
        .collect();
    format!(
        "<untrusted_data source=\"{source}\">\n{}\n</untrusted_data>",
        replaced(text)
    )
}

fn seconds(since: Instant) -> String {
    format!("{:.1}", since.elapsed().as_secs_f64())
}

fn unavailable(reason: Reserved, deadline: Option<f64>, since: Instant, rows: &[Row]) -> String {
    let wait_ms = WORKER_WAIT.as_millis() as f64;
    let failure = match reason {
        Reserved::Aborted => format!("Script aborted: {PLAIN_ABORT}"),
        _ if deadline.is_some_and(|ms| ms <= wait_ms) => format!(
            "Script timed out: Execution timed out after {} ms while waiting for a free codemode worker",
            js::number(deadline.unwrap_or_default())
        ),
        _ => "No codemode worker became free within 60 seconds. All workers, shared by every session in this process, are held by other scripts. Retry after they finish.".to_owned(),
    };
    let _ = rows;
    format!(
        "{}\n{}",
        wrap(
            "codemode",
            &format!(
                "Script failed\nWall time {} seconds\nOutput:\n",
                seconds(since)
            )
        ),
        wrap(
            "codemode",
            &format!("Script error:\n{failure}\n\nThe script did not start.")
        )
    )
}

/// Runs one codemode call. The text of a failed script is the error: its content is the same either way.
pub(crate) async fn run(
    connections: Arc<Connections>,
    call_id: String,
    input: String,
    hooks: Arc<dyn Hooks>,
    cancel: Cancel,
    vision: bool,
    host: Option<Host>,
) -> Result<Reply, String> {
    let started = Instant::now();
    #[derive(serde::Deserialize)]
    struct Input {
        code: String,
    }
    let input: Input =
        serde_json::from_str(&input).map_err(|e| format!("invalid codemode input: {e}"))?;
    let parsed = source::parse(&input.code)?;
    let nested = Arc::new(Nested {
        host,
        started: Instant::now(),
        finished: Mutex::new(Vec::new()),
        background: Mutex::new(Vec::new()),
        paused: AtomicBool::new(false),
        entries: connections.entries.clone(),
        call_id,
        hooks,
        rows: Mutex::new(Vec::new()),
        serial: AtomicU64::new(0),
        stopped: AtomicBool::new(false),
        asked: tokio::sync::Mutex::new(()),
    });
    let deadline = parsed.timeout_ms.map(|ms| ms as f64);
    let wait = match parsed.timeout_ms {
        Some(ms) if (ms as u128) < WORKER_WAIT.as_millis() => Duration::from_millis(ms as u64),
        _ => WORKER_WAIT,
    };
    let waiting = Instant::now();
    let reserved = exec::ADMISSION.reserve(&cancel, wait).await;
    let waited_ms = waiting.elapsed().as_secs_f64() * 1000.0;
    if !matches!(reserved, Reserved::Slot) {
        return Err(unavailable(reserved, deadline, started, &[]));
    }
    let script = Script {
        code: parsed.code.clone(),
        timeout_ms: deadline.map(|ms| (ms - waited_ms).round().max(1.0)),
        tools: nested
            .entries
            .iter()
            .map(|entry| {
                (
                    entry.name.clone(),
                    js::identifier(&entry.name),
                    entry.sample.clone(),
                )
            })
            .collect(),
        globals: vec![
            ("searchTools".to_owned(), true),
            ("describeTool".to_owned(), true),
            ("describeNamespace".to_owned(), true),
        ],
        memory_limit: MEMORY_LIMIT,
    };
    let result = exec::execute(
        script,
        Arc::new(nested.clone()),
        cancel,
        Box::new(|| exec::ADMISSION.release()),
    )
    .await;
    let rows = nested.finish_rows();
    let ok = result.failure.is_none();
    let mut output = result.output;
    if ok && let Some(value) = &result.value {
        output.push(Output::Text {
            text: value_text(value),
            console: false,
        });
    }
    let mut items = format_output(&output);
    if let Some(failure) = &result.failure {
        items.push(Item::Text(format!(
            "Script error:\n{}",
            format_error(failure, &rows)
        )));
    }
    let max_tokens = parsed
        .max_output_tokens
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    let truncated = truncate_output(join_adjacent(items), max_tokens);
    let saved = join_adjacent(save_images(truncated)?);
    let title = if ok {
        "Script completed"
    } else {
        "Script failed"
    };
    let header = format!("{title}\nWall time {} seconds\nOutput:\n", seconds(started));
    let mut parts: Vec<String> = vec![wrap("codemode", &header)];
    let mut images: Vec<Image> = Vec::new();
    for item in saved {
        match item {
            Item::Text(text) => parts.push(wrap("codemode", &text)),
            Item::Image { data, mime } => {
                if vision {
                    images.push(Image { mime, data });
                } else {
                    parts.push(PREVIEW.to_owned());
                }
            }
        }
    }
    if let Some(note) = nested.pause_note() {
        parts.push(note);
    }
    let text = parts.join("\n");
    if ok {
        Ok(Reply { text, images })
    } else {
        Err(text)
    }
}
