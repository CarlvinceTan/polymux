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
const INLINE_TOOLS_BETA: &str = "inline-tools-2026-09-15";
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
    /// Present when the host hands out the current sign-in before each request.
    pub refresh: Option<Refresh>,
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
}

impl Refresh {
    async fn renew(&self) -> Result<(), AiError> {
        if !self.started.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        let denied = || AiError::Auth(octet_ai::AuthError::Resolve);
        crate::write(&json!({"type": "credential"})).map_err(|_| denied())?;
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
            "openai-chat" | "openai-completions" => self.chat(body),
            _ => self.responses(body),
        }
    }

    fn anthropic(&self, body: &mut Value) {
        let Some(map) = body.as_object_mut() else {
            return;
        };
        map.remove("tool_choice");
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
            if let Some(last) = tools.last_mut() {
                last["cache_control"] = json!({"type": "ephemeral"});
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
        if self.levels_include_off() && self.compat("supportsReasoningEffort") != Some(false) {
            map.entry("reasoning").or_insert(json!({"effort": "none"}));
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
        let Some(map) = body.as_object_mut() else {
            return;
        };
        map.remove("tool_choice");
        map.remove("parallel_tool_calls");
        if self.levels_include_off() && self.compat("supportsReasoningEffort") != Some(false) {
            map.entry("reasoning").or_insert(json!({"effort": "none"}));
        }
        if matches!(self.provider.as_str(), "xai" | "openai-codex") {
            map.insert("include".into(), json!(["reasoning.encrypted_content"]));
        }
        if matches!(self.provider.as_str(), "openai" | "openai-codex") {
            map.remove("max_output_tokens");
        }
        let mut tools = Vec::new();
        if codex {
            if let Some(Value::Array(listed)) = map.remove("tools") {
                tools = listed;
            }
            map.insert("parallel_tool_calls".into(), Value::Bool(true));
            map.insert("tool_choice".into(), json!("auto"));
        }
        let mut instructions = None;
        if let Some(Value::Array(input)) = map.get_mut("input") {
            let mut items: Vec<Value> = std::mem::take(input);
            let mut shaped = Vec::with_capacity(items.len() + 1);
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
                    shaped.push(json!({"role": "developer", "content": text}));
                }
            }
            if codex && !tools.is_empty() {
                let tools = tools
                    .iter()
                    .map(|tool| {
                        let mut tool = tool.clone();
                        tool["strict"] = Value::Null;
                        tool
                    })
                    .collect::<Vec<_>>();
                shaped
                    .push(json!({"type": "additional_tools", "role": "developer", "tools": tools}));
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
        self.reshape(&mut payload);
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
