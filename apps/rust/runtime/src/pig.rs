//! PiG's request bodies and headers, reproduced over Octet's own codecs.
//!
//! Octet writes a provider's wire from its own rules. PiG's differ in small,
//! fixed ways (developer messages as strings, `msg_pi_N` ids, a placeholder
//! tool, the Claude Code system block, ...). A signed-in route runs this hook
//! on every request so the body that reaches the provider is the one PiG sends.

use async_trait::async_trait;
use octet_ai::{AiError, ProviderRequestContext, ProviderRequestHook};
use serde_json::{json, Value};

const CLAUDE_CODE_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const INTERLEAVED_BETA: &str = "interleaved-thinking-2025-05-14";
const INLINE_TOOLS_BETA: &str = "inline-tools-2026-09-15";
/// What the provider's last response carried, for the host's retry and fallback decisions.
#[derive(Default)]
pub struct Observed {
    /// The status of the last response; 0 while none arrived.
    pub status: u16,
    /// The headers that say when a provider is back.
    pub headers: Vec<(String, String)>,
}

/// Watches every response of the run, signed-in or not, without touching the request.
#[derive(Clone, Default)]
pub struct Observe(pub std::sync::Arc<std::sync::Mutex<Observed>>);

const RESET_HEADERS: [&str; 7] = [
    "retry-after-ms",
    "retry-after",
    "x-ratelimit-reset",
    "x-ratelimit-reset-requests",
    "x-ratelimit-reset-tokens",
    "anthropic-ratelimit-requests-reset",
    "anthropic-ratelimit-tokens-reset",
];

impl Observe {
    fn note(&self, status: http::StatusCode, headers: &http::HeaderMap) {
        let mut seen = self.0.lock().unwrap_or_else(|e| e.into_inner());
        seen.status = status.as_u16();
        seen.headers = RESET_HEADERS
            .iter()
            .filter_map(|name| {
                let value = headers.get(*name)?.to_str().ok()?;
                Some(((*name).to_owned(), value.to_owned()))
            })
            .collect();
    }
}

#[async_trait]
impl ProviderRequestHook for Observe {
    async fn before_request(
        &self,
        _context: &ProviderRequestContext,
        _payload: Value,
    ) -> Result<Option<Value>, AiError> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Observed::default();
        Ok(None)
    }

    async fn after_response(
        &self,
        _context: &ProviderRequestContext,
        status: http::StatusCode,
        headers: &http::HeaderMap,
    ) -> Result<(), AiError> {
        self.note(status, headers);
        Ok(())
    }
}

/// How a failed provider request ends the turn, as PiG's fallback layer settles it: a refusal (400, 413, 422 that is not
/// a usage limit) shows the provider's own reason, and anything else leaves the bot's model unavailable. The host also
/// gets what its retry and fallback policy reads: the status (0 when no response came), the headers that carry a reset
/// time, the provider's words, and whether any output had started.
pub fn provider_failure(
    error: &AiError,
    captured: Option<String>,
    observed: &Observed,
    started: bool,
    (api, provider): (&str, &str),
    refused_body: Option<Vec<u8>>,
) -> Value {
    let mut error = error;
    while let AiError::StreamFailure { inner, .. } = error {
        error = inner;
    }
    let mut report = json!({
        "kind": "unavailable",
        "status": observed.status,
        "headers": observed.headers.iter().cloned().collect::<std::collections::BTreeMap<_, _>>(),
        "started": started,
        "transport": matches!(error, AiError::Transport(_) | AiError::NetworkUnavailable(_)) && observed.status == 0,
        "text": error.to_string().chars().take(300).collect::<String>(),
    });
    if error.to_string().contains(CONTEXT_FULL) {
        report["context_full"] = json!(true);
    }
    if let AiError::Http(http) = error {
        let status = http.status.as_u16();
        let body = http.body_snippet.clone().unwrap_or_default();
        report["status"] = json!(status);
        report["body"] = json!(body);
        let lowered = body.to_lowercase();
        let quota = [
            "insufficient_quota",
            "usage_limit_reached",
            "usage limit",
            "quota exceeded",
            "quota_exceeded",
            "out of budget",
            "available balance",
            "subscription_sharing_usage_limit_exceeded",
        ]
        .iter()
        .any(|pattern| lowered.contains(pattern));
        if matches!(status, 400 | 413 | 422) && !quota {
            report["kind"] = json!("rejected");
            if let Some(text) =
                refused_body.and_then(|raw| crate::errtext::refusal(api, provider, status, &raw))
            {
                report["detail"] = json!(text);
                report["worded"] = json!(true);
                return report;
            }
            if let Some(text) = captured {
                report["detail"] = json!(text);
                return report;
            }
            let reason = match status {
                400 => "Bad Request",
                413 => "Request Entity Too Large",
                _ => "Unprocessable Entity",
            };
            let parsed: Option<Value> = serde_json::from_str(&body).ok();
            let fields = parsed
                .as_ref()
                .and_then(|value| value.get("error"))
                .filter(|field| field.is_object());
            let message = fields
                .and_then(|field| field["message"].as_str())
                .map_or_else(|| body.clone(), str::to_owned);
            let mut text = format!("{status} {reason}: {message}");
            if let Some(code) = fields
                .and_then(|field| field["code"].as_str())
                .filter(|code| !code.is_empty())
            {
                text.push_str(&format!(" ({code})"));
            }
            report["detail"] = json!(text);
        }
    }
    report
}

/// The error a request that leaves no room in the window ends with, before anything is sent.
pub const CONTEXT_FULL: &str = "context window full";

const PLACEHOLDER: &str = "__pi_deferred_placeholder__";

/// What the hook needs to know about one signed-in route.
#[derive(Clone)]
pub struct PigWire {
    pub api: String,
    pub provider: String,
    pub oauth: bool,
    pub facts: Value,
    pub has_tools: bool,
    /// PiG's output cap for the request, written into a chat body that carries none.
    pub max_output_tokens: u64,
    /// The thinking level the agent asked for ("off" for none), which PiG stamps on every reply it keeps.
    pub thinking: String,
    /// The model's context window: a request that leaves PiG no room to answer is not sent.
    pub window: u64,
    /// Present when the host hands out the current sign-in before each request.
    pub refresh: Option<Refresh>,
    /// The bot's earlier replies, which PiG's history carries with their usage and which anchor its estimate.
    pub history: History,
    /// When the request now in flight went out, for the reply's duration.
    pub requested: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    /// How many digits the conversation's number has.
    pub marker_digits: usize,
}

impl PigWire {
    /// PiG's history carries each reply's usage and duration; the pi-messages codec writes zeros and no duration.
    fn stamp(&self, payload: &mut Value, replies: &[Reply], results: &[Option<u64>]) {
        if self.api != "pi-messages" {
            return;
        }
        let Some(messages) = payload["context"]["messages"].as_array_mut() else {
            return;
        };
        let tools = messages
            .iter()
            .filter(|message| message["role"] == "toolResult")
            .count();
        if tools == results.len() {
            let mut known = results.iter();
            for message in messages
                .iter_mut()
                .filter(|message| message["role"] == "toolResult")
            {
                if let Some(Some(millis)) = known.next() {
                    message["durationMs"] = (*millis).into();
                }
            }
        }
        let mut sent: Vec<&mut Value> = messages
            .iter_mut()
            .filter(|message| message["role"] == "assistant")
            .collect();
        if sent.len() != replies.len() {
            return;
        }
        for (message, reply) in sent.iter_mut().zip(replies) {
            if let Some(usage) = message.get_mut("usage").and_then(Value::as_object_mut) {
                usage.insert("input".into(), reply.input.into());
                usage.insert("output".into(), reply.output.into());
                usage.insert("cacheRead".into(), reply.cache_read.into());
                usage.insert("cacheWrite".into(), reply.cache_write.into());
                usage.insert("totalTokens".into(), reply.total.into());
            }
            if let Some(millis) = reply.millis {
                message["durationMs"] = millis.into();
            }
        }
    }
}

/// Records the reply a turn just ended with.
pub fn note_reply(
    history: &History,
    requested: &std::sync::Mutex<Option<std::time::Instant>>,
    usage: &octet_ai::Usage,
    counts: bool,
) {
    // The entry now comes before a reply, which is what the estimate starts from.
    history.lock().unwrap_or_else(|e| e.into_inner()).change = None;
    let millis = requested
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .map(|started| started.elapsed().as_millis() as u64);
    history
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replies
        .push(Reply {
            input: usage.input_tokens,
            output: usage.output_tokens,
            cache_read: usage.cache_read_tokens,
            cache_write: usage.cache_write_tokens,
            total: usage.total_tokens,
            millis,
            counts,
        });
}

/// PiG sizes a transcript at 3.5 characters a token, counted in UTF-16 units, and an image at 4800 characters.
fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Go keeps the durable conversation's id in the system message ("\npolymux-conversation-id:" and its digits, joined to
/// the instructions with a blank line) and PiG counts it. The id is Go's own row number, which a run here does not have:
/// the host says how many digits its conversation number has (the order the data directory made them in).
fn marker(digits: usize) -> usize {
    1 + "polymux-conversation-id:".len() + digits.max(1) + 2
}

/// What a saved reply carried when PiG sent the history on: the provider's usage and how long the request took.
#[derive(Clone, Debug, Default)]
pub struct Reply {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total: u64,
    pub millis: Option<u64>,
    /// The reply ended normally, so its usage still describes the transcript before it.
    pub counts: bool,
}

impl Reply {
    /// PiG's `CalculateContextTokens`: the provider total, else the sum of its parts.
    fn tokens(&self) -> u64 {
        if self.total != 0 {
            self.total
        } else {
            self.input + self.output + self.cache_read + self.cache_write
        }
    }
}

/// Every reply and tool result of the conversation, oldest first, with how long the tool took where it is known.
#[derive(Default)]
pub struct Transcript {
    pub replies: Vec<Reply>,
    pub results: Vec<Option<u64>>,
    /// The configuration entry the turn added, which no reply has followed yet.
    pub change: Option<Change>,
    /// Every configuration entry PiG's history keeps, oldest first.
    pub log: Vec<Entry>,
    /// Where the log is kept between turns.
    pub sidecar: Option<std::path::PathBuf>,
    /// The run whose request is being built, so a resumed or retried run adds its entry once.
    pub run: String,
}

/// One system message of PiG's history: a configuration change as the durable store keeps it. PiG sends every one of
/// them, each before the message that followed it, on every later request, so the log keeps what each declared and said
/// when it was made, not what the bot is configured with now.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    pub run: String,
    /// How many messages of the transcript came before it.
    pub anchor: usize,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub added: Vec<Value>,
    #[serde(default)]
    pub removed: Vec<String>,
}

impl Entry {
    fn message(&self) -> Value {
        let mut message = json!({"role": "system", "content": "", "timestamp": 0});
        if let Some(text) = &self.instructions {
            message["sections"] = json!({"instructions": text});
        }
        if !self.added.is_empty() {
            message["toolsAdded"] = Value::Array(self.added.clone());
        }
        if !self.removed.is_empty() {
            message["toolsRemoved"] = self
                .removed
                .iter()
                .map(|name| json!({ "name": name }))
                .collect();
        }
        message
    }
}

/// The log a conversation kept, empty when it has none.
pub fn load_log(path: &std::path::Path) -> Vec<Entry> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_log(path: &std::path::Path, log: &[Entry]) {
    let Ok(bytes) = serde_json::to_vec(log) else {
        return;
    };
    let temporary = path.with_extension("system.tmp");
    if std::fs::write(&temporary, bytes).is_ok() {
        let _ = std::fs::rename(&temporary, path);
    }
}

/// PiG's `planTools`: tools that stay as they are keep their place and new ones follow, a changed declaration is removed
/// and declared again, and when that would not leave the desired order every offered tool is removed and every desired
/// one declared again. Returns the declarations to add and the names to remove.
fn plan_tools(offered: &[&Value], desired: &[Value]) -> (Vec<Value>, Vec<String>) {
    let kept: Vec<&Value> = offered
        .iter()
        .copied()
        .filter(|tool| {
            desired.iter().any(|want| {
                tool_name(want) == tool_name(tool) && declaration(want) == declaration(tool)
            })
        })
        .collect();
    let added: Vec<&Value> = desired
        .iter()
        .filter(|tool| !kept.iter().any(|kept| tool_name(kept) == tool_name(tool)))
        .collect();
    let reordered = kept
        .iter()
        .chain(added.iter())
        .zip(desired)
        .any(|(replayed, wanted)| tool_name(replayed) != tool_name(wanted));
    if reordered {
        return (
            desired.to_vec(),
            offered
                .iter()
                .map(|tool| tool_name(tool).to_owned())
                .collect(),
        );
    }
    let removed = offered
        .iter()
        .filter(|tool| !kept.iter().any(|kept| tool_name(kept) == tool_name(tool)))
        .map(|tool| tool_name(tool).to_owned())
        .collect();
    (added.into_iter().cloned().collect(), removed)
}

fn tool_name(tool: &Value) -> &str {
    tool.get("function").unwrap_or(tool)["name"]
        .as_str()
        .unwrap_or_default()
}

/// What a configuration change put into PiG's history: the instructions when they changed, and the tools declared again
/// or removed. PiG sizes the entry as a system message: its text and each list of tools.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    #[serde(default)]
    pub instructions: bool,
    #[serde(default)]
    pub added: Vec<String>,
    #[serde(default)]
    pub removed: Vec<String>,
}

impl Change {
    /// The tokens of the entry, from the instructions and the tool declarations the request carries.
    fn tokens(&self, system: &str, tools: &[Value]) -> u64 {
        let mut total = 0;
        if self.instructions {
            total += tokens(units(system));
        }
        let declared: Vec<Value> = self
            .added
            .iter()
            .filter_map(|name| {
                tools.iter().find(|tool| {
                    tool.get("function").unwrap_or(tool)["name"].as_str() == Some(name)
                })
            })
            .map(declaration)
            .collect();
        if !declared.is_empty() {
            total += tokens(json_units(&Value::Array(declared)));
        }
        if !self.removed.is_empty() {
            let named: Vec<Value> = self
                .removed
                .iter()
                .map(|name| json!({ "name": name }))
                .collect();
            total += tokens(json_units(&Value::Array(named)));
        }
        total
    }
}

pub type History = std::sync::Arc<std::sync::Mutex<Transcript>>;

fn tokens(chars: usize) -> u64 {
    (chars as f64 / 3.5).ceil() as u64
}

fn json_units(value: &Value) -> usize {
    units(&serde_json::to_string(value).unwrap_or_default())
}

/// The characters PiG counts in one block of message content.
fn block_chars(block: &Value) -> usize {
    match block {
        Value::String(text) => units(text),
        Value::Array(blocks) => blocks.iter().map(block_chars).sum(),
        Value::Object(map) => match map.get("type").and_then(Value::as_str).unwrap_or_default() {
            "text" | "input_text" | "output_text" => {
                units(block["text"].as_str().unwrap_or_default())
            }
            "image" | "image_url" | "input_image" => 4800,
            "thinking" => units(block["thinking"].as_str().unwrap_or_default()),
            "reasoning" => block["summary"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|part| units(part["text"].as_str().unwrap_or_default()))
                .sum(),
            "tool_use" => {
                units(block["name"].as_str().unwrap_or_default()) + json_units(&block["input"])
            }
            "toolCall" => {
                units(block["name"].as_str().unwrap_or_default()) + json_units(&block["arguments"])
            }
            "function_call" => {
                units(block["name"].as_str().unwrap_or_default())
                    + units(block["arguments"].as_str().unwrap_or_default())
            }
            "function_call_output" => block_chars(&block["output"]),
            "tool_result" => block_chars(&block["content"]),
            _ => 0,
        },
        _ => 0,
    }
}

/// One declaration as PiG serialises it, whatever shape the codec gave it.
fn declaration(tool: &Value) -> Value {
    let function = tool.get("function").unwrap_or(tool);
    json!({
        "name": function["name"],
        "description": function["description"],
        "parameters": function.get("parameters").or_else(|| function.get("input_schema")).cloned().unwrap_or(Value::Null),
    })
}

/// PiG's estimate of the request before it is reshaped: the system text, each message, and the tool declarations.
/// It has no earlier reply's usage to start from (Octet keeps none on the wire), so it sizes the whole transcript.
fn estimate(
    api: &str,
    body: &Value,
    replies: &[Reply],
    digits: usize,
    change: Option<&Change>,
) -> u64 {
    let mut base = 0u64;
    // Each message of the transcript with its size, and which reply of the bot it is when it is one.
    let mut items: Vec<(u64, Option<usize>)> = Vec::new();
    let mut ordinal = 0usize;
    let mut system = String::new();
    let mut tools: Vec<Value>;
    let messages: Vec<Value>;
    match api {
        "pi-messages" => {
            system = body["context"]["systemPrompt"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            tools = body["context"]["tools"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            messages = body["context"]["messages"]
                .as_array()
                .cloned()
                .unwrap_or_default();
        }
        "anthropic-messages" => {
            system = match &body["system"] {
                Value::String(text) => text.clone(),
                Value::Array(blocks) => blocks
                    .iter()
                    .filter_map(|block| block["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            tools = body["tools"].as_array().cloned().unwrap_or_default();
            messages = body["messages"].as_array().cloned().unwrap_or_default();
        }
        _ => {
            tools = body["tools"].as_array().cloned().unwrap_or_default();
            let mut rest = Vec::new();
            let list = body.get("messages").or_else(|| body.get("input"));
            for message in list.and_then(Value::as_array).into_iter().flatten() {
                if matches!(message["role"].as_str(), Some("system" | "developer"))
                    && rest.is_empty()
                    && system.is_empty()
                {
                    system = match &message["content"] {
                        Value::String(text) => text.clone(),
                        other => block_chars_text(other),
                    };
                } else {
                    rest.push(message.clone());
                }
            }
            if let Some(text) = body["instructions"].as_str() {
                system = text.to_owned();
            }
            messages = rest;
        }
    }
    if !system.is_empty() {
        base += tokens(units(&system) + marker(digits));
    }
    // Go's harness defers these behind tool_search, so PiG's estimate never counts them; Octet declares them directly.
    tools.retain(|tool| {
        let name = tool.get("function").unwrap_or(tool)["name"]
            .as_str()
            .unwrap_or_default();
        !matches!(name, "manage_projects" | "manage_triggers")
    });
    if !tools.is_empty() {
        base += tokens(json_units(&Value::Array(
            tools.iter().map(declaration).collect(),
        )));
    }
    // A Responses transcript is flat: the parts of one reply are one PiG message.
    let flat = api.contains("responses");
    let mut reply: Option<usize> = None;
    for message in &messages {
        let kind = message["type"].as_str().unwrap_or("message");
        let assistant =
            message["role"] == "assistant" || matches!(kind, "function_call" | "reasoning");
        if !(flat && assistant) {
            if let Some(chars) = reply.take() {
                items.push((tokens(chars), Some(ordinal)));
                ordinal += 1;
            }
        }
        if message["role"] == "system" {
            let mut chars = block_chars(&message["content"]);
            chars += message["sections"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(_, value)| units(value.as_str().unwrap_or_default()))
                .sum::<usize>();
            items.push((tokens(chars), None));
            continue;
        }
        if message["role"] == "user" {
            let blocks = message["content"].as_array();
            if blocks
                .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_result"))
            {
                // Each result is its own PiG message.
                for block in blocks.into_iter().flatten() {
                    items.push((tokens(block_chars(block)), None));
                }
                continue;
            }
        }
        let mut chars = if message.get("type").is_none() || kind == "message" {
            block_chars(&message["content"])
        } else {
            block_chars(message)
        };
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            chars += units(call["function"]["name"].as_str().unwrap_or_default())
                + units(call["function"]["arguments"].as_str().unwrap_or_default());
        }
        if flat && assistant {
            *reply.get_or_insert(0) += chars;
        } else if assistant {
            items.push((tokens(chars), Some(ordinal)));
            ordinal += 1;
        } else {
            items.push((tokens(chars), None));
        }
    }
    if let Some(chars) = reply {
        items.push((tokens(chars), Some(ordinal)));
        ordinal += 1;
    }
    // PiG starts from the last reply whose usage still describes its prefix, then adds the messages after it; the
    // reply counts only when every reply of the transcript is known (a compaction or a dropped reply would shift them).
    if ordinal == replies.len() {
        let anchor = items.iter().rposition(|(_, reply)| {
            reply.is_some_and(|at| replies[at].counts && replies[at].tokens() > 0)
        });
        if let Some(at) = anchor {
            let used = replies[items[at].1.unwrap_or_default()].tokens();
            let entry = change.map_or(0, |change| change.tokens(&system, &tools));
            return used + entry + items[at + 1..].iter().map(|(size, _)| size).sum::<u64>();
        }
    }
    base + items.iter().map(|(size, _)| size).sum::<u64>()
}

fn block_chars_text(content: &Value) -> String {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("")
}

/// Asks the host for the sign-in to present, so a long turn never sends a token
/// that ran out between its requests.
#[derive(Clone)]
pub struct Refresh {
    pub token: crate::Token,
    pub replies: std::sync::Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>>,
    pub anthropic_oauth: bool,
    /// The host resolved the sign-in just before it started the run, so the first request keeps it.
    pub started: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub wire: crate::Wire,
}

impl Refresh {
    async fn renew(&self) -> Result<(), AiError> {
        if !self.started.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        let denied = || AiError::Auth(octet_ai::AuthError::Resolve);
        self.wire
            .write(&json!({"type": "credential"}))
            .map_err(|_| denied())?;
        let key = self.replies.lock().await.recv().await.ok_or_else(denied)?;
        if key.is_empty() {
            return Err(denied());
        }
        if self.anthropic_oauth {
            std::env::set_var("ANTHROPIC_OAUTH_TOKEN", &key);
        }
        self.token.set(key);
        Ok(())
    }
}

impl PigWire {
    /// The harness hands every provider its instructions wrapped, as a section of the system message.
    fn wrap_system(&self, body: &mut Value) {
        fn wrap(text: &mut Value) {
            if let Value::String(text) = text {
                if !text.is_empty() {
                    *text = format!("<instructions>\n{text}\n</instructions>");
                }
            }
        }
        fn first(content: &mut Value) {
            match content {
                Value::Array(parts) => {
                    if let Some(part) = parts.first_mut() {
                        wrap(&mut part["text"]);
                    }
                }
                text => wrap(text),
            }
        }
        match self.api.as_str() {
            "pi-messages" => {
                if let Some(text) = body["context"].get_mut("systemPrompt") {
                    wrap(text);
                }
            }
            "anthropic-messages" => {
                if let Some(system) = body.get_mut("system") {
                    first(system);
                }
            }
            _ => {
                let key = if body.get("messages").is_some() {
                    "messages"
                } else {
                    "input"
                };
                if let Some(Value::Array(list)) = body.get_mut(key) {
                    if let Some(lead) = list.first_mut() {
                        if matches!(lead["role"].as_str(), Some("system" | "developer")) {
                            first(&mut lead["content"]);
                        }
                    }
                }
                if let Some(text) = body.get_mut("instructions") {
                    wrap(text);
                }
            }
        }
    }

    /// The wire value for a level: the model's own word for it, else the level (null in its map: none).
    fn mapped(&self, level: &str) -> Option<String> {
        match self.facts["map"].get(level) {
            Some(Value::String(word)) => Some(word.clone()),
            Some(_) => None,
            None => Some(level.to_owned()),
        }
    }

    /// PiG's openai-completions thinking dispatch: how each `thinkingFormat` writes the level (or its absence).
    fn chat_thinking(&self, map: &mut serde_json::Map<String, Value>) {
        let format = self.facts["compat"]["thinkingFormat"]
            .as_str()
            .unwrap_or("openai");
        if !matches!(
            format,
            "openai"
                | "zai"
                | "deepseek"
                | "openrouter"
                | "together"
                | "string-thinking"
                | "qwen"
                | "qwen-chat-template"
                | "chat-template"
                | "baseten"
                | "ant-ling"
        ) {
            return;
        }
        for field in [
            "reasoning_effort",
            "reasoning",
            "thinking",
            "enable_thinking",
            "chat_template_kwargs",
            "chat_template_args",
        ] {
            map.remove(field);
        }
        // Only a reasoning model carries a level at all.
        if self.facts["reasoning"] != true {
            return;
        }
        let on = !matches!(self.thinking.as_str(), "" | "off");
        let supports = self.compat("supportsReasoningEffort") != Some(false);
        let effort = || self.mapped(&self.thinking);
        // The word for "off": none unless the model's map names one, and nothing when it maps off to null.
        let off = || match self.facts["map"].get("off") {
            Some(Value::String(word)) => Some(word.clone()),
            Some(_) => None,
            None => Some("none".to_owned()),
        };
        let mut set = |name: &str, value: Value| {
            map.insert(name.to_owned(), value);
        };
        match format {
            "zai" => {
                set(
                    "thinking",
                    if on {
                        json!({"type": "enabled", "clear_thinking": false})
                    } else {
                        json!({"type": "disabled"})
                    },
                );
                if let (true, true, Some(word)) = (on, supports, effort()) {
                    set("reasoning_effort", json!(word));
                }
            }
            "deepseek" => {
                if on {
                    set("thinking", json!({"type": "enabled"}));
                } else if off().is_some() {
                    set("thinking", json!({"type": "disabled"}));
                }
                if let (true, true, Some(word)) = (on, supports, effort()) {
                    set("reasoning_effort", json!(word));
                }
            }
            "openrouter" => {
                let word = if on { effort() } else { off() };
                if let Some(word) = word {
                    set("reasoning", json!({"effort": word}));
                }
            }
            "together" => {
                set("reasoning", json!({"enabled": on}));
                if let (true, true, Some(word)) = (on, supports, effort()) {
                    set("reasoning_effort", json!(word));
                }
            }
            "qwen" => {
                set("enable_thinking", json!(on));
                if let (true, true, Some(word)) = (on, supports, effort()) {
                    set("reasoning_effort", json!(word));
                }
            }
            "qwen-chat-template" => {
                set(
                    "chat_template_kwargs",
                    json!({"enable_thinking": on, "preserve_thinking": true}),
                );
            }
            "chat-template" => {
                if let Some(args) = self.template_values("chatTemplateKwargs", on) {
                    set("chat_template_kwargs", args);
                }
            }
            "baseten" => {
                if let Some(args) = self.template_values("chatTemplateArgs", on) {
                    set("chat_template_args", args);
                }
                if let (true, Some(word)) = (supports, self.template_effort(on)) {
                    set("reasoning_effort", json!(word));
                }
            }
            "ant-ling" => {
                let level = self.thinking.as_str();
                if on {
                    if let Some(Value::String(word)) = self.facts["map"].get(level) {
                        set("reasoning", json!({"effort": word}));
                    }
                } else if let (true, Some(Value::String(word))) =
                    (supports, self.facts["map"].get("off"))
                {
                    set("reasoning_effort", json!(word));
                }
            }
            "string-thinking" => {
                if let Some(word) = if on { effort() } else { off() } {
                    set("thinking", json!(word));
                }
            }
            _ => {
                if supports {
                    let word = if on {
                        effort()
                    } else {
                        match self.facts["map"].get("off") {
                            Some(Value::String(word)) => Some(word.clone()),
                            _ => None,
                        }
                    };
                    if let Some(word) = word {
                        set("reasoning_effort", json!(word));
                    }
                }
            }
        }
    }

    /// PiG's `templateEffort`: the model's word for the level asked (or for off), the level itself when it names none
    /// for a level that is on, and nothing when the map says null.
    fn template_effort(&self, on: bool) -> Option<String> {
        let level = if on { self.thinking.as_str() } else { "off" };
        match self.facts["map"].get(level) {
            Some(Value::String(word)) => Some(word.clone()),
            Some(_) => None,
            None => on.then(|| level.to_owned()),
        }
    }

    /// PiG's `resolveChatTemplateValues`: the model's template arguments with each placeholder filled in.
    fn template_values(&self, name: &str, on: bool) -> Option<Value> {
        let config = self.facts["compat"][name]
            .as_object()
            .filter(|c| !c.is_empty())?;
        let mut resolved = serde_json::Map::new();
        for (key, value) in config {
            let variable = match value {
                Value::Object(variable) => Some(Some(variable)),
                Value::Array(_) => Some(None),
                _ => None,
            };
            let Some(variable) = variable else {
                resolved.insert(key.clone(), value.clone());
                continue;
            };
            if variable.is_some_and(|v| v.get("omitWhenOff") == Some(&Value::Bool(true))) && !on {
                continue;
            }
            match variable.and_then(|v| v.get("$var")).and_then(Value::as_str) {
                Some("thinking.enabled") => {
                    resolved.insert(key.clone(), json!(on));
                }
                Some("thinking.budget") => {}
                _ => {
                    if let Some(word) = self.template_effort(on) {
                        resolved.insert(key.clone(), json!(word));
                    }
                }
            }
        }
        (!resolved.is_empty()).then_some(Value::Object(resolved))
    }

    /// PiG's output cap: the model's own (4096 when it names none), held to what the window has left.
    fn cap(&self, body: &mut Value, room: u64, used: u64) {
        let own = if self.max_output_tokens > 0 {
            self.max_output_tokens
        } else {
            4096
        };
        // PiG clamps again when it builds the request options, leaving a 4096-token margin.
        let margin = (self.window as i64 - used as i64 - 4096).max(1) as u64;
        let value = json!(own.min(room).min(margin));
        let slot = match self.api.as_str() {
            "pi-messages" => body.get_mut("options").and_then(Value::as_object_mut),
            _ => body.as_object_mut(),
        };
        let Some(map) = slot else {
            return;
        };
        let field = match self.api.as_str() {
            "pi-messages" => "maxTokens",
            "anthropic-messages" => "max_tokens",
            "openai-chat" | "openai-completions" => self.facts["compat"]["maxTokensField"]
                .as_str()
                .unwrap_or("max_completion_tokens"),
            _ => "max_output_tokens",
        };
        // A route whose body carries none (OpenAI's Responses) sends none.
        if self.api.contains("responses") && !map.contains_key(field) {
            return;
        }
        map.insert(field.to_owned(), value);
        if self.api == "anthropic-messages" {
            self.anthropic_budget(map, used);
        }
    }

    /// A thinking budget PiG sets from the level: the output cap grows by it (to the model's own cap and what the
    /// window leaves, minus 4096), and the budget keeps 1024 of the answer.
    fn anthropic_budget(&self, map: &mut serde_json::Map<String, Value>, used: u64) {
        if map
            .get("thinking")
            .and_then(|thinking| thinking["type"].as_str())
            != Some("enabled")
        {
            return;
        }
        let budget: u64 = match self.thinking.as_str() {
            "minimal" => 1024,
            "low" => 2048,
            "medium" => 8192,
            _ => 16384,
        };
        let own = if self.max_output_tokens > 0 {
            self.max_output_tokens
        } else {
            4096
        };
        let base = map.get("max_tokens").and_then(Value::as_u64).unwrap_or(own);
        let available = (self.window as i64 - used as i64 - 4096).max(1) as u64;
        let adjusted = base.saturating_add(budget).min(own).min(available);
        let mut budget = budget;
        if adjusted <= budget {
            // PiG's answer-room clamp keeps 1024 for the answer.
            budget = budget.min(adjusted.saturating_sub(1024));
        }
        budget = budget.min(adjusted.saturating_sub(1024));
        if budget == 0 {
            budget = 1024;
        }
        map.insert("max_tokens".into(), json!(adjusted));
        map["thinking"]["budget_tokens"] = json!(budget);
    }

    /// PiG's Anthropic thinking: adaptive models say so with a summarised display, others carry a token budget, and a
    /// reasoning model asked for none is told so unless it has no off.
    fn anthropic_thinking(&self, map: &mut serde_json::Map<String, Value>) {
        if self.facts["reasoning"] != true {
            return;
        }
        let on = !matches!(self.thinking.as_str(), "" | "off");
        if !on {
            if self.levels_include_off() {
                map.insert("thinking".into(), json!({"type": "disabled"}));
            } else {
                map.remove("thinking");
            }
            map.remove("output_config");
            return;
        }
        if self.compat("forceAdaptiveThinking") == Some(true) {
            map.insert(
                "thinking".into(),
                json!({"type": "adaptive", "display": "summarized"}),
            );
        } else {
            map.insert(
                "thinking".into(),
                json!({"type": "enabled", "budget_tokens": 1024, "display": "summarized"}),
            );
            map.remove("output_config");
        }
    }

    fn compat(&self, name: &str) -> Option<bool> {
        self.facts["compat"][name].as_bool()
    }

    fn levels_include_off(&self) -> bool {
        self.facts["levels"]
            .as_array()
            .is_some_and(|levels| levels.iter().any(|level| level == "off"))
    }

    fn reshape(&self, body: &mut Value) {
        match self.api.as_str() {
            "anthropic-messages" => self.anthropic(body),
            "pi-messages" => self.pi_messages(body),
            "openai-chat" | "openai-completions" => self.chat(body),
            _ => self.responses(body),
        }
    }

    /// PiG's pi-messages document: the system prompt and the tools lead the
    /// messages as one system message, and the request names only the options
    /// PiG's caller set (no tool choice, no cache retention).
    fn pi_messages(&self, body: &mut Value) {
        let Some(map) = body.as_object_mut() else {
            return;
        };
        if let Some(Value::Object(options)) = map.get_mut("options") {
            options.remove("toolChoice");
            options.remove("cacheRetention");
        }
        let Some(Value::Object(context)) = map.get_mut("context") else {
            return;
        };
        context.remove("systemPrompt");
        context.remove("tools");
        let Some(Value::Array(messages)) = context.get_mut("messages") else {
            return;
        };
        for message in messages.iter_mut() {
            if message["role"] != "assistant" {
                continue;
            }
            // The cost buckets PiG keeps are whole numbers; Octet writes decimals. PiG's loop stamps the reply with
            // the provider it streamed through and the thinking level it asked for.
            if let Some(Value::Object(cost)) =
                message.get_mut("usage").and_then(|u| u.get_mut("cost"))
            {
                for value in cost.values_mut() {
                    *value = json!(0);
                }
            }
            message["provider"] = json!(self.provider);
            message["thinkingLevel"] = json!(self.thinking);
        }
        // The durable harness keeps a bot's instructions as the "instructions" section of a system message, and each
        // change of configuration as another system message where it happened.
        let log = self
            .history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .log
            .clone();
        for (done, entry) in log.iter().enumerate() {
            messages.insert((entry.anchor + done).min(messages.len()), entry.message());
        }
    }

    /// PiG's `planSystemEntries`: what this run's configuration changes in the history the conversation kept, which the
    /// log replays. The conversation's first request declares everything; a later one declares the instructions when
    /// they differ and the tools that were added, removed or changed. A run adds its entry once, however often its
    /// first request is retried or the worker is started again for it.
    fn plan(&self, payload: &Value) {
        let mut seen = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let run = seen.run.clone();
        let instructions = payload["context"]["systemPrompt"]
            .as_str()
            .filter(|text| !text.is_empty());
        let declared: Vec<Value> = payload["context"]["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let messages = payload["context"]["messages"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        // A transcript that has lost messages (compaction) no longer lines up with the log's places. PiG then writes one
        // baseline in place of every earlier entry, which the log does too.
        if seen.log.iter().any(|entry| entry.anchor > messages.len()) {
            seen.log.clear();
        }
        if seen.log.iter().any(|entry| entry.run == run) {
            return;
        }
        let entry = if seen.log.is_empty() {
            (instructions.is_some() || !declared.is_empty()).then(|| Entry {
                run,
                anchor: 0,
                instructions: instructions.map(str::to_owned),
                added: declared,
                removed: Vec::new(),
            })
        } else {
            let mut shown: Option<&str> = None;
            let mut offered: Vec<&Value> = Vec::new();
            for entry in &seen.log {
                shown = entry.instructions.as_deref().or(shown);
                offered.retain(|tool| !entry.removed.iter().any(|name| name == tool_name(tool)));
                for tool in &entry.added {
                    offered.retain(|offered| tool_name(offered) != tool_name(tool));
                    offered.push(tool);
                }
            }
            let (added, removed) = plan_tools(&offered, &declared);
            let instructions = instructions.filter(|text| shown != Some(text));
            (instructions.is_some() || !added.is_empty() || !removed.is_empty()).then(|| Entry {
                run,
                // PiG adds the turn's own message first and plans the change after it.
                anchor: messages
                    .iter()
                    .rposition(|message| message["role"] == "user")
                    .map_or(messages.len(), |at| at + 1),
                instructions: instructions.map(str::to_owned),
                added,
                removed,
            })
        };
        seen.change = entry
            .as_ref()
            .filter(|_| !seen.log.is_empty())
            .map(|entry| Change {
                instructions: entry.instructions.is_some(),
                added: entry
                    .added
                    .iter()
                    .map(|tool| tool_name(tool).to_owned())
                    .collect(),
                removed: entry.removed.clone(),
            });
        if let Some(entry) = entry {
            seen.log.push(entry);
            if let Some(path) = &seen.sidecar {
                save_log(path, &seen.log);
            }
        }
    }

    fn anthropic(&self, body: &mut Value) {
        let Some(map) = body.as_object_mut() else {
            return;
        };
        map.remove("tool_choice");
        self.anthropic_thinking(map);
        if self.oauth {
            let mut system = vec![json!({
                "type": "text",
                "text": CLAUDE_CODE_SYSTEM,
                "cache_control": {"type": "ephemeral"},
            })];
            if let Some(Value::Array(existing)) = map.get("system") {
                system.extend(existing.iter().cloned());
            }
            map.insert("system".into(), Value::Array(system));
        }
        if let Some(Value::Array(messages)) = map.get_mut("messages") {
            for message in messages {
                let Some(Value::Array(blocks)) = message.get_mut("content") else {
                    continue;
                };
                for block in blocks {
                    if block["type"] == "tool_result" {
                        if let Some(text) = only_text(&block["content"]) {
                            block["content"] = Value::String(text);
                        }
                    }
                }
            }
        }
        if let Some(Value::Array(tools)) = map.get_mut("tools") {
            if tools.is_empty() {
                return;
            }
            for tool in tools.iter_mut() {
                if let Some(tool) = tool.as_object_mut() {
                    tool.remove("cache_control");
                }
            }
            if self.compat("supportsCacheControlOnTools") != Some(false) {
                if let Some(last) = tools.last_mut() {
                    last["cache_control"] = json!({"type": "ephemeral"});
                }
            }
            if self.provider == "anthropic" {
                tools.push(json!({
                    "name": PLACEHOLDER,
                    "description": "Reserved placeholder. Never available. Never call this.",
                    "input_schema": {"type": "object", "properties": {}, "required": []},
                    "defer_loading": true,
                }));
            }
        }
    }

    fn chat(&self, body: &mut Value) {
        let Some(map) = body.as_object_mut() else {
            return;
        };
        map.remove("tool_choice");
        if self.compat("supportsStore") == Some(false) {
            map.remove("store");
        } else {
            map.insert("store".into(), Value::Bool(false));
        }
        let field = self.facts["compat"]["maxTokensField"]
            .as_str()
            .unwrap_or("max_completion_tokens");
        let limit = map
            .remove("max_completion_tokens")
            .or_else(|| map.remove("max_tokens"))
            .or_else(|| (self.max_output_tokens > 0).then(|| json!(self.max_output_tokens)));
        if let Some(limit) = limit {
            map.insert(field.to_owned(), limit);
        }
        self.chat_thinking(map);
        // A reasoning model on an endpoint that takes the developer role is given its instructions in it.
        if self.facts["reasoning"] == true && self.compat("supportsDeveloperRole") == Some(true) {
            if let Some(lead) = map
                .get_mut("messages")
                .and_then(|messages| messages.get_mut(0))
            {
                if lead["role"] == "system" {
                    lead["role"] = json!("developer");
                }
            }
        }
        if self.compat("zaiToolStream") == Some(true)
            && map
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|t| !t.is_empty())
        {
            map.insert("tool_stream".into(), Value::Bool(true));
        }
        if self.compat("supportsStrictMode") == Some(false) {
            if let Some(Value::Array(tools)) = map.get_mut("tools") {
                for tool in tools {
                    if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut)
                    {
                        function.remove("strict");
                    }
                }
            }
        }
        let reasoning_content =
            self.compat("requiresReasoningContentOnAssistantMessages") == Some(true);
        if let Some(Value::Array(messages)) = map.get_mut("messages") {
            for message in messages {
                if message["role"] == "assistant" {
                    let Some(message) = message.as_object_mut() else {
                        continue;
                    };
                    if message.contains_key("tool_calls") {
                        message.entry("content").or_insert(Value::Null);
                    }
                    if reasoning_content {
                        message.entry("reasoning_content").or_insert(json!(""));
                    }
                }
            }
        }
    }

    fn responses(&self, body: &mut Value) {
        let codex = self.provider == "openai-codex";
        // A route that takes mid-conversation system messages and additional tools declares every tool in an
        // additional_tools item at the head of the input.
        let spread = codex
            || (self.compat("supportsMidConvoSystemMessages") == Some(true)
                && self.compat("supportsAdditionalTools") == Some(true));
        let Some(map) = body.as_object_mut() else {
            return;
        };
        map.remove("tool_choice");
        map.remove("parallel_tool_calls");
        if self.facts["reasoning"] != false
            && self.levels_include_off()
            && self.compat("supportsReasoningEffort") != Some(false)
        {
            map.entry("reasoning").or_insert(json!({"effort": "none"}));
        }
        if matches!(self.provider.as_str(), "xai" | "openai-codex") {
            map.insert("include".into(), json!(["reasoning.encrypted_content"]));
        }
        if matches!(self.provider.as_str(), "openai" | "openai-codex") {
            map.remove("max_output_tokens");
        }
        let mut tools = Vec::new();
        if spread {
            if let Some(Value::Array(listed)) = map.remove("tools") {
                tools = listed;
            }
        }
        if codex {
            map.insert("parallel_tool_calls".into(), Value::Bool(true));
            map.insert("tool_choice".into(), json!("auto"));
        }
        let mut instructions = None;
        if let Some(Value::Array(input)) = map.get_mut("input") {
            let mut items: Vec<Value> = std::mem::take(input);
            let mut shaped = Vec::with_capacity(items.len() + 1);
            if spread && !tools.is_empty() {
                let tools = tools
                    .iter()
                    .map(|tool| {
                        let mut tool = tool.clone();
                        if codex {
                            tool["strict"] = Value::Null;
                        }
                        tool
                    })
                    .collect::<Vec<_>>();
                shaped
                    .push(json!({"type": "additional_tools", "role": "developer", "tools": tools}));
            }
            // The system prompt: a developer string (codex: the instructions).
            if items
                .first()
                .is_some_and(|first| first["role"] == "system" || first["role"] == "developer")
            {
                let first = items.remove(0);
                let text = only_text(&first["content"])
                    .or_else(|| first["content"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                if codex {
                    instructions = Some(text);
                } else {
                    // Only a reasoning model is told its instructions as a developer message.
                    let role = if self.facts["reasoning"] == false {
                        "system"
                    } else {
                        "developer"
                    };
                    shaped.push(json!({"role": role, "content": text}));
                }
            }
            let mut index = 0usize;
            let mut open_assistant = false;
            for mut item in items {
                let kind = item["type"].as_str().unwrap_or("message").to_owned();
                let role = item["role"].as_str().unwrap_or_default().to_owned();
                let assistant_part = kind == "function_call"
                    || kind == "reasoning"
                    || (kind == "message" && role == "assistant");
                if assistant_part {
                    if !open_assistant {
                        open_assistant = true;
                        index += 1;
                    }
                } else {
                    open_assistant = false;
                    index += 1;
                }
                let current = index - 1;
                if let Some(object) = item.as_object_mut() {
                    match (kind.as_str(), role.as_str()) {
                        ("message", "user") => {
                            object.remove("type");
                            if let Some(Value::Array(parts)) = object.get_mut("content") {
                                for part in parts {
                                    if part["type"] == "input_image" && part.get("detail").is_none()
                                    {
                                        part["detail"] = json!("auto");
                                    }
                                }
                            }
                        }
                        ("message", "assistant") => {
                            object.insert("id".into(), json!(format!("msg_pi_{current}")));
                            object.insert("status".into(), json!("completed"));
                            if let Some(Value::Array(parts)) = object.get_mut("content") {
                                for part in parts {
                                    if part["type"] == "output_text" {
                                        part["annotations"] = json!([]);
                                    }
                                }
                            }
                        }
                        ("function_call", _) => {
                            object.remove("status");
                        }
                        ("function_call_output", _) => {
                            if let Some(text) = only_text(&object["output"]) {
                                object.insert("output".into(), Value::String(text));
                            }
                        }
                        _ => {}
                    }
                }
                shaped.push(item);
            }
            *input = shaped;
        }
        if let Some(text) = instructions {
            map.insert("instructions".into(), Value::String(text));
        }
    }
}

/// The text of a content array made only of text parts.
fn only_text(content: &Value) -> Option<String> {
    let parts = content.as_array()?;
    let mut text = String::new();
    for part in parts {
        text.push_str(part["text"].as_str()?);
    }
    Some(text)
}

/// Whether an OpenAI-compatible endpoint takes `store`, by its base URL as PiG's detectCompat reads it. Google's
/// endpoint is here too: PiG served it through its Gemini provider, and its compatible path refuses the field.
pub fn takes_store(base_url: &str) -> bool {
    const REFUSES: [&str; 14] = [
        "integrate.api.nvidia.com",
        "cerebras.ai",
        "api.x.ai",
        "api.together.ai",
        "api.together.xyz",
        "chutes.ai",
        "api.z.ai",
        "open.bigmodel.cn",
        "api.moonshot.",
        "opencode.ai",
        "api.cloudflare.com",
        "gateway.ai.cloudflare.com",
        "api.ant-ling.com",
        "generativelanguage.googleapis.com",
    ];
    !REFUSES.iter().any(|part| base_url.contains(part))
        && !base_url.to_lowercase().contains("deepseek.com")
}

/// Shapes a request for an endpoint with no catalogue entry: the server's own, or a custom provider's.
#[derive(Clone)]
pub struct Unlisted {
    pub base_url: String,
}

impl Unlisted {
    fn shape(&self, body: &mut Value) {
        if !takes_store(&self.base_url) {
            if let Some(map) = body.as_object_mut() {
                map.remove("store");
            }
        }
    }
}

#[async_trait]
impl ProviderRequestHook for Unlisted {
    async fn before_request(
        &self,
        _context: &ProviderRequestContext,
        mut payload: Value,
    ) -> Result<Option<Value>, AiError> {
        self.shape(&mut payload);
        Ok(Some(payload))
    }
}

#[async_trait]
impl ProviderRequestHook for PigWire {
    async fn before_request(
        &self,
        _context: &ProviderRequestContext,
        mut payload: Value,
    ) -> Result<Option<Value>, AiError> {
        if let Some(refresh) = &self.refresh {
            refresh.renew().await?;
        }
        self.wrap_system(&mut payload);
        if self.api == "pi-messages" {
            self.plan(&payload);
        }
        *self.requested.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
        let (replies, results, change) = {
            let seen = self.history.lock().unwrap_or_else(|e| e.into_inner());
            (
                seen.replies.clone(),
                seen.results.clone(),
                seen.change.clone(),
            )
        };
        self.stamp(&mut payload, &replies, &results);
        // PiG's fallback layer sizes the reply by what the transcript leaves of the window, per request.
        let used = estimate(
            &self.api,
            &payload,
            &replies,
            self.marker_digits,
            change.as_ref(),
        );
        let room = self.window as i64 - used as i64 - 1024;
        if self.window > 0 && room <= 0 {
            return Err(AiError::Config(octet_ai::ConfigError::ExtensionHook(
                CONTEXT_FULL.into(),
            )));
        }
        self.reshape(&mut payload);
        if self.window > 0 {
            self.cap(&mut payload, room as u64, used);
        }
        Ok(Some(payload))
    }

    async fn before_headers(
        &self,
        _context: &ProviderRequestContext,
        headers: &mut http::HeaderMap,
    ) -> Result<(), AiError> {
        if self.provider == "openai-codex" {
            headers.remove("session_id");
        }
        if self.api == "anthropic-messages"
            && self.facts["reasoning"] == true
            && !matches!(self.thinking.as_str(), "" | "off")
            && self.compat("forceAdaptiveThinking") != Some(true)
        {
            let beta = headers
                .get("anthropic-beta")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            if !beta.split(',').any(|item| item == INTERLEAVED_BETA) {
                let joined = if beta.is_empty() {
                    INTERLEAVED_BETA.to_owned()
                } else {
                    format!("{beta},{INTERLEAVED_BETA}")
                };
                if let Ok(value) = http::HeaderValue::from_str(&joined) {
                    headers.insert("anthropic-beta", value);
                }
            }
        }
        if self.provider == "anthropic" && self.has_tools {
            if let Some(beta) = headers.get("anthropic-beta").and_then(|v| v.to_str().ok()) {
                if !beta.split(',').any(|item| item == INLINE_TOOLS_BETA) {
                    let joined = format!("{beta},{INLINE_TOOLS_BETA}");
                    if let Ok(value) = http::HeaderValue::from_str(&joined) {
                        headers.insert("anthropic-beta", value);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Gemini's compatible path answers 400 to `store`, and PiG never sent it to the others listed.
    #[test]
    fn store_goes_only_to_endpoints_that_take_it() {
        for (url, takes) in [
            ("https://api.openai.com/v1", true),
            ("http://127.0.0.1:1234/v1", true),
            (
                "https://generativelanguage.googleapis.com/v1beta/openai",
                false,
            ),
            ("https://opencode.ai/zen/go/v1", false),
            ("https://api.DeepSeek.com/v1", false),
            ("https://api.cerebras.ai/v1", false),
            ("https://api.x.ai/v1", false),
            ("https://api.moonshot.cn/v1", false),
        ] {
            let mut body = json!({"model": "m", "messages": [], "store": false});
            Unlisted {
                base_url: url.into(),
            }
            .shape(&mut body);
            assert_eq!(body.get("store").is_some(), takes, "{url}");
            assert_eq!(body["model"], "m");
        }
    }

    fn body(replies: usize) -> Value {
        let mut messages = Vec::new();
        for turn in 0..replies {
            messages.push(json!({"role": "user", "content": [{"type": "text", "text": format!("question {turn} with some words in it")}]}));
            messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": "an answer of a few words"}]}));
        }
        messages.push(
            json!({"role": "user", "content": [{"type": "text", "text": "and the next question"}]}),
        );
        json!({"context": {"systemPrompt": "You are a bot.", "tools": [], "messages": messages}})
    }

    #[test]
    fn a_reply_with_usage_anchors_the_estimate() {
        let body = body(2);
        let unanchored = estimate("pi-messages", &body, &[], 1, None);
        let known = |total| Reply {
            total,
            counts: true,
            ..Reply::default()
        };
        // The last reply's usage stands for everything before it; only the question after it is estimated.
        let after = tokens(units("and the next question"));
        assert_eq!(
            estimate("pi-messages", &body, &[known(10), known(5000)], 1, None),
            5000 + after
        );
        // A reply that reports nothing, or ended badly, is skipped for the one before it.
        let spent = Reply {
            counts: false,
            total: 9000,
            ..Reply::default()
        };
        let between = tokens(units("question 1 with some words in it"))
            + tokens(units("an answer of a few words"))
            + after;
        assert_eq!(
            estimate("pi-messages", &body, &[known(700), spent], 1, None),
            700 + between
        );
        // Replies the transcript cannot be matched to are not trusted.
        assert_eq!(
            estimate("pi-messages", &body, &[known(5000)], 1, None),
            unanchored
        );
    }

    #[test]
    fn a_configuration_entry_after_the_last_reply_is_counted_with_it() {
        let mut body = body(1);
        let read = json!({"name": "read", "description": "Read a file.", "parameters": {"type": "object"}});
        body["context"]["tools"] = json!([read, {"name": "bash", "description": "Run.", "parameters": {"type": "object"}}]);
        let known = Reply {
            total: 5000,
            counts: true,
            ..Reply::default()
        };
        let plain = estimate("pi-messages", &body, &[known.clone()], 1, None);
        let change = Change {
            instructions: true,
            added: vec!["read".into()],
            removed: vec!["bash".into()],
        };
        let entry = tokens(units("You are a bot."))
            + tokens(json_units(&json!([read])))
            + tokens(json_units(&json!([{"name": "bash"}])));
        assert_eq!(
            estimate("pi-messages", &body, &[known.clone()], 1, Some(&change)),
            plain + entry
        );
        // A change of tools alone counts no instructions.
        let tools = Change {
            instructions: false,
            added: vec![],
            removed: vec!["bash".into()],
        };
        assert_eq!(
            estimate("pi-messages", &body, &[known], 1, Some(&tools)),
            plain + tokens(json_units(&json!([{"name": "bash"}])))
        );
    }

    #[test]
    fn the_conversation_id_is_counted_by_its_digits() {
        let body = body(0);
        let one = estimate("pi-messages", &body, &[], 1, None);
        let many = estimate("pi-messages", &body, &[], 12, None);
        assert!(many >= one);
        assert_eq!(marker(12) - marker(1), 11);
        assert_eq!(marker(0), marker(1));
    }

    #[test]
    fn a_saved_replys_usage_and_duration_ride_on_the_history() {
        let wire = PigWire {
            api: "pi-messages".into(),
            provider: "radius".into(),
            oauth: false,
            facts: Value::Null,
            has_tools: false,
            max_output_tokens: 0,
            thinking: "off".into(),
            window: 0,
            refresh: None,
            history: History::default(),
            requested: Default::default(),
            marker_digits: 1,
        };
        let mut payload = json!({"context": {"messages": [
            {"role": "user", "content": []},
            {"role": "assistant", "content": [], "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0}},
            {"role": "toolResult", "content": []},
        ]}});
        let reply = Reply {
            input: 11,
            output: 7,
            total: 18,
            millis: Some(4),
            counts: true,
            ..Reply::default()
        };
        wire.stamp(&mut payload, &[reply], &[Some(2)]);
        let messages = &payload["context"]["messages"];
        assert_eq!(messages[1]["usage"]["totalTokens"], 18);
        assert_eq!(messages[1]["usage"]["input"], 11);
        assert_eq!(messages[1]["durationMs"], 4);
        assert_eq!(messages[2]["durationMs"], 2);
        // A history that does not line up with the replies is left as the codec wrote it.
        let mut other = payload.clone();
        other["context"]["messages"][1]["usage"]["totalTokens"] = 0.into();
        wire.stamp(&mut other, &[], &[]);
        assert_eq!(other["context"]["messages"][1]["usage"]["totalTokens"], 0);
    }

    fn tool(name: &str, description: &str) -> Value {
        json!({"name": name, "description": description, "parameters": {"type": "object"}})
    }

    fn wire() -> PigWire {
        PigWire {
            api: "pi-messages".into(),
            provider: "radius".into(),
            oauth: false,
            facts: Value::Null,
            has_tools: true,
            max_output_tokens: 0,
            thinking: "off".into(),
            window: 0,
            refresh: None,
            history: History::default(),
            requested: Default::default(),
            marker_digits: 1,
        }
    }

    fn request(system: &str, tools: &[Value], messages: &[Value]) -> Value {
        json!({"context": {"systemPrompt": system, "tools": tools, "messages": messages}})
    }

    fn turn(wire: &PigWire, run: &str, payload: &Value) -> Vec<(String, Vec<String>, Vec<String>)> {
        wire.history.lock().unwrap().run = run.into();
        wire.plan(payload);
        let mut payload = payload.clone();
        wire.pi_messages(&mut payload);
        payload["context"]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "system")
            .map(|message| {
                let names = |key: &str| -> Vec<String> {
                    message[key]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|tool| tool["name"].as_str().unwrap().to_owned())
                        .collect()
                };
                (
                    message["sections"]["instructions"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    names("toolsAdded"),
                    names("toolsRemoved"),
                )
            })
            .collect()
    }

    #[test]
    fn every_configuration_change_stays_in_the_history_where_it_happened() {
        let wire = wire();
        let user =
            |text: &str| json!({"role": "user", "content": [{"type": "text", "text": text}]});
        let answer = json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]});
        let both = [tool("a", "first"), tool("b", "second")];
        // The first request declares everything, before the first message.
        let first = turn(&wire, "r1", &request("one", &both, &[user("hi")]));
        assert_eq!(
            first,
            vec![(
                "one".to_owned(),
                vec!["a".to_owned(), "b".to_owned()],
                vec![]
            )]
        );
        // The same configuration adds nothing, and asking again for the same run adds nothing either.
        let history = [user("hi"), answer.clone(), user("again")];
        assert_eq!(turn(&wire, "r2", &request("one", &both, &history)).len(), 1);
        assert_eq!(turn(&wire, "r2", &request("one", &both, &history)).len(), 1);
        // A changed declaration is removed and declared again, behind the turn's own message; the old entry stays.
        let changed = [tool("a", "first"), tool("b", "reworded")];
        let history = [
            user("hi"),
            answer.clone(),
            user("again"),
            answer.clone(),
            user("third"),
        ];
        let seen = turn(&wire, "r3", &request("two", &changed, &history));
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[1],
            ("two".to_owned(), vec!["b".to_owned()], vec!["b".to_owned()])
        );
        let positions: Vec<usize> = {
            let mut payload = request("two", &changed, &history);
            wire.pi_messages(&mut payload);
            payload["context"]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .filter(|(_, m)| m["role"] == "system")
                .map(|(at, _)| at)
                .collect()
        };
        assert_eq!(positions, vec![0, 6]);
        // Tools that would not keep their order are all removed and declared again.
        let reordered = [tool("b", "reworded"), tool("a", "first")];
        let seen = turn(&wire, "r4", &request("two", &reordered, &history));
        assert_eq!(
            seen.last().unwrap(),
            &(
                String::new(),
                vec!["b".to_owned(), "a".to_owned()],
                vec!["a".to_owned(), "b".to_owned()]
            )
        );
        // A new tool is appended in place.
        let more = [
            tool("b", "reworded"),
            tool("a", "first"),
            tool("c", "third"),
        ];
        let seen = turn(&wire, "r5", &request("two", &more, &history));
        assert_eq!(
            seen.last().unwrap(),
            &(String::new(), vec!["c".to_owned()], vec![])
        );
        assert_eq!(
            wire.history.lock().unwrap().change.as_ref().unwrap().added,
            vec!["c".to_owned()]
        );
    }

    #[test]
    fn a_log_kept_between_turns_is_read_back() {
        let dir = std::env::temp_dir().join(format!("pig-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.system");
        let wire = wire();
        {
            let mut seen = wire.history.lock().unwrap();
            seen.sidecar = Some(path.clone());
            seen.run = "r1".into();
        }
        wire.plan(&request(
            "one",
            &[tool("a", "first")],
            &[json!({"role": "user", "content": []})],
        ));
        let log = load_log(&path);
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].instructions.as_deref(), Some("one"));
        assert!(load_log(&dir.join("missing")).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_transcript_that_lost_messages_gets_one_baseline_and_a_nameless_run_keeps_no_file() {
        let wire = wire();
        let user =
            |text: &str| json!({"role": "user", "content": [{"type": "text", "text": text}]});
        let answer = json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]});
        let tools = [tool("a", "first")];
        let history = [
            user("hi"),
            answer.clone(),
            user("again"),
            answer.clone(),
            user("third"),
        ];
        turn(&wire, "r1", &request("one", &tools, &history[..1]));
        let changed = [tool("a", "reworded")];
        let seen = turn(&wire, "r2", &request("one", &changed, &history));
        assert_eq!(seen.len(), 2);
        // The same conversation after a compaction left two messages: one entry declares everything again.
        let seen = turn(&wire, "r3", &request("one", &changed, &history[3..]));
        assert_eq!(seen, vec![("one".to_owned(), vec!["a".to_owned()], vec![])]);
        assert!(wire.history.lock().unwrap().sidecar.is_none());
    }
}
