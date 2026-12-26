mod errtext;
mod lan;
mod pig;
mod slot;

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use octet_agent::{
    Agent, AgentConfig, AgentError, AgentEvent, CacheWarmMode, EffectBroker, EffectPolicy,
    EntryValue, ExtensionHost, FinishReason, InputPart, OutputChannel, ReplaySafety, SandboxConfig,
    Session, SessionRecord, Tool, ToolContext, ToolEffect, ToolError, ToolOutput, UsageRecordKind,
    UserInput,
};
use octet_ai::{
    Auth, AuthError, CacheRetention, Capabilities, Endpoint, EndpointId, EndpointTransport,
    ModalitySet, Model, ModelCatalog, ModelId, ModelLimits, ModelSpec, OpenAiChatRuntimeProfile,
    Protocol, ReasoningConfig, ReasoningMode, RequestBodyEncoding, RequestRuntime, RequestSigner,
    ResponsesRuntimeProfile, SignedRequestHeaders, SigningRequest, ToolDef,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use url::{Host, Url};

const FRAME_LIMIT: usize = 1 << 20;
const PROMPT_WRITER_LOCK: bool = cfg!(any(target_os = "linux", target_os = "macos", windows));
// The pinned RunControl has eight slots while the run is parked at ToolFinished.
const STEER_BATCH_LIMIT: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    protocol_version: u32,
    command: String,
    request_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    protocol_version: u32,
    command: String,
    request_id: String,
    /// Set by a multiplexing host, which routes every frame of this turn by it.
    #[serde(default)]
    turn_id: Option<String>,
    run_id: String,
    #[serde(default)]
    host_run_id: Option<String>,
    #[serde(default)]
    fresh_origin: Option<FreshOrigin>,
    session_id: String,
    dir: PathBuf,
    #[serde(default)]
    create: bool,
    #[serde(default)]
    wait_for_session_commit: bool,
    #[serde(default)]
    wait_for_prompt_commit: bool,
    #[serde(default)]
    stop_on_host_eof: bool,
    resume: bool,
    model: String,
    base_url: Url,
    context_window_tokens: u64,
    #[serde(default)]
    input_parts: Vec<String>,
    /// Images that go with the prompt, after its text, as base64 of the file's bytes.
    #[serde(default)]
    input_images: Vec<ResultImage>,
    /// Model-only text placed before the latest prompt in every request; never stored.
    #[serde(default)]
    fresh_parts: Vec<String>,
    /// The host rebuilds the model-only text before every request.
    #[serde(default)]
    fresh_callback: bool,
    /// The session's previous run was stopped by the user.
    #[serde(default)]
    abort_pending_tools: bool,
    display_text: String,
    system_prompt: String,
    #[serde(default)]
    tools: Vec<ToolSpec>,
    #[serde(default)]
    resume_without_input: bool,
    #[serde(default)]
    steer_before_request: bool,
    #[serde(default = "fixture_key")]
    api_key: String,
    #[serde(default)]
    headers: std::collections::HashMap<String, String>,
    #[serde(default)]
    provider_diagnostics: bool,
    #[serde(default)]
    provider_https: bool,
    #[serde(default)]
    provider_ca: Option<String>,
    #[serde(default)]
    image_input: bool,
    /// The wire protocol and credential presentation of a signed-in provider.
    #[serde(default)]
    shape: Option<Shape>,
    /// The model's own output cap, where the host knows it.
    #[serde(default)]
    output_cap: Option<u64>,
    /// Ask the host for the current sign-in before every provider request.
    #[serde(default)]
    refresh_credentials: bool,
    /// The reasoning level the agent asked for, already held to what the model offers; absent for none.
    #[serde(default)]
    thinking: Option<String>,
    /// The host retries, switches and waits on failed requests, so the worker makes none of its own.
    #[serde(default)]
    host_retries: bool,
    /// How many digits the conversation's number has, which PiG's estimate counts in the id it keeps in the prompt.
    #[serde(default)]
    conversation_digits: usize,
    /// The host limits calls to each provider: ask it for a slot before every model request.
    #[serde(default)]
    provider_slots: bool,
    /// What the turn changed in how the conversation is configured: PiG's history gets an entry for it that is newer
    /// than every earlier reply, so its estimate counts the entry after the last reply's usage.
    #[serde(default)]
    config_change: Option<pig::Change>,
    /// The host's run, which adds its configuration entry to PiG's history once however often the worker restarts it.
    #[serde(default)]
    config_run: String,
}

/// Octet's effort for one of PiG's thinking levels.
fn effort(level: &str) -> Option<octet_ai::ReasoningEffort> {
    use octet_ai::ReasoningEffort::{High, Low, Max, Medium, Minimal, Xhigh};
    Some(match level {
        "minimal" => Minimal,
        "low" => Low,
        "medium" => Medium,
        "high" => High,
        "xhigh" => Xhigh,
        "max" => Max,
        _ => return None,
    })
}

/// How a signed-in provider is reached: the host resolves the credential and
/// the URL, the worker speaks the protocol and presents the credential.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shape {
    api: String,
    auth: String,
    #[serde(default)]
    provider: String,
    /// The catalogue's facts about the model: what its request may carry.
    #[serde(default)]
    facts: Value,
}

/// Watches each provider response of a run for the host.
struct ObserveFactory(pig::Observe);

impl octet_agent::extension_provider::ProviderRequestHookFactory for ObserveFactory {
    fn bind_provider_request_hook(
        &self,
        _resource_owner: &str,
        _warnings: &octet_agent::extension_provider::ProviderHookWarnings,
    ) -> std::result::Result<Option<Arc<dyn octet_ai::ProviderRequestHook>>, String> {
        Ok(Some(Arc::new(self.0.clone())))
    }
}

/// Tells the host how each provider response of a run went, for its per-provider limit.
struct SlotFactory(slot::Slot);

impl octet_agent::extension_provider::ProviderRequestHookFactory for SlotFactory {
    fn bind_provider_request_hook(
        &self,
        _resource_owner: &str,
        _warnings: &octet_agent::extension_provider::ProviderHookWarnings,
    ) -> std::result::Result<Option<Arc<dyn octet_ai::ProviderRequestHook>>, String> {
        Ok(Some(Arc::new(slot::SlotHook(self.0.clone()))))
    }
}

/// Binds PiG's request shaping to each run of a signed-in route.
struct PigFactory(pig::PigWire);

impl octet_agent::extension_provider::ProviderRequestHookFactory for PigFactory {
    fn bind_provider_request_hook(
        &self,
        _resource_owner: &str,
        _warnings: &octet_agent::extension_provider::ProviderHookWarnings,
    ) -> std::result::Result<Option<Arc<dyn octet_ai::ProviderRequestHook>>, String> {
        Ok(Some(Arc::new(self.0.clone())))
    }
}

/// Binds the request shaping of an endpoint with no catalogue entry.
struct UnlistedFactory(pig::Unlisted);

impl octet_agent::extension_provider::ProviderRequestHookFactory for UnlistedFactory {
    fn bind_provider_request_hook(
        &self,
        _resource_owner: &str,
        _warnings: &octet_agent::extension_provider::ProviderHookWarnings,
    ) -> std::result::Result<Option<Arc<dyn octet_ai::ProviderRequestHook>>, String> {
        Ok(Some(Arc::new(self.0.clone())))
    }
}

const GEMINI_HOST: &str = "generativelanguage.googleapis.com";
const GEMINI_BASE: &str = "https://generativelanguage.googleapis.com/v1beta/";

fn fixture_key() -> String {
    "fixture".into()
}

/// The tools whose schema Go sends with its members in the order their author wrote them; Go marshals every other
/// schema from a map, so its members come sorted by name.
const AUTHORED: [&str; 7] = ["bash", "edit", "find", "ls", "read", "tool_search", "write"];

/// The value with the members of every object sorted by name.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(members) => {
            let mut names: Vec<&String> = members.keys().collect();
            names.sort();
            Value::Object(
                names
                    .into_iter()
                    .map(|name| (name.clone(), sorted(&members[name])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

#[derive(Clone, Deserialize)]
struct ToolSpec {
    name: String,
    description: String,
    parameters: Value,
    /// Callable, but left out of the model's tool list until a tool result loads it.
    #[serde(default)]
    deferred: bool,
}

#[derive(Deserialize)]
struct ToolResult {
    call_id: String,
    content: String,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    terminate: bool,
    /// Deferred tools this result loads, which the model is offered from its next request.
    #[serde(default)]
    add_tools: Vec<String>,
    /// Images a tool returns beside its text, as base64 of the file's bytes.
    #[serde(default)]
    images: Vec<ResultImage>,
}

#[derive(Deserialize)]
struct ResultImage {
    mime_type: String,
    data: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostFrame {
    ToolResult(ToolResult),
    SessionCommit,
    PromptCommit,
    SteerBatch {
        call_id: String,
        messages: Vec<Vec<String>>,
    },
    SteerCommit {
        call_id: String,
    },
    FreshResult {
        call_id: String,
        parts: Vec<String>,
    },
    /// The host's answer to a credential request: the sign-in to present now.
    Credential {
        api_key: String,
    },
    /// The host's grant of a provider slot.
    Slot,
}

type Results = Arc<AsyncMutex<mpsc::UnboundedReceiver<ToolResult>>>;
type Fresh = Arc<AsyncMutex<mpsc::UnboundedReceiver<(String, Vec<String>)>>>;

struct HostTool {
    spec: ToolSpec,
    next: Arc<AtomicU64>,
    results: Results,
    /// The registry the agent runs on, set once every tool is registered.
    host: Arc<std::sync::OnceLock<ExtensionHost>>,
    wire: Wire,
}

/// A host tool parks on the parent's result for this exact call. It is never
/// replayed automatically; the parent decides what an unresolved call means.
#[async_trait::async_trait]
impl Tool for HostTool {
    fn exposure(&self) -> octet_agent::tool::ToolExposure {
        if self.spec.deferred {
            octet_agent::tool::ToolExposure::Deferred
        } else {
            octet_agent::tool::ToolExposure::Direct
        }
    }

    fn definition(&self) -> ToolDef {
        ToolDef {
            async_execution: false,
            constrained_sampling: None,
            name: self.spec.name.clone(),
            description: self.spec.description.clone(),
            parameters: if AUTHORED.contains(&self.spec.name.as_str()) {
                self.spec.parameters.clone()
            } else {
                sorted(&self.spec.parameters)
            },
        }
    }

    fn effect(&self, _args: &Value, _ctx: &ToolContext<'_>) -> Result<ToolEffect, ToolError> {
        Ok(ToolEffect::HostMutation)
    }

    fn replay_safety(&self) -> ReplaySafety {
        ReplaySafety::Unsafe
    }

    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<ToolOutput, ToolError> {
        // The model's own call ID names the call, as Go's tool IDs do; the counter stands in
        // only when a call arrives without one.
        let ordinal = self.next.fetch_add(1, Ordering::Relaxed);
        let call = match ctx.progress.tool_call_identity().0 {
            Some(id) if valid_id(id) => id.to_owned(),
            _ => format!("call-{ordinal}"),
        };
        let mut frame = json!({"type": "tool_call", "call_id": call, "name": self.spec.name, "args": scrub_surrogates(args)});
        if let Some(text) = ctx
            .progress
            .tool_call_identity()
            .0
            .and_then(octet_ai::take_malformed_arguments)
        {
            frame["arguments_text"] = Value::String(text);
        }
        self.wire
            .write(&frame)
            .map_err(|error| ToolError::new(error.to_string()))?;
        let result = {
            let mut results = self.results.lock().await;
            loop {
                let result = results
                    .recv()
                    .await
                    .ok_or_else(|| ToolError::new("host closed before the tool result"))?;
                if result.call_id == call {
                    break result;
                }
            }
        };
        if result.is_error {
            // A refused call that also ends the turn keeps its termination request on the error result, so a batch
            // of results all asking for it ends the run as Go's parked stage does.
            let error = ToolError::new(result.content.clone());
            return Err(if result.terminate {
                error.with_output(ToolOutput::new(result.content).requesting_termination())
            } else {
                error
            });
        }
        if !result.add_tools.is_empty() {
            self.host
                .get()
                .context("tool host missing")
                .and_then(|host| {
                    host.load_tools(&result.add_tools)
                        .map_err(anyhow::Error::msg)
                })
                .map_err(|error| ToolError::new(error.to_string()))?;
        }
        let mut output = ToolOutput::new(result.content);
        for image in result.images {
            let octet_ai::ImageSource::Inline(bytes) =
                serde_json::from_value(json!({"Inline": image.data}))
                    .map_err(|error| ToolError::new(error.to_string()))?
            else {
                return Err(ToolError::new("expected inline image bytes"));
            };
            let mime = image
                .mime_type
                .parse()
                .map_err(|_| ToolError::new("unsupported image type"))?;
            output = output.with_media(octet_ai::Media::image_bytes(bytes, mime));
        }
        Ok(if result.terminate {
            output.requesting_termination()
        } else {
            output
        })
    }
}

/// One prompt image, held to the types every vision provider takes.
fn prompt_image(image: &ResultImage) -> Result<octet_ai::Media> {
    ensure!(
        ["image/png", "image/jpeg", "image/gif", "image/webp"].contains(&image.mime_type.as_str()),
        "unsupported prompt image type"
    );
    let octet_ai::ImageSource::Inline(bytes) =
        serde_json::from_value(json!({"Inline": image.data}))?
    else {
        anyhow::bail!("expected inline image bytes");
    };
    ensure!(!bytes.is_empty(), "empty prompt image");
    Ok(octet_ai::Media::image_bytes(
        bytes,
        image.mime_type.parse()?,
    ))
}

fn read<T: serde::de::DeserializeOwned>(input: &mut impl BufRead) -> Result<T> {
    let mut line = Vec::new();
    input
        .take(FRAME_LIMIT as u64)
        .read_until(b'\n', &mut line)?;
    ensure!(line.last() == Some(&b'\n'), "missing or oversized frame");
    Ok(serde_json::from_slice(&line)?)
}

fn write(frame: &Value) -> Result<()> {
    Wire::default().write(frame)
}

/// Where one turn's frames go: a multiplexed worker names the turn in each.
#[derive(Clone, Default)]
struct Wire(Option<Arc<str>>);

impl Wire {
    fn write(&self, frame: &Value) -> Result<()> {
        let mut encoded = serde_json::to_vec(frame)?;
        if let Some(turn) = &self.0 {
            // The routing id leads the frame, so the host reads it without parsing the rest.
            ensure!(encoded.len() > 2, "empty outbound frame");
            let mut routed = serde_json::to_vec(&json!({ "turn_id": &**turn }))?;
            routed.pop();
            routed.push(b',');
            routed.extend_from_slice(&encoded[1..]);
            encoded = routed;
        }
        ensure!(encoded.len() < FRAME_LIMIT, "outbound frame too large");
        let mut out = io::stdout().lock();
        out.write_all(&encoded)?;
        out.write_all(b"\n")?;
        out.flush()?;
        Ok(())
    }
}

/// A lone surrogate in the arguments reaches the tool as U+FFFD, as Go's decoder gives it; the private character
/// that carries it back to the model is for the request body only.
fn scrub_surrogates(args: Value) -> Value {
    let text = args.to_string();
    let lone = |c: char| (0x10_d800..0x10_e000).contains(&u32::from(c));
    if !text.chars().any(lone) {
        return args;
    }
    let scrubbed: String = text
        .chars()
        .map(|c| if lone(c) { '\u{fffd}' } else { c })
        .collect();
    serde_json::from_str(&scrubbed).unwrap_or(args)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
}

impl Turn {
    fn wire(&self) -> Wire {
        Wire(self.turn_id.as_deref().map(Arc::from))
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.protocol_version == 1 && self.command == "run",
            "invalid run"
        );
        ensure!(
            [&self.request_id, &self.run_id, &self.session_id]
                .into_iter()
                .all(|id| valid_id(id)),
            "invalid run identity"
        );
        ensure!(
            self.create != self.resume,
            "exactly one of create and resume is required"
        );
        ensure!(
            !self.wait_for_session_commit || self.create,
            "session commit requires a new session"
        );
        ensure!(
            !self.wait_for_prompt_commit
                || (self.stop_on_host_eof
                    && self.host_run_id.as_deref().is_some_and(valid_host_run)
                    && !self.resume_without_input
                    && !self.steer_before_request
                    && self.tools.is_empty()),
            "prompt commit requires a fresh foreground text turn without tools or steering"
        );
        if let Some(origin) = &self.fresh_origin {
            ensure!(
                self.wait_for_session_commit
                    && self.stop_on_host_eof
                    && self.host_run_id.as_deref().is_some_and(valid_host_run),
                "Rust provenance requires a new foreground session"
            );
            origin.validate()?;
        }
        ensure!(
            if self.resume_without_input {
                self.input_parts.is_empty()
            } else {
                self.input_parts.len() >= 2
            },
            "resume without input must carry no text parts, and other runs need text"
        );
        ensure!(
            self.input_parts.iter().all(|part| !part.is_empty()),
            "empty text part"
        );
        ensure!(
            self.input_images.is_empty()
                || (self.image_input
                    && self.input_images.len() <= 4
                    && !self.input_parts.is_empty()
                    && !self.wait_for_prompt_commit),
            "prompt images need a vision model, prompt text and no prompt commit"
        );
        ensure!(
            self.fresh_parts.iter().all(|part| !part.is_empty()),
            "empty fresh text part"
        );
        ensure!(
            !self
                .system_prompt
                .chars()
                .chain(self.display_text.chars())
                .any(|c| c.is_control() && !"\n\t".contains(c)),
            "control characters in host text"
        );
        ensure!(
            self.context_window_tokens > 0 && !self.model.is_empty(),
            "invalid model limits"
        );
        let mut names = std::collections::HashSet::new();
        for tool in &self.tools {
            ensure!(
                valid_id(&tool.name)
                    && tool.parameters.is_object()
                    && names.insert(tool.name.as_str()),
                "invalid or duplicate tool"
            );
        }
        if let Some(shape) = &self.shape {
            ensure!(
                [
                    "openai-chat",
                    "openai-responses",
                    "anthropic-messages",
                    "codex-responses",
                    "pi-messages"
                ]
                .contains(&shape.api.as_str())
                    && ["bearer", "x-api-key", "anthropic-oauth", "copilot"]
                        .contains(&shape.auth.as_str()),
                "unsupported provider shape"
            );
        }
        let loopback = match self.base_url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        // A foreground turn may reach a Settings provider over plain HTTP on a private network, as Go's did.
        let remote_http = self.base_url.scheme() == "http" && self.stop_on_host_eof;
        if remote_http {
            if let Some(host) = self.base_url.host() {
                lan::check(&host)?;
            }
        }
        let local_http = self.base_url.scheme() == "http"
            && (remote_http && self.base_url.host().is_some()
                || loopback && self.base_url.port().is_some())
            && !self.provider_https
            && self.provider_ca.is_none();
        let https = self.provider_https
            && self.stop_on_host_eof
            && self.base_url.scheme() == "https"
            && self.base_url.host().is_some()
            && !self.provider_diagnostics
            && !self
                .headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("host"));
        ensure!(
            (local_http || https)
                && self.base_url.username().is_empty()
                && self.base_url.password().is_none()
                && self.base_url.query().is_none()
                && self.base_url.fragment().is_none(),
            "expected loopback or foreground HTTP, or a configured foreground HTTPS provider"
        );
        Ok(())
    }

    fn http_client(&self) -> Result<octet_ai::AiClient> {
        let literal_loopback = matches!(
            self.base_url.host(),
            Some(Host::Ipv4(ip)) if ip.is_loopback()
        ) || matches!(self.base_url.host(), Some(Host::Ipv6(ip)) if ip.is_loopback());
        if self.base_url.scheme() == "http" && !literal_loopback {
            return Ok(octet_ai::AiClient::with_http_client(lan::client()?));
        }
        let Some(pem) = &self.provider_ca else {
            return Ok(octet_ai::AiClient::try_with_proxy_environment(
                Default::default(),
            )?);
        };
        ensure!(
            self.provider_https && pem.len() <= 16 << 10,
            "invalid provider CA"
        );
        let roots = reqwest::Certificate::from_pem_bundle(pem.as_bytes())?;
        ensure!(!roots.is_empty(), "provider CA contains no certificates");
        let mut client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .tls_built_in_root_certs(false);
        for root in roots {
            client = client.add_root_certificate(root);
        }
        Ok(octet_ai::AiClient::with_http_client(client.build()?))
    }

    /// The route's cache conventions: a catalogue route that names no `session_id` header sends none.
    fn cache(&self) -> octet_ai::CacheCompatibility {
        let mut cache = octet_ai::CacheCompatibility::default();
        if let Some(shape) = &self.shape {
            if shape.facts["compat"]["sessionAffinityFormat"] == "openai-nosession" {
                cache.send_session_id_header = false;
            }
        }
        cache
    }

    /// What the catalogue says shapes this model's requests, in Octet's own terms.
    fn preset(&self) -> octet_ai::ModelPreset {
        let mut preset = octet_ai::ModelPreset::default();
        let Some(shape) = &self.shape else {
            return preset;
        };
        let compat = &shape.facts["compat"];
        if shape.api == "anthropic-messages" {
            preset.anthropic_compat = serde_json::from_value(compat.clone()).ok();
        } else {
            // The catalogue's compat record names the knobs Octet's preset keeps under the same names.
            preset.supports_strict_mode = compat["supportsStrictMode"].as_bool();
            preset.supports_openai_grammar_tools = compat["supportsOpenAIGrammarTools"].as_bool();
        }
        preset
    }

    /// What a model that reasons offers, when the agent asked for a level.
    fn reasoning_capability(&self) -> Option<octet_ai::ReasoningCapability> {
        // The host held the level to what the model offers already.
        self.thinking.as_deref().and_then(effort)?;
        Some(octet_ai::ReasoningCapability {
            options: None,
            control: octet_ai::ReasoningControl::Effort,
            exposes_text: true,
            preserves_state: true,
            effort_budgets: None,
            openai_chat_mode: Default::default(),
            min_effort: octet_ai::ReasoningEffort::Minimal,
            max_effort: octet_ai::ReasoningEffort::Max,
        })
    }

    #[cfg(test)]
    fn model(&self) -> Result<Model> {
        self.model_with(&Token::new(if self.api_key.is_empty() {
            "fixture"
        } else {
            &self.api_key
        }))
    }

    fn model_with(&self, token: &Token) -> Result<Model> {
        let mut catalog = ModelCatalog::default();
        let endpoint = EndpointId("polymux-fixture".into());
        let model = ModelId(self.model.clone());
        let mut url = Url::parse(&format!(
            "{}/",
            self.base_url.as_str().trim_end_matches('/')
        ))?;
        // PiG's Anthropic client posts to /v1/messages?beta=true on every route.
        if self
            .shape
            .as_ref()
            .is_some_and(|shape| shape.api == "anthropic-messages")
        {
            url.set_query(Some("beta=true"));
        }
        let key = if self.api_key.is_empty() {
            "fixture"
        } else {
            &self.api_key
        };
        let (protocol, auth, runtime) = match &self.shape {
            // Google's endpoint, even by its OpenAI-compatible path, is served natively as PiG served it:
            // the compatible path loses the thought signatures Gemini needs between tool calls.
            None if self.base_url.host_str() == Some(GEMINI_HOST) => {
                url = Url::parse(GEMINI_BASE)?;
                (
                    Protocol::GoogleGenerativeAi,
                    Auth::header(http::HeaderName::from_static("x-goog-api-key"), key),
                    RequestRuntime::default(),
                )
            }
            None => (
                Protocol::OpenAiChat,
                if self.api_key.is_empty() {
                    Auth::request_signer(Arc::new(Keyless))
                } else {
                    Auth::bearer(key)
                },
                RequestRuntime {
                    openai_chat_profile: OpenAiChatRuntimeProfile::Polymux,
                    ..Default::default()
                },
            ),
            Some(shape) => {
                let mut runtime = RequestRuntime::default();
                let protocol = match shape.api.as_str() {
                    "openai-chat" => {
                        // The PiG-embedded profile keeps a user message's text parts apart.
                        runtime.openai_chat_profile = OpenAiChatRuntimeProfile::Polymux;
                        Protocol::OpenAiChat
                    }
                    "openai-responses" => Protocol::OpenAiResponses,
                    "anthropic-messages" => Protocol::AnthropicMessages,
                    "pi-messages" => Protocol::PiMessages,
                    _ => {
                        runtime.responses_profile = ResponsesRuntimeProfile::Codex;
                        runtime.body_encoding = RequestBodyEncoding::Zstd;
                        Protocol::OpenAiResponses
                    }
                };
                let auth = match shape.auth.as_str() {
                    "x-api-key" => Auth::request_signer(Arc::new(TokenSigner {
                        token: token.clone(),
                        header: http::HeaderName::from_static("x-api-key"),
                        bearer: false,
                    })),
                    // Octet sends Anthropic's subscription betas when the route's
                    // bearer comes from this variable.
                    "anthropic-oauth" => {
                        std::env::set_var("ANTHROPIC_OAUTH_TOKEN", key);
                        Auth::bearer_env("ANTHROPIC_OAUTH_TOKEN")
                    }
                    "copilot" => Auth::request_signer(Arc::new(CopilotSigner {
                        token: token.clone(),
                    })),
                    _ => Auth::request_signer(Arc::new(TokenSigner {
                        token: token.clone(),
                        header: http::header::AUTHORIZATION,
                        bearer: true,
                    })),
                };
                (protocol, auth, runtime)
            }
        };
        catalog.register_endpoint(Endpoint {
            id: endpoint.clone(),
            base_url: url,
            auth,
            default_headers: (&self.headers).try_into()?,
            transport: EndpointTransport::Http,
            runtime,
            timeout: Duration::from_secs(30),
        })?;
        catalog.register_model(ModelSpec {
            id: model.clone(),
            endpoint,
            api_name: self.model.clone(),
            display_name: None,
            protocol,
            capabilities: Capabilities {
                responses_features: Default::default(),
                input_modalities: if self.image_input {
                    ModalitySet::none().with(octet_ai::Modality::Image)
                } else {
                    ModalitySet::none()
                },
                output_modalities: ModalitySet::none(),
                tools: !self.tools.is_empty(),
                parallel_tool_calls: false,
                reasoning: self.reasoning_capability(),
                responses_lite: false,
                agent_delegation: None,
                structured_output: false,
                deferred_tool_loading: false,
            },
            limits: ModelLimits {
                context_window: self.context_window_tokens,
                // A signed-in route's cap is PiG's, set per request on the wire (pig.rs); Octet's own ceiling would
                // take room out of the window that PiG leaves to the transcript.
                max_output_tokens: if self.shape.is_some() {
                    1024
                } else {
                    self.output_cap.unwrap_or(16384)
                }
                .min(self.context_window_tokens),
            },
            context_window_options: None,
            pricing: None,
            cache: self.cache(),
            preset: self.preset(),
        })?;
        Ok(catalog.resolve(&model)?)
    }
}

/// GitHub Copilot's bearer and the per-request headers PiG derives from the
/// transcript: who started the request and whether it carries an image.
struct CopilotSigner {
    token: Token,
}

/// The sign-in a run presents, replaced when the host sends a refreshed one.
#[derive(Clone)]
struct Token(Arc<std::sync::Mutex<String>>);

impl Token {
    fn new(value: &str) -> Self {
        Self(Arc::new(std::sync::Mutex::new(value.to_owned())))
    }

    fn get(&self) -> String {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn set(&self, value: String) {
        *self.0.lock().unwrap_or_else(|poison| poison.into_inner()) = value;
    }
}

// An explicitly empty custom key sends no Authorization header; omitted fixture keys keep their default.
struct Keyless;

#[async_trait::async_trait]
impl RequestSigner for Keyless {
    async fn sign(&self, request: &SigningRequest) -> Result<SignedRequestHeaders, AuthError> {
        Ok(SignedRequestHeaders::new(request.headers().clone(), vec![]))
    }
}

/// A bearer or API-key header carrying the run's current sign-in.
struct TokenSigner {
    token: Token,
    header: http::HeaderName,
    bearer: bool,
}

#[async_trait::async_trait]
impl RequestSigner for TokenSigner {
    async fn sign(&self, request: &SigningRequest) -> Result<SignedRequestHeaders, AuthError> {
        let token = self.token.get();
        let text = if self.bearer {
            format!("Bearer {token}")
        } else {
            token.clone()
        };
        let mut headers = request.headers().clone();
        headers.insert(
            self.header.clone(),
            http::HeaderValue::from_str(&text).map_err(|_| AuthError::Resolve)?,
        );
        Ok(SignedRequestHeaders::new(
            headers,
            vec![octet_ai::Secret::from(token.as_str())],
        ))
    }
}

fn copilot_initiator(body: &Value) -> &'static str {
    // PiG looks at the last transcript message: a user message starts the
    // request, an assistant message or tool result continues it.
    let last = body
        .get("messages")
        .or_else(|| body.get("input"))
        .and_then(Value::as_array)
        .and_then(|items| items.last());
    let Some(last) = last else { return "user" };
    let tool_result = last["type"] == "function_call_output"
        || last["role"] == "tool"
        || last["content"].as_array().is_some_and(|blocks| {
            !blocks.is_empty() && blocks.iter().all(|block| block["type"] == "tool_result")
        });
    if last["role"] == "user" && !tool_result {
        "user"
    } else {
        "agent"
    }
}

fn copilot_vision(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            matches!(
                map.get("type").and_then(Value::as_str),
                Some("image" | "image_url" | "input_image")
            ) || map.values().any(copilot_vision)
        }
        Value::Array(items) => items.iter().any(copilot_vision),
        _ => false,
    }
}

#[async_trait::async_trait]
impl RequestSigner for CopilotSigner {
    async fn sign(&self, request: &SigningRequest) -> Result<SignedRequestHeaders, AuthError> {
        let body: Value = serde_json::from_slice(request.body()).map_err(|_| AuthError::Resolve)?;
        let mut headers = request.headers().clone();
        let value = |text: &str| http::HeaderValue::from_str(text).map_err(|_| AuthError::Resolve);
        headers.insert(
            http::header::AUTHORIZATION,
            value(&format!("Bearer {}", self.token.get()))?,
        );
        headers.insert("x-initiator", value(copilot_initiator(&body))?);
        headers.insert("openai-intent", value("conversation-edits")?);
        if copilot_vision(&body) {
            headers.insert("copilot-vision-request", value("true")?);
        }
        Ok(SignedRequestHeaders::new(
            headers,
            vec![octet_ai::Secret::from(self.token.get().as_str())],
        ))
    }
}

struct Events<'a> {
    turn: &'a Turn,
    seq: usize,
}

impl Events<'_> {
    fn emit(&mut self, kind: &str, data: Value) -> Result<()> {
        self.seq += 1;
        self.turn.wire().write(&json!({
            "protocol_version": 1,
            "request_id": self.turn.request_id,
            "run_id": self.turn.run_id,
            "session_id": self.turn.session_id,
            "seq": self.seq,
            "type": kind,
            "data": data,
        }))
    }
}

/// The bot's earlier replies on the active branch, oldest first, with the usage the provider reported and how long
/// each took (the time since the message before it was saved, which is what a later process can know).
fn session_replies(session: &Session) -> pig::Transcript {
    let usage = session.assistant_usage_index();
    let mut path = Vec::new();
    let mut at = session.head();
    while let Some(id) = at {
        let Some(entry) = session.entry(&id) else {
            break;
        };
        at = entry.parent.clone();
        path.push(entry);
    }
    path.reverse();
    let mut replies = Vec::new();
    let mut results = Vec::new();
    let mut before = None;
    for entry in path {
        if !matches!(entry.value, EntryValue::Message(_)) {
            continue;
        }
        if let EntryValue::Message(octet_ai::Message::User(user)) = &entry.value {
            let took = entry
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.tool_duration_us)
                .map(|micros| micros / 1000);
            for part in &user.content {
                if matches!(part, octet_ai::UserPart::ToolResult(_)) {
                    results.push(took);
                }
            }
        }
        if matches!(
            entry.value,
            EntryValue::Message(octet_ai::Message::Assistant(_))
        ) {
            let synthetic = entry
                .metadata
                .as_ref()
                .is_some_and(|metadata| metadata.local_synthetic_assistant);
            match usage.get(&entry.id).filter(|_| !synthetic) {
                Some(record) => replies.push(pig::Reply {
                    input: record.usage.input_tokens,
                    output: record.usage.output_tokens,
                    cache_read: record.usage.cache_read_tokens,
                    cache_write: record.usage.cache_write_tokens,
                    total: record.usage.total_tokens,
                    millis: entry
                        .timestamp_unix_ms
                        .zip(before)
                        .map(|(end, start): (u64, u64)| end.saturating_sub(start)),
                    counts: true,
                }),
                None => replies.push(pig::Reply::default()),
            }
        }
        before = entry.timestamp_unix_ms;
    }
    pig::Transcript {
        replies,
        results,
        ..Default::default()
    }
}

fn open_session(path: &Path, turn: &Turn) -> Result<Session> {
    if turn.create {
        return Ok(Session::create(path)?);
    }
    let file = octet_agent::secure_fs::open_regular_file_for_append(path)?;
    Ok(Session::open_with_file(path, file)?)
}

const PIG_HANDOFF: &str = "polymux.pig-import";

fn valid_host_run(id: &str) -> bool {
    id.strip_prefix("run:").is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PigOrigin {
    source: String,
    agent: String,
    imported: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FreshOrigin {
    journal: String,
    agent: String,
}

impl FreshOrigin {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.journal.len() == 32
                && self
                    .journal
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "invalid Rust journal identity"
        );
        validate_agent(&self.agent)
    }
}

fn validate_pig_source(source: &str, agent: &str) -> Result<()> {
    let id = source
        .strip_prefix("durable:")
        .context("invalid PiG source")?;
    let number: i64 = id.parse().context("invalid PiG source")?;
    ensure!(number > 0 && number.to_string() == id, "invalid PiG source");
    validate_agent(agent)
}

fn validate_agent(agent: &str) -> Result<()> {
    ensure!(
        !agent.is_empty() && agent.len() <= 256 && !agent.chars().any(char::is_control),
        "invalid PiG agent"
    );
    Ok(())
}

fn journal_path(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.parent() == Some(Path::new(""))
            && path.extension().is_some_and(|ext| ext == "jsonl")
            && path
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(valid_id),
        "invalid Octet transcript filename"
    );
    Ok(std::env::current_dir()?.canonicalize()?.join(path))
}

fn pig_origin(session: &Session) -> Result<PigOrigin> {
    let root = session
        .entries()
        .first()
        .context("empty Octet transcript")?;
    let origin = session
        .extension_entry(&root.id, PIG_HANDOFF)
        .context("missing PiG provenance")?;
    ensure!(
        origin.entry_type == "origin-v1",
        "unsupported PiG provenance"
    );
    let origin: PigOrigin = serde_json::from_value(origin.data)?;
    validate_pig_source(&origin.source, &origin.agent)?;
    ensure!(
        origin.imported >= 1 && origin.imported <= 1024,
        "invalid PiG boundary"
    );
    Ok(origin)
}

fn fresh_origin(session: &Session) -> Result<FreshOrigin> {
    let root = session
        .entries()
        .first()
        .context("empty Octet transcript")?;
    let origin = session
        .extension_entry(&root.id, PIG_HANDOFF)
        .context("missing Rust provenance")?;
    ensure!(
        origin.entry_type == "fresh-v1",
        "unsupported Rust provenance"
    );
    let origin: FreshOrigin = serde_json::from_value(origin.data)?;
    origin.validate()?;
    Ok(origin)
}

fn import_pig(path: &Path, source: String, agent: String) -> Result<()> {
    #[derive(Deserialize)]
    #[serde(untagged, deny_unknown_fields)]
    enum UserPart {
        Text(String),
        Image { png: String },
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ToolCall {
        id: String,
        name: String,
        arguments: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ToolResult {
        id: String,
        name: String,
        text: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    enum Message {
        User(Vec<UserPart>),
        StoppedUser(Vec<String>),
        Assistant { model: String, parts: Vec<String> },
        Calls { model: String, calls: Vec<ToolCall> },
        Results(Vec<ToolResult>),
    }
    let path = journal_path(path)?;
    validate_pig_source(&source, &agent)?;
    let mut input = Vec::new();
    io::stdin().take((512 << 10) + 1).read_to_end(&mut input)?;
    ensure!(input.len() <= 512 << 10, "PiG import exceeds budget");
    let entries: Vec<Message> = serde_json::from_slice(&input)?;
    ensure!(
        matches!(
            entries.first(),
            Some(Message::User(_) | Message::StoppedUser(_))
        ) && matches!(
            entries.last(),
            Some(Message::Assistant { .. } | Message::StoppedUser(_))
        ),
        "incomplete PiG history"
    );
    let mut messages = Vec::with_capacity(entries.len());
    for entry in entries {
        let assistant = |model, content| {
            octet_ai::Message::Assistant(octet_ai::AssistantMessage {
                content,
                model: ModelId(model),
                protocol: Protocol::OpenAiChat,
            })
        };
        let message = match entry {
            Message::User(parts) => octet_ai::Message::User(octet_ai::UserMessage {
                content: parts
                    .into_iter()
                    .map(|part| match part {
                        UserPart::Text(text) => Ok(octet_ai::UserPart::Text(text)),
                        UserPart::Image { png } => {
                            let octet_ai::ImageSource::Inline(bytes) =
                                serde_json::from_value(json!({"Inline": png}))?
                            else {
                                anyhow::bail!("expected inline PiG PNG")
                            };
                            Ok(octet_ai::UserPart::Media(octet_ai::Media::image_bytes(
                                bytes,
                                "image/png".parse()?,
                            )))
                        }
                    })
                    .collect::<Result<_>>()?,
            }),
            Message::StoppedUser(parts) => {
                ensure!(
                    !parts.is_empty() && parts.iter().all(|part| !part.is_empty()),
                    "invalid stopped PiG user"
                );
                octet_ai::Message::User(octet_ai::UserMessage {
                    content: parts.into_iter().map(octet_ai::UserPart::Text).collect(),
                })
            }
            Message::Assistant { model, parts } => assistant(
                model,
                parts
                    .into_iter()
                    .map(octet_ai::AssistantPart::Text)
                    .collect(),
            ),
            Message::Calls { model, calls } => assistant(
                model,
                calls
                    .into_iter()
                    .map(|call| {
                        octet_ai::AssistantPart::ToolCall(octet_ai::ToolCall {
                            id: octet_ai::ToolCallId(call.id),
                            name: call.name,
                            arguments_json: call.arguments,
                            async_execution: false,
                            argument_error: None,
                        })
                    })
                    .collect(),
            ),
            // The journal coalesces adjacent tool results into one native user turn.
            Message::Results(results) => octet_ai::Message::User(octet_ai::UserMessage {
                content: results
                    .into_iter()
                    .map(|result| {
                        octet_ai::UserPart::ToolResult(octet_ai::ToolResult {
                            tool_call_id: octet_ai::ToolCallId(result.id),
                            content: vec![octet_ai::ToolResultPart::Text(result.text)],
                            is_error: false,
                            added_tool_names: None,
                            tool_name: Some(result.name),
                        })
                    })
                    .collect(),
            }),
        };
        messages.push(message);
    }
    let imported = messages.len();
    let mut session = Session::create(&path)?;
    // A log kept for an earlier journal at this path describes another transcript.
    let _ = fs::remove_file(path.with_extension("system"));
    session.append_extension_entry(
        PIG_HANDOFF,
        None,
        "origin-v1",
        serde_json::to_value(PigOrigin {
            source: source.clone(),
            agent: agent.clone(),
            imported,
        })?,
    )?;
    for message in &messages {
        session.append(EntryValue::Message(message.clone()))?;
    }
    drop(session);
    let file = octet_agent::secure_fs::open_regular_file_for_append(&path)?;
    file.sync_all()?;
    let reopened = Session::open_with_file(path, file)?;
    let origin = pig_origin(&reopened)?;
    ensure!(
        origin.source == source
            && origin.agent == agent
            && origin.imported == imported
            && serde_json::to_value(reopened.context()?)? == serde_json::to_value(messages)?,
        "Octet context did not match the PiG import"
    );
    Ok(())
}

fn check_journal(raw: &[u8]) -> Result<()> {
    const INVALID: &str = "unsupported Octet journal history";
    let records = raw
        .strip_suffix(b"\n")
        .context("incomplete Octet journal")?;
    let mut head = None;
    let mut next_head = None;
    for (i, line) in records.split(|&byte| byte == b'\n').enumerate() {
        ensure!(i < 4096 && line.len() <= FRAME_LIMIT, INVALID);
        match serde_json::from_slice::<SessionRecord>(line).context(INVALID)? {
            SessionRecord::Header { .. } if i == 0 => {}
            SessionRecord::Entry(entry) if next_head.is_none() && entry.parent == head => {
                next_head = Some(entry.id);
            }
            SessionRecord::Head { id, .. } if next_head.as_ref() == Some(&id) => {
                head = next_head.take();
            }
            SessionRecord::Usage { record }
                if next_head.is_none()
                    && matches!(&record.kind, UsageRecordKind::AssistantTurn { assistant }
                        if head.as_ref() == Some(assistant)) => {}
            SessionRecord::Checkpoint {
                head: checkpoint, ..
            } if next_head.is_none() && head.as_ref() == Some(&checkpoint) => {}
            _ => anyhow::bail!(INVALID),
        }
    }
    ensure!(next_head.is_none() && head.is_some(), INVALID);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn writer_lock(path: &Path) -> Result<(fs::File, (u64, u64))> {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.with_extension("jsonl.writer.lock"))
        .context("open prompt writer lock")?;
    let info = lock.metadata()?;
    ensure!(
        info.is_file()
            && info.uid() == unsafe { libc::geteuid() }
            && info.mode() & 0o077 == 0
            && info.nlink() == 1,
        "prompt writer lock must be an owner-private regular file"
    );
    lock.try_lock().context("acquire prompt writer lock")?;
    Ok((lock, (info.dev(), info.ino())))
}

/// The same checks on Windows: no reparse point, one link, owned by this user. The
/// identity is the volume serial and file index the server compares.
#[cfg(windows)]
fn writer_lock(path: &Path) -> Result<(fs::File, (u64, u64))> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path.with_extension("jsonl.writer.lock"))
        .context("open prompt writer lock")?;
    // SAFETY: the handle is open and info is writable.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { GetFileInformationByHandle(lock.as_raw_handle() as _, &mut info) } != 0,
        "inspect prompt writer lock"
    );
    ensure!(
        lock.metadata()?.is_file()
            && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && info.nNumberOfLinks == 1
            && owned(&lock)?,
        "prompt writer lock must be an owner-private regular file"
    );
    lock.try_lock().context("acquire prompt writer lock")?;
    let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
    Ok((lock, (u64::from(info.dwVolumeSerialNumber), index)))
}

/// Whether this process's user (or its default owner, such as Administrators) owns `file`.
#[cfg(windows)]
fn owned(file: &fs::File) -> Result<bool> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{LocalFree, HANDLE},
        Security::{
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            EqualSid, GetTokenInformation, TokenOwner, TokenUser, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, PSID, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    let mut owner: PSID = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: the handle is open; both out pointers are writable.
    let code = unsafe {
        GetSecurityInfo(
            file.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    ensure!(code == 0, io::Error::from_raw_os_error(code as i32));
    let mut raw: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo handle needs no closing; raw is writable.
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } != 0;
    // SAFETY: OpenProcessToken returned an owned handle when it succeeded.
    let token = opened.then(|| unsafe { OwnedHandle::from_raw_handle(raw as _) });
    let mut mine = false;
    for class in [TokenUser, TokenOwner] {
        let Some(token) = &token else { break };
        let mut buffer = [0u64; 64];
        let mut size = 0;
        // SAFETY: the buffer holds the stated number of bytes.
        let read = unsafe {
            GetTokenInformation(
                token.as_raw_handle() as HANDLE,
                class,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&buffer) as u32,
                &mut size,
            )
        } != 0;
        if !read {
            continue;
        }
        // SAFETY: the buffer holds the structure the class names; its SID points into it.
        let sid = unsafe {
            if class == TokenUser {
                (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid
            } else {
                (*buffer.as_ptr().cast::<TOKEN_OWNER>()).Owner
            }
        };
        // SAFETY: both SIDs are valid while their buffers live.
        mine |= unsafe { EqualSid(sid, owner) } != 0;
    }
    // SAFETY: GetSecurityInfo allocated the descriptor with LocalAlloc.
    unsafe { LocalFree(descriptor) };
    Ok(mine)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn writer_lock(_: &Path) -> Result<(fs::File, (u64, u64))> {
    anyhow::bail!("prompt writer lock is unavailable on this platform")
}

/// Makes a folder's entries durable. Windows offers no folder flush; NTFS journals
/// its metadata, so there is nothing to do.
fn sync_dir(path: &Path) -> io::Result<()> {
    if cfg!(windows) {
        return Ok(());
    }
    fs::File::open(path)?.sync_all()
}

fn prompt_checkpoint(
    mut file: fs::File,
    before: u64,
    path: &Path,
    turn: &Turn,
    (lock_dev, lock_ino): (u64, u64),
) -> Result<Value> {
    const LIMIT: u64 = 2 << 20;
    let mut raw = Vec::new();
    (&mut file).take(LIMIT + 1).read_to_end(&mut raw)?;
    let bytes = raw.len() as u64;
    ensure!(
        bytes > before && bytes <= LIMIT,
        "prompt checkpoint did not advance within the journal budget"
    );
    check_journal(&raw)?;
    file.sync_all()?;
    sync_dir(path.parent().context("missing prompt directory")?)?;
    file.seek(SeekFrom::Start(0))?;
    let session = Session::open_read_only_with_file(path.to_owned(), file)?;
    let entry = session.entries().last().context("missing prompt entry")?;
    let EntryValue::Message(octet_ai::Message::User(user)) = &entry.value else {
        anyhow::bail!("prompt checkpoint does not end with a user entry");
    };
    ensure!(
        session.head().as_ref() == Some(&entry.id)
            && user.content.len() == turn.input_parts.len()
            && user
                .content
                .iter()
                .zip(&turn.input_parts)
                .all(|(part, want)| matches!(part, octet_ai::UserPart::Text(text) if text == want)),
        "prompt checkpoint does not match the submitted input"
    );
    Ok(json!({
        "bytes": raw.len(), "entry": entry.id.0, "host_run_id": turn.host_run_id,
        "writer_lock_dev": lock_dev, "writer_lock_ino": lock_ino,
    }))
}

#[derive(Serialize)]
struct HandbackMessage<'a> {
    role: &'static str,
    parts: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    png: Option<HandbackPng>,
}

#[derive(Serialize)]
struct HandbackPng {
    index: usize,
    data: Value,
}

fn noop_config(entry: &octet_agent::Entry) -> bool {
    matches!(
        entry.value,
        EntryValue::Config {
            model: None,
            reasoning: None,
            reasoning_mode: None
        }
    )
}

fn handback_messages(
    session: &Session,
    imported: usize,
) -> Result<(Vec<HandbackMessage<'_>>, Vec<String>)> {
    const UNSUPPORTED: &str =
        "handback requires complete linear text turns with at most one imported PNG";
    ensure!(imported % 2 == 0, UNSUPPORTED);
    let (root, rest) = session.entries().split_first().context(UNSUPPORTED)?;
    ensure!(noop_config(root), UNSUPPORTED);
    let mut entries = rest.iter();
    let mut messages = Vec::new();
    let mut runs = Vec::new();
    let mut seen_png = false;
    while let Some(user) = entries.next() {
        ensure!(messages.len() < 1024, UNSUPPORTED);
        let assistant = entries.next().context(UNSUPPORTED)?;
        let EntryValue::Message(octet_ai::Message::User(user)) = &user.value else {
            anyhow::bail!(UNSUPPORTED);
        };
        let EntryValue::Message(octet_ai::Message::Assistant(reply)) = &assistant.value else {
            anyhow::bail!(UNSUPPORTED);
        };
        let [octet_ai::AssistantPart::Text(text)] = reply.content.as_slice() else {
            anyhow::bail!(UNSUPPORTED);
        };
        ensure!(
            !text.trim().is_empty()
                && !reply.model.0.is_empty()
                && reply.protocol == Protocol::OpenAiChat,
            UNSUPPORTED
        );
        let mut parts = Vec::new();
        let mut png = None;
        for (index, part) in user.content.iter().enumerate() {
            match part {
                octet_ai::UserPart::Text(text) if !text.is_empty() => parts.push(text.as_str()),
                octet_ai::UserPart::Media(octet_ai::Media::Image(image))
                    if messages.len() < imported
                        && !seen_png
                        && image.detail.is_none()
                        && image
                            .media_type
                            .as_ref()
                            .is_some_and(|kind| kind.as_ref() == "image/png") =>
                {
                    let octet_ai::ImageSource::Inline(bytes) = &image.source else {
                        anyhow::bail!(UNSUPPORTED);
                    };
                    ensure!(
                        bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() <= 128 << 10,
                        UNSUPPORTED
                    );
                    let Value::Object(mut encoded) = serde_json::to_value(&image.source)? else {
                        anyhow::bail!(UNSUPPORTED);
                    };
                    let data = encoded
                        .remove("Inline")
                        .filter(Value::is_string)
                        .context(UNSUPPORTED)?;
                    png = Some(HandbackPng { index, data });
                    seen_png = true;
                }
                _ => anyhow::bail!(UNSUPPORTED),
            }
        }
        ensure!(!parts.is_empty() || png.is_some(), UNSUPPORTED);
        if messages.len() >= imported {
            let outcome = entries.next().context(UNSUPPORTED)?;
            ensure!(noop_config(outcome), UNSUPPORTED);
            let receipt = session
                .extension_entry(&outcome.id, PIG_HANDOFF)
                .context(UNSUPPORTED)?;
            let run = receipt.data.as_str().context(UNSUPPORTED)?;
            ensure!(
                receipt.entry_type == "completed-run-v1"
                    && valid_host_run(run)
                    && !runs.iter().any(|existing| existing == run),
                UNSUPPORTED
            );
            let mut usage = session.usage_records().iter().filter(|usage| matches!(
                &usage.kind, UsageRecordKind::AssistantTurn { assistant: id } if id == &assistant.id
            ));
            ensure!(
                usage
                    .next()
                    .is_some_and(|usage| usage.stop_reason == Some(octet_ai::StopReason::EndTurn))
                    && usage.next().is_none(),
                "assistant turn has no unique natural-stop receipt"
            );
            runs.push(run.to_owned());
        }
        messages.push(HandbackMessage {
            role: "user",
            parts,
            model: None,
            png,
        });
        messages.push(HandbackMessage {
            role: "assistant",
            parts: vec![text],
            model: Some(&reply.model.0),
            png: None,
        });
    }
    ensure!(
        messages.len() >= imported && session.usage_records().len() == runs.len(),
        UNSUPPORTED
    );
    Ok((messages, runs))
}

// The caller must hold the shared server lock. Export adds no entries and repairs nothing.
fn export_handback(path: &Path) -> Result<()> {
    const LIMIT: usize = 2 << 20;
    let path = journal_path(path)?;
    let mut file = octet_agent::secure_fs::open_regular_file_for_read(&path)?;
    let mut raw = Vec::new();
    (&mut file).take((LIMIT + 1) as u64).read_to_end(&mut raw)?;
    ensure!(raw.len() <= LIMIT, "Octet journal exceeds handback budget");
    check_journal(&raw)?;
    file.seek(SeekFrom::Start(0))?;
    let session = Session::open_read_only_with_file(path, file)?;
    if let Ok(origin) = pig_origin(&session) {
        let (messages, runs) = handback_messages(&session, origin.imported)?;
        return write(&json!({
            "source": origin.source, "agent": origin.agent, "imported": origin.imported,
            "messages": messages, "runs": runs,
        }));
    }
    let origin = fresh_origin(&session)?;
    let (messages, runs) = handback_messages(&session, 0)?;
    ensure!(!runs.is_empty(), "fresh handback requires a completed turn");
    write(&json!({
        "journal": origin.journal, "agent": origin.agent, "imported": 0,
        "messages": messages, "runs": runs,
    }))
}

/// The channels one turn reads the host's frames from.
struct Sinks {
    results: mpsc::UnboundedSender<ToolResult>,
    steer: mpsc::UnboundedSender<HostFrame>,
    fresh: mpsc::UnboundedSender<(String, Vec<String>)>,
    credentials: mpsc::UnboundedSender<String>,
    grants: mpsc::UnboundedSender<()>,
}

struct Inbox {
    results: mpsc::UnboundedReceiver<ToolResult>,
    steers: mpsc::UnboundedReceiver<HostFrame>,
    fresh: mpsc::UnboundedReceiver<(String, Vec<String>)>,
    credentials: mpsc::UnboundedReceiver<String>,
    grants: mpsc::UnboundedReceiver<()>,
}

fn inbox() -> (Sinks, Inbox) {
    let (results, results_rx) = mpsc::unbounded_channel();
    let (steer, steers) = mpsc::unbounded_channel();
    let (fresh, fresh_rx) = mpsc::unbounded_channel();
    let (credentials, credentials_rx) = mpsc::unbounded_channel();
    let (grants, grants_rx) = mpsc::unbounded_channel();
    (
        Sinks {
            results,
            steer,
            fresh,
            credentials,
            grants,
        },
        Inbox {
            results: results_rx,
            steers,
            fresh: fresh_rx,
            credentials: credentials_rx,
            grants: grants_rx,
        },
    )
}

impl Sinks {
    /// Hands one frame to its turn; false once the turn is gone.
    fn route(&self, frame: HostFrame) -> bool {
        match frame {
            HostFrame::ToolResult(result) => self.results.send(result).is_ok(),
            HostFrame::FreshResult { call_id, parts } => self.fresh.send((call_id, parts)).is_ok(),
            HostFrame::Credential { api_key } => self.credentials.send(api_key).is_ok(),
            HostFrame::Slot => self.grants.send(()).is_ok(),
            frame => self.steer.send(frame).is_ok(),
        }
    }
}

/// The turn's directory, which must be the worker's own.
fn checked_dir(turn: &Turn) -> Result<PathBuf> {
    turn.validate()?;
    let dir = fs::canonicalize(&turn.dir)?;
    ensure!(
        dir == fs::canonicalize(std::env::current_dir()?)? && dir.join(&turn.session_id) != dir,
        "invalid fixture directory"
    );
    Ok(dir)
}

async fn run(turn: &Turn, events: &mut Events<'_>) -> Result<()> {
    let dir = checked_dir(turn)?;
    let (sinks, inbox) = inbox();
    let (host, host_eof) = oneshot::channel::<()>();
    std::thread::spawn(move || {
        // Dropping the sender wakes the foreground turn even if it is blocked on I/O.
        let _host = host;
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { return };
            if let Ok(frame) = serde_json::from_str::<HostFrame>(&line) {
                if !sinks.route(frame) {
                    return;
                }
            }
        }
    });
    let running = octet_ai::with_malformed_arguments(run_turn(turn, events, dir, inbox));
    if !turn.stop_on_host_eof {
        return running.await;
    }
    tokio::select! {
        biased;
        _ = host_eof => Ok(()),
        result = running => result,
    }
}

async fn run_turn(turn: &Turn, events: &mut Events<'_>, dir: PathBuf, inbox: Inbox) -> Result<()> {
    let Inbox {
        results: receive,
        mut steers,
        fresh: fresh_receive,
        credentials: credential_replies,
        grants: slot_grants,
    } = inbox;
    let wire = turn.wire();
    let path = dir.join(format!("{}.jsonl", turn.session_id));
    // Keep the descriptor until the turn (including its last journal append) drops.
    let writer = turn
        .wait_for_prompt_commit
        .then(|| writer_lock(&path))
        .transpose()?;
    let results: Results = Arc::new(AsyncMutex::new(receive));
    let next = Arc::new(AtomicU64::new(0));
    let mut extensions = ExtensionHost::new();
    let observed = pig::Observe::default();
    let history = pig::History::default();
    let requested = Arc::new(std::sync::Mutex::new(None));
    extensions.provider_request_hook(ObserveFactory(observed.clone()));
    let slot = turn
        .provider_slots
        .then(|| slot::Slot::new(slot_grants, wire.clone()));
    if let Some(slot) = &slot {
        extensions.provider_request_hook(SlotFactory(slot.clone()));
    }
    let token = Token::new(if turn.api_key.is_empty() {
        "fixture"
    } else {
        &turn.api_key
    });
    if turn.shape.is_none() {
        extensions.provider_request_hook(UnlistedFactory(pig::Unlisted {
            base_url: turn.base_url.to_string(),
        }));
    }
    if let Some(shape) = &turn.shape {
        extensions.provider_request_hook(PigFactory(pig::PigWire {
            refresh: turn.refresh_credentials.then(|| pig::Refresh {
                token: token.clone(),
                replies: Arc::new(AsyncMutex::new(credential_replies)),
                anthropic_oauth: shape.auth == "anthropic-oauth",
                started: Arc::default(),
                wire: wire.clone(),
            }),
            api: shape.api.clone(),
            provider: shape.provider.clone(),
            oauth: shape.auth == "anthropic-oauth",
            facts: shape.facts.clone(),
            has_tools: !turn.tools.is_empty(),
            max_output_tokens: turn.output_cap.unwrap_or_default(),
            window: turn.context_window_tokens,
            thinking: turn.thinking.clone().unwrap_or_else(|| "off".into()),
            history: history.clone(),
            requested: requested.clone(),
            marker_digits: turn.conversation_digits,
        }));
    }
    let host = Arc::new(std::sync::OnceLock::new());
    for spec in &turn.tools {
        extensions.tool(HostTool {
            spec: spec.clone(),
            next: next.clone(),
            results: results.clone(),
            host: host.clone(),
            wire: wire.clone(),
        });
    }
    let _ = host.set(extensions.clone());
    let policy = if turn.tools.is_empty() {
        EffectPolicy::Controlled
    } else {
        EffectPolicy::UnsafeHost
    };
    let rejection = Arc::new(std::sync::Mutex::new(None));
    let refused_body = Arc::new(std::sync::Mutex::new(None));
    let mut client = turn
        .http_client()?
        .capture_rejection_body(refused_body.clone());
    if turn.provider_diagnostics || turn.shape.is_some() {
        client = client.capture_polymux_rejection(rejection.clone());
    }
    let mut session = open_session(&path, turn)?;
    {
        let mut earlier = session_replies(&session);
        earlier.change = turn.config_change.clone();
        // PiG's history keeps every configuration change as its own system message; this log keeps them between turns.
        // A turn that names no run (an isolated one, a routing or voice call) keeps nothing, as its journal is removed.
        let sidecar = (!turn.config_run.is_empty()).then(|| path.with_extension("system"));
        earlier.log = match &sidecar {
            Some(sidecar) if !turn.create => pig::load_log(sidecar),
            _ => Vec::new(),
        };
        earlier.sidecar = sidecar;
        earlier.run = turn.config_run.clone();
        *history.lock().unwrap_or_else(|e| e.into_inner()) = earlier;
    }
    if let Some(origin) = &turn.fresh_origin {
        session.append_extension_entry(
            PIG_HANDOFF,
            None,
            "fresh-v1",
            serde_json::to_value(origin)?,
        )?;
        octet_agent::secure_fs::open_regular_file_for_append(&path)?.sync_all()?;
        sync_dir(&dir)?;
        sync_dir(dir.parent().context("missing Octet parent directory")?)?;
    }
    if !turn.create
        && !turn.image_input
        && session.context_ref()?.iter().any(|message| {
            matches!(message, octet_ai::Message::User(user) if user.content.iter().any(|part|
            matches!(part, octet_ai::UserPart::Media(octet_ai::Media::Image(_)))))
        })
    {
        return events.emit(
            "final_result",
            json!({"status":"error","code":"image_input_required"}),
        );
    }
    // Go's file and shell tools bound their own text to 50 KB plus the notes
    // that follow it, so the worker's default 50 KiB cap would cut a full tail
    // in the middle.
    let mut sandbox = SandboxConfig::new(dir);
    sandbox.max_output_bytes = 64 * 1024;
    let mut agent = Agent::new(AgentConfig {
        client,
        model: turn.model_with(&token)?,
        session,
        system: turn.system_prompt.clone(),
        sandbox,
        effect_broker: EffectBroker::new(policy),
        extensions,
        max_turns: None,
        reasoning: turn
            .thinking
            .as_deref()
            .and_then(effort)
            .map_or(ReasoningConfig::Off, ReasoningConfig::Effort),
        reasoning_mode: ReasoningMode::Standard,
        // PiG keys a provider's prompt cache on the session of a signed-in route.
        cache_retention: if turn.shape.is_some() {
            CacheRetention::Short
        } else {
            CacheRetention::None
        },
        session_id: turn.shape.is_some().then(|| turn.session_id.clone()),
    })?;
    agent.set_cache_warming_mode(CacheWarmMode::Off)?;
    agent.set_max_network_wait(Some(Duration::ZERO));
    agent.set_provider_retries_enabled(!turn.host_retries);
    agent.set_resumable_failure(turn.host_retries);
    agent.set_prompt_display_text(Some(turn.display_text.clone()));
    agent.set_fresh_context(turn.fresh_parts.clone());
    // Each model request first asks the host for its context (when the host builds it) and then for a provider slot:
    // this runs before the request is built, outside the hooks' short deadline, so a request queued behind the
    // provider's limit waits as long as it must.
    if turn.fresh_callback || slot.is_some() {
        let fresh: Fresh = Arc::new(AsyncMutex::new(fresh_receive));
        let counter = Arc::new(AtomicU64::new(0));
        let callback = turn.fresh_callback;
        let fixed = turn.fresh_parts.clone();
        let slot = slot.clone();
        let wire = wire.clone();
        agent.set_fresh_source(Arc::new(move || {
            let fresh = fresh.clone();
            let wire = wire.clone();
            let call = format!("fresh-{}", counter.fetch_add(1, Ordering::Relaxed));
            let slot = slot.clone();
            let fixed = fixed.clone();
            Box::pin(async move {
                let mut parts = fixed;
                if callback {
                    parts = Vec::new();
                    if wire
                        .write(&json!({"type": "fresh_request", "call_id": call}))
                        .is_ok()
                    {
                        let mut fresh = fresh.lock().await;
                        while let Some((id, answer)) = fresh.recv().await {
                            if id == call {
                                parts = answer;
                                break;
                            }
                        }
                    }
                }
                if let Some(slot) = &slot {
                    slot.enter().await;
                }
                parts
            })
        }));
    }
    agent.set_abort_pending_tools(turn.abort_pending_tools);
    let mut parts: Vec<InputPart> = turn
        .input_parts
        .iter()
        .cloned()
        .map(InputPart::Text)
        .collect();
    for image in &turn.input_images {
        parts.push(InputPart::Media(prompt_image(image)?));
    }
    let input = UserInput::from(parts);

    events.emit("accepted", json!({"registered_tools": []}))?;
    if turn.wait_for_session_commit {
        ensure!(
            matches!(steers.recv().await, Some(HostFrame::SessionCommit)),
            "host closed before session commit"
        );
    }
    let checkpoint = if let Some((_, identity)) = &writer {
        let file = octet_agent::secure_fs::open_regular_file_for_read(&path)?;
        let before = file.metadata()?.len();
        Some((file, before, *identity))
    } else {
        None
    };
    let mut active = if turn.resume_without_input {
        agent.resume().await?
    } else {
        agent.prompt(input).await?
    };
    if let Some((file, before, identity)) = checkpoint {
        // Polling the run starts inference; the host must record the user boundary first.
        events.emit(
            "prompt_checkpoint",
            prompt_checkpoint(file, before, &path, turn, identity)?,
        )?;
        ensure!(
            matches!(steers.recv().await, Some(HostFrame::PromptCommit)),
            "host closed before prompt commit"
        );
    }
    let mut output = String::new();
    let mut pending = None;
    let mut started = false;
    let known: std::collections::HashSet<&str> =
        turn.tools.iter().map(|tool| tool.name.as_str()).collect();
    let mut unknown = std::collections::HashMap::new();
    while let Some(event) = active.next().await {
        if let (Some(slot), AgentEvent::TurnFinished { .. } | AgentEvent::RunFinished { .. }) =
            (&slot, &event)
        {
            slot.end();
        }
        if let AgentEvent::ToolFinished { duration, .. } = &event {
            history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .results
                .push(Some(duration.as_millis() as u64));
        }
        // A call to a tool the host never offered is refused here; the host keeps its row, as Go does.
        match &event {
            AgentEvent::ToolStarted { id, name, .. } if !known.contains(name.as_str()) => {
                unknown.insert(id.0.clone(), name.clone());
            }
            AgentEvent::ToolFinished { id, .. } => {
                if let Some(name) = unknown.remove(&id.0) {
                    events.emit("tool_unknown", json!({"call_id": id.0, "name": name}))?;
                }
            }
            _ => {}
        }
        match event {
            AgentEvent::OutputDelta { channel, text } => {
                started = true;
                let channel = match channel {
                    OutputChannel::Text => "text",
                    OutputChannel::Reasoning => "reasoning",
                };
                events.emit("model_delta", json!({"channel": channel, "text": text}))?;
            }
            AgentEvent::TurnFinished {
                message,
                usage,
                turn_usage,
                ..
            } => {
                pig::note_reply(&history, &requested, &turn_usage, true);
                output = message
                    .content
                    .into_iter()
                    .filter_map(|part| match part {
                        octet_ai::AssistantPart::Text(text) => Some(text),
                        _ => None,
                    })
                    .collect();
                events.emit(
                    "model_step",
                    json!({"run_usage": {"input": usage.input_tokens, "output": usage.output_tokens}}),
                )?;
            }
            AgentEvent::ToolFinished { id, result, .. }
                if turn.steer_before_request
                    && !result.as_ref().is_ok_and(|result| result.terminates_run()) =>
            {
                wire.write(&json!({"type": "steer_ready", "call_id": id.0}))?;
                let Some(HostFrame::SteerBatch { call_id, messages }) = steers.recv().await else {
                    anyhow::bail!("missing fixture steer batch");
                };
                ensure!(call_id == id.0, "unexpected fixture steer boundary");
                validate_steers(&messages)?;
                if !messages.is_empty() {
                    let count = messages.len();
                    for parts in messages {
                        active
                            .control()
                            .steer(UserInput::from(
                                parts.into_iter().map(InputPart::Text).collect::<Vec<_>>(),
                            ))
                            .await?;
                    }
                    pending = Some((call_id, count));
                }
            }
            AgentEvent::SteeringDelivered { messages } => {
                let (call, count) = pending.take().context("unexpected fixture steer")?;
                ensure!(messages.len() == count, "incomplete fixture steer batch");
                wire.write(&json!({"type": "steer_saved", "call_id": call, "count": count}))?;
                let Some(HostFrame::SteerCommit { call_id }) = steers.recv().await else {
                    anyhow::bail!("host closed before steer commit");
                };
                ensure!(call_id == call, "unexpected steer commit");
            }
            AgentEvent::RunFinished { reason, .. } => {
                ensure!(pending.is_none(), "fixture steer was not saved");
                if let FinishReason::Failed(AgentError::Ai(octet_ai::AiError::Http(error))) =
                    &reason
                {
                    if error.status.as_u16() == 400 && turn.shape.is_none() {
                        if let Some(detail) =
                            rejection.lock().unwrap_or_else(|e| e.into_inner()).take()
                        {
                            return events.emit(
                                "final_result",
                                json!({
                                    "status": "error", "provider_http_400": detail
                                }),
                            );
                        }
                    }
                }
                // The transcript fills the window: PiG's fallback layer sends no request and leaves the model unavailable.
                if let FinishReason::Failed(AgentError::ContextExceeded { .. }) = &reason {
                    return events.emit(
                        "final_result",
                        json!({"status": "error", "provider_failure": {"kind": "unavailable", "context_full": true, "started": started}}),
                    );
                }
                if let FinishReason::Failed(AgentError::Ai(error)) = &reason {
                    let seen = observed.0.lock().unwrap_or_else(|e| e.into_inner());
                    return events.emit(
                        "final_result",
                        json!({
                            "status": "error",
                            "provider_failure": pig::provider_failure(
                                error,
                                rejection.lock().unwrap_or_else(|e| e.into_inner()).take(),
                                &seen,
                                started,
                                (
                                    turn.shape.as_ref().map_or("openai-completions", |shape| shape.api.as_str()),
                                    turn.shape.as_ref().map_or("custom", |shape| shape.provider.as_str()),
                                ),
                                refused_body.lock().unwrap_or_else(|e| e.into_inner()).take(),
                            ),
                        }),
                    );
                }
                ensure!(matches!(reason, FinishReason::Completed), "{reason:?}");
                drop(active);
                if pig_origin(agent.session()).is_ok() || fresh_origin(agent.session()).is_ok() {
                    let id = turn
                        .host_run_id
                        .as_deref()
                        .filter(|id| valid_host_run(id))
                        .context("missing Polymux run identity")?;
                    let head = agent.session().head();
                    drop(agent);
                    let file = octet_agent::secure_fs::open_regular_file_for_append(&path)?;
                    let mut session = Session::open_with_file(&path, file)?;
                    ensure!(
                        head == session.head(),
                        "Octet head changed during settlement"
                    );
                    session.append_extension_entry(
                        PIG_HANDOFF,
                        None,
                        "completed-run-v1",
                        json!(id),
                    )?;
                }
                return events.emit(
                    "final_result",
                    json!({"status": "completed", "output": output, "sessionFile": path}),
                );
            }
            _ => {}
        }
    }
    anyhow::bail!("run ended without a settlement")
}

fn validate_steers(messages: &[Vec<String>]) -> Result<()> {
    ensure!(
        messages.len() <= STEER_BATCH_LIMIT,
        "oversized fixture steer batch"
    );
    ensure!(
        messages
            .iter()
            .all(|parts| !parts.is_empty() && !parts.iter().any(String::is_empty)),
        "invalid fixture steer message"
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("--import-pig") => {
            let path = args.next().context("missing PiG destination filename")?;
            let source = args
                .next()
                .and_then(|v| v.into_string().ok())
                .context("missing PiG source")?;
            let agent = args
                .next()
                .and_then(|v| v.into_string().ok())
                .context("missing PiG agent")?;
            ensure!(args.next().is_none(), "unexpected PiG import argument");
            return import_pig(Path::new(&path), source, agent);
        }
        Some("--export-handback") => {
            let path = args.next().context("missing Octet transcript filename")?;
            ensure!(args.next().is_none(), "unexpected export argument");
            return export_handback(Path::new(&path));
        }
        _ => {}
    }
    let (hello, turn) = {
        let mut input = io::stdin().lock();
        let hello: Hello = read(&mut input).context("handshake")?;
        ensure!(
            hello.protocol_version == 1 && hello.command == "hello" && valid_id(&hello.request_id),
            "invalid handshake"
        );
        write(&json!({
            "protocol_version": 1, "request_id": hello.request_id, "seq": 1, "type": "hello",
            "data": {"sdk_version": "0.10.10", "features": {
                "streaming": true, "inline_models": true, "persistent_sessions": true,
                "prompt_display_text": true, "polymux_wire": true, "fixture_steer_batch": true, "deferred_tools": true,
                "historical_images": true, "input_images": true, "provider_https": true,
                "provider_headers": true, "provider_http_400": true,
                "provider_shapes": true, "credential_refresh": true, "provider_slots": true, "provider_failures": true,
                "session_commit": true, "stop_on_host_eof": true, "fresh_handback": true, "fresh_context": true, "fresh_callback": true, "abort_pending_tools": true,
                "prompt_commit": PROMPT_WRITER_LOCK, "prompt_writer_lock_v1": PROMPT_WRITER_LOCK,
                "multiplex": true
            }}
        }))?;
        let turn = read::<Value>(&mut input).context("run request")?;
        (hello, turn)
    };
    // A host that names its turns keeps this process for all of them; without a
    // routing id the worker runs one turn and exits.
    if turn.get("turn_id").is_some_and(Value::is_string) {
        return multiplex(turn).await;
    }
    let turn: Turn = serde_json::from_value(turn).context("run request")?;
    ensure!(hello.request_id != turn.request_id, "duplicate request ID");
    let mut events = Events {
        turn: &turn,
        seq: 0,
    };
    if let Err(error) = run(&turn, &mut events).await {
        events.emit(
            "final_result",
            json!({"status": "error", "error": error.to_string()}),
        )?;
    }
    Ok(())
}

/// One worker for many turns: each runs as its own task, and every frame names its turn.
async fn multiplex(first: Value) -> Result<()> {
    let (lines, mut input) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { return };
            if lines.send(line).is_err() {
                return;
            }
        }
    });
    let mut turns = HashMap::new();
    let mut sessions = HashMap::new();
    start_turn(first, &mut turns, &mut sessions);
    while let Some(line) = input.recv().await {
        let Ok(mut frame) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if frame["command"] == "run" {
            start_turn(frame, &mut turns, &mut sessions);
            continue;
        }
        let Some(Value::String(id)) = frame
            .as_object_mut()
            .and_then(|frame| frame.remove("turn_id"))
        else {
            continue;
        };
        if frame["type"] == "abort" {
            // Dropping the turn's future closes its provider stream and its journal, as killing its process did.
            if let Some(turn) = turns.remove(&id) {
                let _ = turn.abort.send(());
            }
        } else if let Some(turn) = turns.get(&id) {
            if let Ok(frame) = serde_json::from_value::<HostFrame>(frame) {
                if !turn.sinks.route(frame) {
                    turns.remove(&id);
                }
            }
        }
        turns.retain(|_, turn| !turn.abort.is_closed());
        sessions.retain(|_, ended: &mut tokio::task::JoinHandle<()>| !ended.is_finished());
    }
    // The host is gone: no turn may keep writing or dialling.
    for (_, turn) in turns {
        let _ = turn.abort.send(());
    }
    Ok(())
}

struct Running {
    sinks: Sinks,
    abort: oneshot::Sender<()>,
}

fn start_turn(
    request: Value,
    turns: &mut HashMap<String, Running>,
    sessions: &mut HashMap<PathBuf, tokio::task::JoinHandle<()>>,
) {
    let Some(id) = request["turn_id"].as_str().map(str::to_owned) else {
        return;
    };
    let wire = Wire(Some(Arc::from(id.as_str())));
    let turn = match serde_json::from_value::<Turn>(request) {
        Ok(turn) => turn,
        Err(_) => {
            let _ = wire.write(&json!({"type": "turn_end", "ok": false}));
            return;
        }
    };
    let (sinks, inbox) = inbox();
    let (abort, aborted) = oneshot::channel::<()>();
    // Turns of one session run one after another, so a stopped turn has let go of
    // its journal before the next one opens it.
    let session = turn.dir.join(&turn.session_id);
    let previous = sessions.remove(&session);
    let ended = tokio::spawn(async move {
        if let Some(previous) = previous {
            let _ = previous.await;
        }
        let task = tokio::spawn(async move {
            let mut events = Events {
                turn: &turn,
                seq: 0,
            };
            let work = async {
                let result = match checked_dir(&turn) {
                    Ok(dir) => {
                        octet_ai::with_malformed_arguments(run_turn(&turn, &mut events, dir, inbox))
                            .await
                    }
                    Err(error) => Err(error),
                };
                match result {
                    Ok(()) => Ok(()),
                    Err(error) => events.emit(
                        "final_result",
                        json!({"status": "error", "error": error.to_string()}),
                    ),
                }
            };
            tokio::select! {
                biased;
                _ = aborted => false,
                result = work => result.is_ok(),
            }
        });
        // A panic ends only this turn; the host reads the end as an unsuccessful exit.
        let ok = task.await.unwrap_or(false);
        let _ = wire.write(&json!({"type": "turn_end", "ok": ok}));
    });
    sessions.insert(session, ended);
    turns.insert(id, Running { sinks, abort });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A malformed call's arguments text, as the stream assembler records it for one turn.
    fn malformed_turn(call: &str, arguments: &str) {
        use octet_ai::{
            CanonicalStreamAssembler, ModelId, Protocol, StopReason, StreamEvent, ToolCallId,
        };
        let mut stream =
            CanonicalStreamAssembler::new(ModelId("m".into()), Protocol::OpenAiChat, None, &[])
                .unwrap();
        stream
            .push(StreamEvent::Started { response_id: None })
            .unwrap();
        stream
            .push(StreamEvent::ToolCallStart {
                async_execution: false,
                index: 0,
                id: ToolCallId(call.into()),
                name: "read".into(),
            })
            .unwrap();
        stream
            .push(StreamEvent::ToolCallArgsDelta {
                index: 0,
                delta: arguments.into(),
            })
            .unwrap();
        stream
            .push(StreamEvent::ToolCallEnd {
                index: 0,
                argument_error: None,
            })
            .unwrap();
        stream.finish(StopReason::ToolUse).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_arguments_stay_with_their_turn() {
        let both = Arc::new(tokio::sync::Barrier::new(2));
        let (first, second) = (both.clone(), both.clone());
        let broken = tokio::spawn(octet_ai::with_malformed_arguments(async move {
            malformed_turn("call_1", "{\"path\": oops");
            first.wait().await;
            first.wait().await;
            octet_ai::take_malformed_arguments("call_1")
        }));
        let clean = tokio::spawn(octet_ai::with_malformed_arguments(async move {
            second.wait().await;
            malformed_turn("call_1", "{\"path\": \"a\"}");
            let seen = octet_ai::take_malformed_arguments("call_1");
            second.wait().await;
            seen
        }));
        assert_eq!(broken.await.unwrap().as_deref(), Some("{\"path\": oops"));
        assert_eq!(clean.await.unwrap(), None);
        assert_eq!(octet_ai::take_malformed_arguments("call_1"), None);
    }

    /// PiG's transcripts as the three wire APIs carry them (recorded from PiG v0.7.0).
    #[test]
    fn copilot_headers_follow_the_last_message_as_pig_does() {
        let user = json!([{"content":"hi","role":"user"}]);
        let responses_user = json!([{"content":[{"text":"hi","type":"input_text"}],"role":"user"}]);
        let anthropic_tool = json!([
            {"content":"hi","role":"user"},
            {"content":[{"id":"call_1","input":{"q":"x"},"name":"lookup","type":"tool_use"}],"role":"assistant"},
            {"content":[{"content":"done","is_error":false,"tool_use_id":"call_1","type":"tool_result"}],"role":"user"}
        ]);
        let chat_tool = json!([
            {"content":"hi","role":"user"},
            {"content":null,"role":"assistant","tool_calls":[{"function":{"arguments":"{}","name":"lookup"},"id":"call_1","type":"function"}]},
            {"content":"done","role":"tool","tool_call_id":"call_1"}
        ]);
        let responses_tool = json!([
            {"content":[{"text":"hi","type":"input_text"}],"role":"user"},
            {"arguments":"{}","call_id":"call_1","name":"lookup","type":"function_call"},
            {"call_id":"call_1","output":"done","type":"function_call_output"}
        ]);
        assert_eq!(copilot_initiator(&json!({"messages": user})), "user");
        assert_eq!(copilot_initiator(&json!({"input": responses_user})), "user");
        assert_eq!(
            copilot_initiator(&json!({"messages": anthropic_tool})),
            "agent"
        );
        assert_eq!(copilot_initiator(&json!({"messages": chat_tool})), "agent");
        assert_eq!(
            copilot_initiator(&json!({"input": responses_tool})),
            "agent"
        );
        assert_eq!(copilot_initiator(&json!({"messages": []})), "user");
        assert!(!copilot_vision(&json!({"messages": chat_tool})));
        for image in [
            json!({"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:"}}]}]}),
            json!({"messages":[{"role":"user","content":[{"type":"tool_result","content":[{"type":"image","source":{}}]}]}]}),
            json!({"input":[{"role":"user","content":[{"type":"input_image","image_url":"data:"}]}]}),
        ] {
            assert!(copilot_vision(&image));
        }
    }

    #[test]
    fn validates_entire_steer_batch_before_filling_run_control() {
        let mut messages = vec![vec!["steer".to_owned()]; STEER_BATCH_LIMIT];
        assert!(validate_steers(&messages).is_ok());
        messages.push(vec!["would wait for a slot".to_owned()]);
        assert!(validate_steers(&messages).is_err());
        messages.pop();
        messages.last_mut().unwrap().push(String::new());
        assert!(validate_steers(&messages).is_err());
    }

    fn turn() -> Value {
        json!({
            "protocol_version": 1, "command": "run", "request_id": "run", "run_id": "run",
            "session_id": "session-1", "dir": "/fixture", "create": true, "resume": false,
            "model": "fixture",
            "base_url": "http://127.0.0.1:1234/v1", "context_window_tokens": 32768,
            "input_parts": ["clock", "message"], "display_text": "message", "system_prompt": "system"
        })
    }

    // A Gemini host is never spoken to over its OpenAI-compatible path, whatever path the URL names.
    #[test]
    fn a_gemini_host_is_served_natively() -> Result<()> {
        for thinking in [None, Some("minimal"), Some("high")] {
            let mut request = turn();
            request["base_url"] = json!("https://generativelanguage.googleapis.com/v1beta/openai");
            request["model"] = json!("gemini-3.8-flash");
            request["api_key"] = json!("key");
            if let Some(level) = thinking {
                request["thinking"] = json!(level);
            }
            let model = serde_json::from_value::<Turn>(request)?.model()?;
            assert_eq!(model.spec.protocol, Protocol::GoogleGenerativeAi);
            assert_eq!(model.endpoint.base_url.as_str(), GEMINI_BASE);
        }
        let other = serde_json::from_value::<Turn>(turn())?.model()?;
        assert_eq!(other.spec.protocol, Protocol::OpenAiChat);
        Ok(())
    }

    #[test]
    fn only_polymux_profile_omits_the_wire_cap() -> Result<()> {
        let request: Turn = serde_json::from_value(turn())?;
        let mut model = request.model()?;
        assert_eq!(
            octet_ai::effective_output_token_cap(&model, Some(4000)),
            None
        );
        std::sync::Arc::make_mut(&mut model.endpoint)
            .runtime
            .openai_chat_profile = OpenAiChatRuntimeProfile::Default;
        assert_eq!(
            octet_ai::effective_output_token_cap(&model, Some(4000)),
            Some(4000)
        );
        Ok(())
    }

    #[test]
    fn refuses_hard_budgets_and_nonfixture_routes() -> Result<()> {
        for name in ["max_output_tokens", "max_cost_microdollars"] {
            let mut request = turn();
            request[name] = json!(1000);
            assert!(serde_json::from_value::<Turn>(request).is_err(), "{name}");
        }
        for (field, value) in [
            ("base_url", json!("http://example.test:1234/v1")),
            ("create", json!(false)),
            ("system_prompt", json!("escape\u{1b}[2J")),
            ("input_parts", json!(["clock", ""])),
        ] {
            let mut request = turn();
            request[field] = value;
            assert!(
                serde_json::from_value::<Turn>(request)?.validate().is_err(),
                "{field}"
            );
        }
        Ok(())
    }

    // A Settings provider on a LAN or tailnet host is plain HTTP, as Go served it; only a foreground turn reaches it.
    #[test]
    fn a_foreground_turn_reaches_a_private_http_provider() -> Result<()> {
        for url in [
            "http://100.64.0.7:8080/v1",
            "http://192.168.1.9/v1",
            "http://llama.local/v1",
            "http://[fd00::2]:1/v1",
        ] {
            let mut request = turn();
            request["base_url"] = json!(url);
            request["stop_on_host_eof"] = json!(true);
            serde_json::from_value::<Turn>(request.clone())?.validate()?;
            serde_json::from_value::<Turn>(request.clone())?.http_client()?;
            request["stop_on_host_eof"] = json!(false);
            assert!(
                serde_json::from_value::<Turn>(request.clone())?
                    .validate()
                    .is_err(),
                "{url} in the background"
            );
            request["stop_on_host_eof"] = json!(true);
            request["base_url"] = json!(format!("{url}?key=x"));
            assert!(serde_json::from_value::<Turn>(request)?.validate().is_err());
        }
        Ok(())
    }

    #[test]
    fn a_foreground_turn_refuses_plain_http_to_a_public_address() -> Result<()> {
        for url in [
            "http://8.8.8.8/v1",
            "http://100.128.0.1/v1",
            "http://172.32.0.1:80/v1",
            "http://[2606:4700::1111]/v1",
        ] {
            let mut request = turn();
            request["base_url"] = json!(url);
            request["stop_on_host_eof"] = json!(true);
            let error = serde_json::from_value::<Turn>(request)?
                .validate()
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("loopback and private-network"),
                "{url}: {error}"
            );
        }
        Ok(())
    }
}
