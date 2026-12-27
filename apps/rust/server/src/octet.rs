use crate::stop::Turns;
use crate::{
    State,
    approval::{self, GateClient},
    auth::Auth,
    client::Clients,
    media,
};
use polymux_store::{
    ChatError, Message, MessageEvent, Part, ReplyContext, Run, Store, ToolActivity, Usage,
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::HashMap,
    error::Error,
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::{Instant, error::Elapsed, timeout_at},
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

mod attachments;
mod chat;
mod chat_prompt;
pub(crate) mod codemode;
mod codemode_turn;

/// Closes the MCP connections the open sessions keep, at server shutdown.
pub(crate) async fn close_connections() {
    codemode_turn::close_all().await;
}

/// Closes the MCP connections of a deleted bot's sessions, or of a deleted group's.
pub(crate) async fn close_deleted(agent: Option<&str>, scope: Option<&str>) {
    codemode_turn::close_where(|a, s| {
        agent.is_some_and(|id| id == a) || scope.is_some_and(|id| id == s)
    })
    .await;
}

/// Go's groupTurn closes the session of a member the group no longer lists, when its next turn starts.
pub(crate) async fn close_removed(scope: &str, members: &[String]) {
    codemode_turn::close_where(|a, s| s == scope && !members.iter().any(|id| id == a)).await;
}

mod coord;
mod coordinate;
mod core;
pub(crate) mod external;
pub(crate) mod fallback;
mod gate;
mod jsonerr;
mod load;
pub(crate) mod manage;
mod memory_ctx;
mod mints;
mod outgoing;
pub(crate) mod output;
pub(crate) mod private;
pub(crate) mod prompt;
mod skills;
mod tool_search;
pub(crate) mod tools;
mod validate;
mod words;
pub(crate) mod worker;
pub(crate) mod worktree;

pub(crate) struct Runtime {
    migration: Option<crate::pig::Staged>,
    worker: PathBuf,
    provider: hyper::Uri,
    model: String,
    api_key: zeroize::Zeroizing<String>,
    headers: HashMap<String, String>,
    /// The signed-in provider this bot is pinned to, resolved again at every request.
    route: Option<crate::model::route::Route>,
    session_header: String,
    context_window: u64,
    /// The reasoning level a custom endpoint is asked for.
    thinking: Option<String>,
    /// Where this bot's requests go when its own model cannot answer.
    chain: Option<crate::model::Chain>,
    provider_diagnostics: bool,
    provider_https: bool,
    /// The request about to go out resumes the turn's submission after a failure.
    resuming: bool,
    provider_ca: Option<String>,
    image_input: bool,
    request: RequestProfile,
    /// The definition a roster turn prompts from.
    definition: Option<polymux_store::StoredDefinition>,
    /// Built for the current roster turn: its prompt and tool schemas.
    turn: Option<TurnProfile>,
    /// The current roster turn's declared tool names, for `tool_search`.
    turn_names: Vec<String>,
    /// The coding agents the delegate tool's text names for this turn, which Go reads only when a session opens.
    turn_installed: Option<Vec<String>>,
    /// The deferred tools this turn's `tool_search` can still load.
    turn_pool: tool_search::Pool,
    /// The parameters of every tool this turn declared, for Go's argument validation.
    turn_schemas: HashMap<String, Value>,
    /// Where the conversation's loaded tools are kept.
    loaded_path: Option<PathBuf>,
    approval: Option<GateClient>,
    sessions: PathBuf,
    pub(crate) ids: i64,
    foreground: bool,
    pub(crate) turns: Arc<Turns>,
    /// Go's `Server.memory`: the durable memory store shared by every actor.
    pub(crate) memory: Arc<std::sync::Mutex<polymux_store::MemoryStore>>,
    /// Go's `admission.snapshot().State`: anything but running adds the update notice.
    pub(crate) admission: Option<tokio::sync::watch::Receiver<crate::maintenance::Phase>>,
    /// Go's `userZone` for this turn: the sending device's zone, else the last used.
    zone: String,
    /// The paired devices a turn's device tools reach, and the pairing store
    /// that names them.
    clients: Clients,
    auth: Option<Auth>,
    /// The device the user sent from, Go's `work.DeviceID`.
    device: String,
    /// Bots a turn's `delete_agent` scheduled, erased once the turn finalises.
    removals: Vec<String>,
    /// Set by a setup change: the bot continues once this turn ends, as Go's `state.reload`.
    reload: bool,
    /// The data directory the turn reads settings and writes attachments under.
    data: PathBuf,
    review_notice: Option<String>,
    /// Set when a hook of this turn failed, as Go's turnState.hookErr: later tool calls are refused.
    hook_failed: bool,
    /// The server's secret and vault stores, for the tools that reference them.
    pub(crate) tools: tools::Access,
    /// Go's bundled skills, written under the data directory for agents to read.
    installed: Vec<skills::Skill>,
    /// The ACP registry, read from its cache when a turn first needs it.
    registry: std::sync::OnceLock<crate::acp::Registry>,
    /// The proxy token and SSH socket a bot's commands run with.
    pub(crate) shell: tools::workspace::ShellEnv,
    /// This turn's checkout of the bot's workspace, where its tools work.
    pub(crate) worktree: Option<PathBuf>,
    /// The MCP connections this turn's session keeps, which the codemode tool calls through.
    connections: Arc<codemode::Connections>,
    /// The connections of an isolated turn, closed when it ends.
    transient: Option<Arc<codemode::Connections>>,
    /// A checkout that opens its session once the session's connections answer.
    pending_open: Option<(String, String, String, PathBuf)>,
    pub(crate) prompt_receipt: Option<PathBuf>,
}

/// One request's resolved route to a signed-in provider.
struct SignedIn {
    max_output_tokens: u64,
    window: u64,
    thinking: Option<String>,
    base_url: String,
    https: bool,
    api_key: zeroize::Zeroizing<String>,
    headers: HashMap<String, String>,
    shape: Value,
}

#[derive(Default, Deserialize)]
struct RequestProfile {
    system_prompt: String,
    tools: Vec<Value>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    fixture_effect: bool,
    #[serde(default)]
    fixture_effect_ledger: bool,
    #[serde(default)]
    fixture_effect_pause: bool,
    #[serde(default)]
    fixture_steering: bool,
    #[serde(default)]
    fixture_reaction: bool,
    fixture_image: Option<String>,
}

struct ReplyBuffer {
    message: Message,
    /// Everything the model wrote this turn, as Go's `st.content`.
    text: String,
    /// The text since the last work tool, as Go's `st.step`.
    step: String,
    pending: String,
    visible: bool,
    last_flush: Option<Instant>,
}

const HELLO_EOF: &str = "Octet host ended before its handshake";
const WRONG_WORKER: &str = "expected the experimental Octet worker";
const IMAGE_INPUT_REQUIRED: &str =
    "The conversation contains an image, but this model is not configured for image input.";
const EFFECT_TOOL: &str = "side_effect";
const GUEST_TOOLS: &str = "No tools are available when answering a guest.";
const REACTION_TOOL: &str = "react_to_message";
/// The tool names a `tool_search` result lists.
fn loaded_names(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.strip_prefix("- "))
        .filter_map(|line| line.split_once(": "))
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// The tools a conversation's searches have loaded, in the order they were loaded.
fn read_loaded(path: &Path) -> Vec<String> {
    fs::read(path)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

fn write_loaded(path: &Path, loaded: &[String]) -> Result<()> {
    Ok(fs::write(path, serde_json::to_vec(loaded)?)?)
}

/// Marks the tools Go defers as deferred unless the conversation loaded them, and moves the
/// loaded ones to the end of the list in the order they were loaded.
fn defer_tools(tools: Vec<Value>, loaded: &[String]) -> (Vec<Value>, Vec<Value>) {
    let mut kept = Vec::new();
    let mut deferred = Vec::new();
    let mut late = Vec::new();
    for mut tool in tools {
        let name = tool["name"].as_str().unwrap_or_default().to_owned();
        if !tool_search::DEFERRED.contains(&name.as_str()) {
            kept.push(tool);
        } else if loaded.contains(&name) {
            late.push(tool);
        } else {
            deferred.push(tool.clone());
            tool["deferred"] = json!(true);
            kept.push(tool);
        }
    }
    late.sort_by_key(|tool| loaded.iter().position(|name| tool["name"] == *name));
    kept.extend(late);
    (kept, deferred)
}

/// The order Go registers a turn's own tools in: the tools it lists, then the file and shell
/// tools. A tool left out of its list stays where it was added (the device tools).
const GO_HEAD: &[&str] = &[
    "set_status",
    "organize_chats",
    "message_agent",
    "handoff_agent",
    "create_group_chat",
    "manage_routines",
    "manage_triggers",
    "create_agent",
    "update_agent",
    "delete_agent",
    "update_group_chat",
    "send_to_user",
    "ask_user",
    "react_to_message",
    "task",
    "select_model",
    "manage_integrations",
    "install_plugin",
    "create_task",
    "track_work",
    "manage_tasks",
    "recall_history",
    "read_task",
    "update_task",
    "save_memory",
    "recall_memory",
    "forget_memory",
    "manage_projects",
    "finish_review",
    "show_html",
    "attach_file",
    "generate_image",
    "generate_video",
    "http_request",
    "request_secret",
    "list_secrets",
    "forget_secret",
    "write_secret",
    "vault_list",
    "vault_manage",
    "vault_import",
    "vault_reveal",
    "vault_request",
    "vault_write",
    "vault_fill",
    "vault_passkey",
    // The tools of the session's MCP connections come next, then the device and directory tools.
    "codemode",
];
const MCP_UNKNOWN: &str = "MCP connection not found";
const INTERRUPTED_PROVIDER: &str = "the agent did not answer (interrupted): The host stopped while the model was answering, on attempt 1";
const SESSION_COMMIT_UNSUPPORTED: &str =
    "foreground Octet worker does not support durable session creation";
const HOST_EOF_UNSUPPORTED: &str = "foreground Octet worker cannot stop when the host exits";
const STEER_NOTE: &str = "The user sent this while you were working. Answer it now with send_to_user, in a line or two, then carry on from where you left off and finish the work, unless this message changes or stops it.";

#[derive(Deserialize)]
struct ToolCall<'a> {
    call_id: String,
    name: String,
    #[serde(borrow)]
    args: &'a RawValue,
    /// The text of a call whose arguments were not a JSON object, which the worker could not parse.
    #[serde(default)]
    arguments_text: Option<String>,
}

impl ToolCall<'_> {
    fn allowed(&self, enabled: bool) -> bool {
        enabled
            && self.name == EFFECT_TOOL
            && self.call_id == "scripted-call"
            && serde_json::from_str::<serde_json::Map<String, Value>>(self.args.get())
                .is_ok_and(|args| args.is_empty())
    }
}

/// The prompt and tool schemas one roster turn sends.
#[derive(Clone)]
struct TurnProfile {
    prompt: String,
    tools: Vec<Value>,
    /// The tool names the turn declared, for `tool_search`.
    names: Vec<String>,
}

#[derive(Clone)]
struct TurnInput {
    path: PathBuf,
    create: bool,
    isolated: bool,
    parts: Option<Vec<String>>,
    /// Images from the message's attachments, sent when the model can see them.
    images: Vec<Value>,
    /// Go's `WithFresh`: the model-only text the worker asks for before every request,
    /// rebuilt then and never stored.
    fresh: Option<Fresh>,
}

/// What the host needs to rebuild a turn's model-only text for each request.
#[derive(Clone)]
struct Fresh {
    query: String,
    voiced: bool,
}

/// Go's one `Server.memory` per profile: every turn reads and writes the same
/// store, so its owner databases open once rather than once per turn.
pub(crate) fn shared_memory(root: &Path) -> Arc<std::sync::Mutex<polymux_store::MemoryStore>> {
    type Stores = std::sync::Mutex<HashMap<PathBuf, Arc<std::sync::Mutex<polymux_store::MemoryStore>>>>;
    static STORES: std::sync::OnceLock<Stores> = std::sync::OnceLock::new();
    let root = match (root.parent().map(crate::sys::canonicalize), root.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => root.to_owned(),
    };
    STORES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(root.clone())
        .or_insert_with(|| Arc::new(std::sync::Mutex::new(polymux_store::MemoryStore::open(root))))
        .clone()
}

/// A worker turn a Stop can reach from the moment it begins, forgotten when it ends.
struct Ended {
    turns: Arc<Turns>,
    token: u64,
    input: Arc<std::sync::OnceLock<worker::Input>>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

impl Ended {
    fn track(turns: &Arc<Turns>, thread: &str, agent: &str, run: Option<&str>) -> Self {
        let input = Arc::new(std::sync::OnceLock::<worker::Input>::new());
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (bound, flag) = (input.clone(), stopped.clone());
        let token = turns.began_run(
            thread,
            agent,
            run,
            Arc::new(move || {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(input) = bound.get() {
                    input.abort();
                }
            }),
        );
        Self {
            turns: turns.clone(),
            token,
            input,
            stopped,
        }
    }

    /// The turn is on the worker now; a Stop that came first ends it at once.
    fn bind(&self, input: &worker::Input) {
        let _ = self.input.set(input.clone());
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            input.abort();
        }
    }
}

impl Drop for Ended {
    fn drop(&mut self) {
        self.turns.ended_run(self.token);
    }
}

impl Runtime {
    pub(crate) async fn check_worker(worker: &Path, data: &Path) -> Result<()> {
        let mut child = Command::new(worker)
            .current_dir(data)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut input = child.stdin.take().ok_or(HELLO_EOF)?;
        let mut output = BufReader::new(child.stdout.take().ok_or(HELLO_EOF)?).lines();
        let deadline = Instant::now() + Duration::from_secs(5);
        timeout_at(
            deadline,
            send(
                &mut input,
                json!({"protocol_version":1,"request_id":"hello","command":"hello"}),
            ),
        )
        .await??;
        let line = timeout_at(deadline, output.next_line()).await??;
        let hello = frame(
            serde_json::from_str(&wire(Some(line.ok_or(HELLO_EOF)?))?)?,
            "hello",
            1,
        )?;
        drop(input);
        timeout_at(deadline, child.wait()).await??;
        if hello.kind != "hello"
            || hello.data["sdk_version"] != "0.10.10"
            || [
                "streaming",
                "polymux_wire",
                "session_commit",
                "stop_on_host_eof",
                "fresh_handback",
                "provider_headers",
                "provider_https",
            ]
            .iter()
            .any(|name| hello.data["features"][*name] != true)
        {
            return Err(WRONG_WORKER.into());
        }
        Ok(())
    }

    pub(crate) fn new(db: &Path, mut args: impl Iterator<Item = OsString>) -> Result<Self> {
        let worker = args.next().ok_or("expected Octet worker")?;
        let provider: hyper::Uri = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .ok_or("expected provider URL")?
            .parse()?;
        if provider.scheme_str() != Some("http")
            || provider.host() != Some("127.0.0.1")
            || provider.port_u16().is_none()
            || provider
                .authority()
                .is_some_and(|host| host.as_str().contains('@'))
        {
            return Err("Octet fixture provider must be literal loopback HTTP".into());
        }
        let model = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .ok_or("expected model")?;
        let request = args
            .next()
            .map(|file| -> Result<RequestProfile> { Ok(serde_json::from_slice(&fs::read(file)?)?) })
            .transpose()?
            .unwrap_or_default();
        Self::build(db, worker, provider, model, request)
    }

    fn build(
        db: &Path,
        worker: OsString,
        provider: hyper::Uri,
        model: String,
        request: RequestProfile,
    ) -> Result<Self> {
        let worker = crate::sys::canonicalize(worker)?;
        if request.fixture_effect_ledger && !request.fixture_effect
            || request.fixture_effect_pause && !request.fixture_effect_ledger
        {
            return Err("effect pause requires the enabled fixture effect ledger".into());
        }
        if request.fixture_steering && !request.fixture_effect {
            return Err("fixture steering requires the scripted effect tool".into());
        }
        if request.fixture_reaction
            && (request.fixture_effect
                || request.tools.len() != 1
                || request.tools[0]["name"] != REACTION_TOOL)
        {
            return Err("reaction fixture must declare only react_to_message".into());
        }
        let approval = request
            .fixture_image
            .as_deref()
            .map(GateClient::new)
            .transpose()?;
        if approval.is_some()
            && (request.fixture_effect
                || request.fixture_reaction
                || request.tools.len() != 1
                || request.tools[0]["name"] != approval::TOOL)
        {
            return Err("image fixture must declare only generate_image".into());
        }
        Ok(Self {
            migration: None,
            worker,
            provider,
            model,
            api_key: zeroize::Zeroizing::new("test-key".into()),
            headers: HashMap::new(),
            route: None,
            session_header: String::new(),
            context_window: 131072,
            thinking: None,
            chain: None,
            provider_diagnostics: false,
            provider_https: false,
            resuming: false,
            provider_ca: None,
            image_input: false,
            request,
            definition: None,
            turn: None,
            turn_names: Vec::new(),
            turn_installed: None,
            turn_pool: tool_search::Pool::default(),
            turn_schemas: HashMap::new(),
            loaded_path: None,
            approval,
            sessions: crate::sys::canonicalize(db)?
                .parent()
                .ok_or("expected fixture database directory")?
                .join("octet"),
            ids: 0,
            foreground: false,
            turns: Arc::new(Turns::default()),
            memory: shared_memory(
                &crate::sys::canonicalize(db)?
                    .parent()
                    .ok_or("expected fixture database directory")?
                    .join("memory"),
            ),
            admission: None,
            zone: String::new(),
            clients: Clients::default(),
            auth: None,
            device: String::new(),
            removals: Vec::new(),
            reload: false,
            data: crate::sys::canonicalize(db)?
                .parent()
                .ok_or("expected fixture database directory")?
                .to_owned(),
            review_notice: None,
            hook_failed: false,
            tools: tools::Access::default(),
            installed: Vec::new(),
            registry: std::sync::OnceLock::new(),
            shell: tools::workspace::ShellEnv::default(),
            worktree: None,
            connections: codemode::Connections::none(),
            transient: None,
            pending_open: None,
            prompt_receipt: None,
        })
    }

    pub(crate) fn for_serve(
        db: &Path,
        worker: OsString,
        config: crate::model::Model,
        definition: &polymux_store::StoredDefinition,
    ) -> Result<Self> {
        let mut runtime = Self::build(
            db,
            worker,
            "http://127.0.0.1:1".parse()?,
            String::new(),
            RequestProfile::default(),
        )?;
        let allow_keyless = config.chain.as_ref().is_some_and(|chain| chain.allow_keyless);
        runtime.retarget(config, allow_keyless)?;
        runtime.foreground = true;
        runtime.definition = Some(definition.clone());
        if let Some(data) = crate::sys::canonicalize(db)?.parent() {
            runtime.memory = shared_memory(&data.join("memory"));
            runtime.installed = skills::install(&data.join("skills"));
        }
        Ok(runtime)
    }

    /// Points the runtime at one model: a signed-in provider, whose endpoint and credential come from the sign-in at
    /// each request, or a custom endpoint.
    fn retarget(&mut self, mut config: crate::model::Model, allow_keyless: bool) -> Result<()> {
        self.chain = config.chain.take();
        self.thinking = config.thinking.take();
        self.route = None;
        self.provider_https = false;
        self.provider_ca = None;
        self.provider_diagnostics = false;
        if let Some(route) = config.route.take() {
            self.route = Some(route);
            self.model = config.model;
            self.headers = config.headers;
            self.session_header = config.session_header;
            self.image_input = config.image_input;
            // No window in settings: the catalogue's, as in Go.
            self.context_window = config.context_window;
            return Ok(());
        }
        let provider: hyper::Uri = config.url.parse().map_err(|_| "invalid provider URL")?;
        // Check the worker's URL grammar before opening the configured key.
        let worker_url =
            url::Url::parse(&provider.to_string()).map_err(|_| "invalid provider URL")?;
        let has_host = provider.authority().is_some_and(|authority| {
            !authority.host().is_empty() && !authority.as_str().contains('@')
        }) && worker_url.host().is_some();
        let https = config.configured_https && provider.scheme_str() == Some("https");
        let http = provider.scheme_str() == Some("http");
        let local = http && provider.host() == Some("127.0.0.1") && worker_url.port().is_some();
        // A Settings provider may use plain HTTP, but only on loopback or a private network.
        if http && !local && config.registry() {
            if let Some(host) = worker_url.host_str() {
                crate::plain::check(host)?;
            }
        }
        if !has_host
            || !(https || local || http && config.registry())
            || provider.query().is_some()
            || config.url.contains('#')
        {
            return Err(
                "serve provider requires a model.json HTTPS URL or literal loopback HTTP".into(),
            );
        }
        if https
            && (config
                .headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("host"))
                || config.session_header.eq_ignore_ascii_case("host"))
        {
            return Err("HTTPS provider cannot override the Host header".into());
        }
        let ca = config.provider_ca()?;
        let key = config.key(allow_keyless)?;
        self.provider = provider;
        self.model = config.model;
        self.api_key = key;
        self.headers = config.headers;
        self.session_header = config.session_header;
        self.provider_diagnostics = !https && config.provider_diagnostics;
        self.provider_https = https;
        self.provider_ca = ca;
        self.image_input = config.image_input;
        self.context_window = if config.context_window > 0 {
            config.context_window
        } else {
            131072
        };
        Ok(())
    }

    /// A task thread's turns run as a worker, as Go marks them, whatever started them.
    fn group_trigger(&self, state: &State, thread: &str, trigger: &str) -> String {
        if state.lock().unwrap().is_task(thread).unwrap_or(false) {
            "task".to_owned()
        } else {
            trigger.to_owned()
        }
    }

    /// Builds the prompt and tool schemas one roster turn sends, or the
    /// fixture's request profile when the runtime has no definition.
    fn turn_profile(
        &self,
        scope: Option<&str>,
        isolated_scope: Option<&str>,
        intro: bool,
        automatic: bool,
        review: bool,
        trigger: &str,
    ) -> Result<TurnProfile> {
        let Some(definition) = &self.definition else {
            return Ok(TurnProfile {
                prompt: self.request.system_prompt.clone(),
                tools: self.request.tools.clone(),
                names: self
                    .request
                    .tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                    .collect(),
            });
        };
        let child = trigger == "child";
        // A child or a task, including a task thread's turns, is a delegated worker.
        let worker = matches!(trigger, "child" | "task");
        let group = scope.is_some();
        let direct = !group;
        let has_models = self.has_models();
        // A guest turn runs with no tools, so it can't act or ask for approval.
        let names: Vec<&str> = if trigger == "guest" {
            Vec::new()
        } else if intro {
            vec![chat::ASK]
        } else if review {
            vec!["finish_review"]
        } else {
            // Go's turnTools gives a child none of the chat, work, memory, routine and delegation tools.
            let mut names: Vec<&str> = Vec::new();
            if !child {
                names.extend([chat::STATUS, chat::SEND, chat::ASK, chat::REACT]);
                names.push(manage::schema::UPDATE_AGENT);
                // Choosing a model only means something once a provider offers models.
                if has_models {
                    names.push(manage::schema::SELECT_MODEL);
                }
                names.extend([
                    "track_work",
                    "recall_history",
                    "save_memory",
                    "recall_memory",
                    "forget_memory",
                    "manage_routines",
                ]);
            }
            // Go defers these behind tool_search; they are declared so a search can load them.
            names.push(manage::schema::ORGANIZE_CHATS);
            if !child {
                names.extend([
                    manage::schema::CREATE_GROUP_CHAT,
                    manage::schema::CREATE_AGENT,
                    manage::schema::DELETE_AGENT,
                    manage::schema::UPDATE_GROUP_CHAT,
                ]);
                names.push("manage_projects");
                names.push("manage_triggers");
                names.push(coordinate::MESSAGE);
                names.push(coordinate::HANDOFF);
                names.push(coordinate::MANAGE_TASKS);
                names.push(coordinate::READ_TASK);
                names.push(coordinate::UPDATE_TASK);
            }
            if !child && direct {
                names.push(manage::schema::MANAGE_INTEGRATIONS);
                names.push(manage::schema::INSTALL_PLUGIN);
                names.push(coordinate::CREATE_TASK);
            }
            if !child {
                names.push(coordinate::TASK);
            }
            // Cards and attachments work in every turn, as Go's turnTools adds them.
            names.push(manage::schema::SHOW_HTML);
            names.push(manage::schema::ATTACH_FILE);
            // Go defers the two generation tools behind tool_search.
            names.push(manage::schema::GENERATE_IMAGE);
            names.push(manage::schema::GENERATE_VIDEO);
            // Saved secrets and outbound API requests work in every chat, in
            // Go's turnTools order: http_request before request_secret.
            names.push(tools::HTTP_REQUEST);
            names.push(tools::REQUEST_SECRET);
            // The session's MCP tools fold into one script tool, as Go wraps them.
            if self.connections.offered() {
                names.push(codemode::TOOL);
            }
            // Device tools appear only once a device allows them, so they cost
            // nothing otherwise.
            names.extend(tools::device::allowed(&self.clients));
            // Directory tools sit with the other host tools in Go, ahead of the file and shell tools.
            for tool in definition.tools.iter() {
                if matches!(tool.as_str(), "find" | "ls") && !names.contains(&tool.as_str()) {
                    names.push(if tool == "find" { "find" } else { "ls" });
                }
            }
            // Rarely used tools stay discoverable by name through tool_search.
            names.push(tool_search::TOOL);
            // Go defers the vault tools behind tool_search. Octet cannot load a tool mid-turn,
            // so, like projects and triggers, they are declared directly and the search lists them.
            names.extend(tools::VAULT_TOOLS);
            names.extend(tools::DEFERRED_SECRETS);
            // Without file access, skills load through read_skill rather than the prompt.
            if !self.can_read(&definition) {
                names.push(skills::READ_SKILL);
            }
            // The configured file and shell tools, which Go declares last.
            for tool in definition.tools.iter() {
                if let Some(name) = tools::workspace::HANDLED
                    .into_iter()
                    .find(|name| *name == tool && !matches!(*name, "find" | "ls"))
                {
                    names.push(name);
                }
            }
            names.sort_by_key(|name| {
                GO_HEAD
                    .iter()
                    .position(|head| head == name)
                    .unwrap_or(GO_HEAD.len())
            });
            names
        };
        let mut names = names;
        names.sort_by_key(|name| go_tool_rank(name));
        let prompt = chat_prompt::build(&chat_prompt::Prompt {
            agent: chat_prompt::Agent {
                id: &definition.agent.id(),
                name: definition.agent.name(),
                role: definition.agent.role(),
                prompt: &definition.prompt,
            },
            // Go's prompt never sees the tools it defers behind tool_search.
            tools: &names
                .iter()
                .copied()
                .filter(|name| !tool_search::DEFERRED.contains(name))
                .collect::<Vec<_>>(),
            scope: scope.or(isolated_scope),
            intro,
            automatic,
            worker,
            installed: &self.installed,
            configured: &definition.skills,
            can_read: self.can_read(definition),
            mcp_down: !intro && self.connections.degraded(),
        })?;
        let mut schemas = tools::chat_schemas(&names);
        schemas.extend(core::declared(&names));
        let installed = self
            .turn_installed
            .clone()
            .unwrap_or_else(|| self.installed());
        schemas.extend(coordinate::schemas(&names, group, false, &installed));
        schemas.extend(manage::declared(&names));
        schemas.extend(tools::schemas(&names));
        schemas.extend(tools::device::schemas(&names));
        schemas.extend(tools::workspace::schemas(&names));
        if names.contains(&codemode::TOOL) {
            schemas.push(codemode::schema(&self.connections));
        }
        if names.contains(&skills::READ_SKILL) {
            schemas.push(skills::schema());
        }
        if names.contains(&tool_search::TOOL) {
            schemas.push(tool_search::schema());
        }
        // Go declares its tools in the order it registers them, which is the order of the names.
        schemas.sort_by_key(|schema| {
            names
                .iter()
                .position(|name| schema["name"] == *name)
                .unwrap_or(usize::MAX)
        });
        if !has_models {
            // Go offers a model only once a provider has some.
            for schema in &mut schemas {
                if schema["name"] == manage::schema::CREATE_AGENT {
                    if let Some(properties) = schema["parameters"]["properties"].as_object_mut() {
                        properties.remove("model");
                        properties.remove("provider");
                    }
                }
            }
        }
        if review {
            schemas = vec![review_tool_schema()];
        }
        if self.prompt_receipt.is_some() {
            // The prompt-checkpoint fixture requires a tool-free turn, and the
            // worker refuses to checkpoint a request that declares tools.
            schemas.clear();
        }
        let names = if review {
            vec!["finish_review".to_owned()]
        } else if intro {
            vec![chat::ASK.to_owned()]
        } else {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        Ok(TurnProfile {
            prompt,
            tools: schemas,
            names,
        })
    }

    /// Go's `canRead`: the definition offers the file `read` tool.
    fn can_read(&self, definition: &polymux_store::StoredDefinition) -> bool {
        definition.tools.iter().any(|tool| tool == "read")
    }

    pub(crate) async fn check_session(
        &mut self,
        store: &polymux_store::Store,
        thread: &str,
        import_pig: bool,
    ) -> Result<()> {
        match store.session(thread) {
            Ok(saved) => {
                if let Some(path) = saved.strip_prefix("octet-pending:") {
                    // No worker may prompt while this marker is present. Abandon
                    // only the pointer, not a file the old worker might still own.
                    store.forget_pending_octet(thread, path)?;
                    return Ok(());
                }
                if import_pig && saved.starts_with("durable:") {
                    if !store.check_maintenance_seal()? {
                        return Err("cannot import a PiG transcript with unfinished work".into());
                    }
                    return self.stage_pig(saved, thread).await;
                }
                self.saved_path(&saved)?;
                Ok(())
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    pub(crate) async fn stage_direct_import(
        &mut self,
        store: &Store,
        source: String,
        thread: &str,
    ) -> Result<()> {
        if !store.direct_import_ready(thread)? {
            return Err("cannot import a PiG transcript with unfinished work in its chat".into());
        }
        self.stage_pig(source, thread).await
    }

    async fn stage_pig(&mut self, source: String, thread: &str) -> Result<()> {
        self.migration = Some(
            crate::pig::Staged::open(
                &self.worker,
                &self.sessions,
                source,
                thread,
                self.image_input,
            )
            .await?,
        );
        Ok(())
    }

    pub(crate) fn publish_migration(
        &mut self,
        store: &polymux_store::Store,
        thread: &str,
    ) -> rusqlite::Result<()> {
        if let Some(mut staged) = self.migration.take() {
            if let Some((id, session)) = staged.origin() {
                mints::adopt(&self.data, &session, id);
            }
            staged.commit(store, thread)?;
        }
        Ok(())
    }

    pub(crate) fn approval(&self) -> Option<GateClient> {
        self.approval.clone()
    }

    pub(crate) async fn execute(
        &mut self,
        state: State,
        thread: &str,
        job: &str,
        clients: &Clients,
        auth: Option<&Auth>,
    ) -> Result<()> {
        self.clients = clients.clone();
        self.auth = auth.cloned();
        let (
            mut run,
            input,
            reply,
            intro,
            review,
            isolated,
            trigger,
            trigger_seq,
            delegated,
            checkout_scope,
        ) = {
            let mut store = state.lock().unwrap();
            let work = store.work(job)?;
            let start = std::time::Instant::now();
            self.zone = clients.zone(&work.device_id, work.trigger == "message");
            self.device.clone_from(&work.device_id);
            let _ = (start, &work);
            let id = store.new_run(job, thread, thread, &work.trigger)?.id;
            let mut run = store.run(&id)?;
            let intro = self.foreground && Store::is_direct_intro(&work, thread, job);
            // A child task, peer delivery, follow-up or durable task runs its own
            // isolated or automatic turn in exactly one agent's chat.
            let isolated_work = matches!(
                work.trigger.as_str(),
                "child" | "task" | "routine" | "review" | "event" | "assigned" | "guest"
            );
            let peer_work = matches!(work.trigger.as_str(), "peer" | "follow_up");
            let supported = work.trigger == "message" || intro || isolated_work || peer_work;
            if run.job_id != job
                || run.trigger != work.trigger
                || !supported
                || run.conversation_id != thread
                || run.agent_id != thread
                || run.task_id.is_some() && work.task_id.is_empty()
                || work.message.id != job
                || work.message.thread_id != thread
            {
                return Err("Octet supports only queued or resumed direct text work".into());
            }
            if self.foreground
                && matches!(
                    run.status.as_str(),
                    "completed" | "failed" | "cancelled" | "interrupted"
                )
            {
                // Recovery can settle a run whose job was already requeued.
                store.finish_job(job)?;
                return Ok(());
            }
            if !matches!(run.status.as_str(), "queued" | "resuming") {
                return Err("Octet supports only queued or resumed direct text work".into());
            }
            let review = work.trigger == "review";
            let isolated = matches!(
                work.trigger.as_str(),
                "routine" | "review" | "event" | "child" | "task" | "assigned" | "guest"
            );
            if work.trigger == "task" {
                // A due continuation takes ownership of its durable task.
                store.start_task(&work)?;
            }

            run.routine_id.clone_from(&work.routine_id);
            let cancelled = if work.trigger == "routine" {
                let rid = work
                    .routine_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .ok_or("missing routine ID")?;
                match store.routine_status(thread, rid)? {
                    None => return Err("routine not found".into()),
                    Some(status) if matches!(status.as_str(), "cancelled" | "paused") => true,
                    Some(_) => false,
                }
            } else if review {
                !store.proactivity_enabled(thread)?
            } else {
                false
            };
            if cancelled {
                run.status = "cancelled".to_owned();
                run.summary = "Reply stopped".to_owned();
                run.error = Some(ChatError {
                    code: "stopped".to_owned(),
                    message: "Reply stopped.".to_owned(),
                    detail: "context canceled".to_owned(),
                });
                run.activity.clear();
                run.finished_at = Some(store.timestamp()?);
                if review {
                    let mut empty = Message {
                        id: format!("reply:{}", run.id),
                        thread_id: thread.to_owned(),
                        role: "assistant".to_owned(),
                        parts: Some(Vec::new()),
                        status: "error".to_owned(),
                        created_at: store.timestamp()?,
                        agent_id: Some(thread.to_owned()),
                        run_id: Some(run.id.clone()),
                        ..Default::default()
                    };
                    store.finalize_review(&mut empty, &mut run)?;
                } else {
                    let reply_id = format!("reply:{}", run.id);
                    run.message_id = Some(reply_id.clone());
                    let mut reply = Message {
                        id: reply_id,
                        thread_id: thread.to_owned(),
                        role: "assistant".to_owned(),
                        parts: Some(Vec::new()),
                        status: "streaming".to_owned(),
                        created_at: store.timestamp()?,
                        agent_id: Some(thread.to_owned()),
                        run_id: Some(run.id.clone()),
                        ..Default::default()
                    };
                    reply =
                        store.append_message(reply_event("message.start", &reply, None), reply)?;
                    reply.status = "error".to_owned();
                    reply.error = Some(ChatError {
                        code: "stopped".to_owned(),
                        message: "Reply stopped.".to_owned(),
                        ..Default::default()
                    });
                    let event = MessageEvent {
                        error: run.error.clone(),
                        ..reply_event("message.error", &reply, None)
                    };
                    store.finalize_turn(event, reply, &mut run)?;
                }
                store.finish_job(job)?;
                return Ok(());
            }
            let input = self.turn_input(&store, &work, &run, clients, auth, isolated)?;
            // The turn's opening writes commit as one: a crash before it leaves the run queued, as if not started.
            let mut store = store.group()?;
            let reply_id = format!("reply:{}", run.id);
            run.status = "running".to_owned();
            run.activity = "preparing".to_owned();
            run.summary = "Preparing reply".to_owned();
            run.started_at = Some(store.timestamp()?);
            run.finished_at = None;
            run.source_message_id = (work.trigger == "message").then(|| job.to_owned());
            if !review {
                run.message_id = Some(reply_id.clone());
            }
            store.run_event(&mut run, "run.update")?;
            store.presence(thread, true)?;
            let mut reply = Message {
                id: reply_id,
                thread_id: thread.to_owned(),
                role: "assistant".to_owned(),
                parts: Some(Vec::new()),
                status: "streaming".to_owned(),
                created_at: store.timestamp()?,
                agent_id: Some(thread.to_owned()),
                run_id: Some(run.id.clone()),
                reply_to_id: run.source_message_id.clone(),
                ..Default::default()
            };
            if !review {
                reply = store.append_message(reply_event("message.start", &reply, None), reply)?;
            }
            if !isolated && input.parts.is_some() {
                let kind = if self.foreground && input.create {
                    "octet-pending"
                } else {
                    "octet"
                };
                store.save_session(thread, &format!("{kind}:{}", input.path.display()))?;
            }
            run.activity = "generating".to_owned();
            run.summary = "Composing reply".to_owned();
            store.run_event(&mut run, "run.update")?;
            // A child delegated to an external agent runs on that agent instead
            // of the model, like Go's `openACP`.
            // Go sends the agent the turn's own input: the peer roster and the
            // child's framing, then the task and its attachments.
            let delegated = match &work.external {
                Some(external) => {
                    let mut prompt = vec![json!({
                        "type": "text",
                        "text": store.peer_context(&work)?,
                    })];
                    prompt.extend(external::prompt(&work.message));
                    Some(external::Delegated {
                        external: external.clone(),
                        prompt,
                    })
                }
                None => None,
            };
            // Go's `WorkspaceThread`: the checkout a turn works in is named for
            // the conversation, or for the child an isolated turn is.
            let scope = if !isolated {
                thread.to_owned()
            } else if work.trigger == "child" {
                format!("child-{}", core::sha256_hex(&run.id))
            } else if matches!(
                work.trigger.as_str(),
                "routine" | "review" | "event" | "task" | "guest"
            ) {
                run.conversation_id.clone()
            } else {
                // Go runs an assigned task in the bot's own chat checkout.
                thread.to_owned()
            };
            store.commit()?;
            (
                run,
                input,
                reply,
                intro,
                review,
                isolated,
                work.message.id,
                work.message.seq,
                delegated,
                scope,
            )
        };

        struct TempSession(Option<PathBuf>);
        impl Drop for TempSession {
            fn drop(&mut self) {
                if let Some(path) = &self.0 {
                    let _ = fs::remove_file(path);
                }
            }
        }
        // A guest's session lasts as long as its handle stays linked.
        let _temp = TempSession((isolated && run.trigger != "guest").then(|| input.path.clone()));

        let prev_timeout = self.request.timeout_ms;
        self.review_notice = None;
        self.hook_failed = false;
        if review {
            self.request.timeout_ms = Some(120_000);
        }
        // Go marks a turn automatic only when it runs isolated; a follow-up
        // runs in the chat's own session and keeps the direct-chat prompt.
        let automatic = matches!(
            run.trigger.as_str(),
            "routine" | "review" | "event" | "follow_up" | "task" | "guest"
        );
        // Go's `voiced`: a direct message turn speaks only through send_to_user.
        let voiced = !isolated && run.trigger != "created";
        let mut chat_state = chat::State::direct(intro, &trigger);
        chat_state.trigger_seq = trigger_seq;
        // Go scopes an automatic turn to its conversation, which drops the
        // direct-chat voice guides from the prompt.
        let scope = automatic.then(|| run.conversation_id.as_str());
        let child_scope = (run.trigger == "child").then(|| checkout_scope.clone());
        self.decide_installed(&state, &checkout_scope, intro, isolated);
        let profile = self.turn_profile(
            scope,
            child_scope.as_deref(),
            intro,
            automatic,
            review,
            &run.trigger,
        )?;
        self.turn_names = profile.names.clone();
        self.turn = Some(profile);

        let mut buffer = ReplyBuffer {
            message: reply,
            text: String::new(),
            step: String::new(),
            pending: String::new(),
            visible: false,
            last_flush: None,
        };
        if input.create {
            self.ids += 1;
        }
        let mut coord = coord::State::default();
        let mut receipt = None;
        let prepared = match self
            .prepare_worktree(
                &state,
                thread,
                &checkout_scope,
                thread,
                &run.id,
                intro,
                isolated,
            )
            .await
        {
            Ok(()) => {
                self.prepare_connections(
                    &state,
                    thread,
                    &checkout_scope,
                    thread,
                    thread,
                    &run.id,
                    intro,
                    isolated,
                    review,
                )
                .await
            }
            Err(error) => Err(error),
        };
        if prepared.is_ok() {
            // The connections decide whether the turn offers the script tool.
            let profile = match self.turn_profile(
                scope,
                child_scope.as_deref(),
                intro,
                automatic,
                review,
                &run.trigger,
            ) {
                Ok(profile) => profile,
                Err(error) => {
                    self.release_transient().await;
                    return Err(error);
                }
            };
            self.turn_names = profile.names.clone();
            self.turn = Some(profile);
        }
        let result = if let Err(error) = prepared {
            Err(error)
        } else if let Some(delegated) = &delegated {
            self.acp_turn(
                &state,
                thread,
                &mut run,
                &mut buffer,
                &mut chat_state,
                delegated,
            )
            .await
        } else if self.foreground && input.parts.is_none() {
            // Foreground serve supports only text. Go's durable provider records the
            // interrupted attempt and does not reissue an in-flight model request.
            Err(INTERRUPTED_PROVIDER.into())
        } else {
            self.run_chain(
                &state,
                &input,
                &mut run,
                &mut buffer,
                &mut chat_state,
                &mut coord,
                &mut receipt,
            )
            .await
        };
        self.request.timeout_ms = prev_timeout;
        self.release_transient().await;
        if !review {
            buffer.flush(&state)?;
        }
        let mut reply = buffer.message;
        if review {
            match result {
                Ok(_) => {
                    reply.parts = Some(
                        self.review_notice
                            .take()
                            .filter(|t| !t.is_empty())
                            .map(|t| vec![text_part(t)])
                            .unwrap_or_default(),
                    );
                    reply.status = "done".to_owned();
                    run.status = "completed".to_owned();
                    run.summary = "Reply complete".to_owned();
                    run.outcome = Some("reply".to_owned());
                }
                Err(error) => {
                    let (code, description, detail) = failure(error.as_ref());
                    reply.status = "error".to_owned();
                    reply.error = Some(ChatError {
                        code: code.to_owned(),
                        message: description.to_owned(),
                        ..Default::default()
                    });
                    run.status = failed_status(code).to_owned();
                    run.summary = failed_summary(code).to_owned();
                    run.error = Some(ChatError {
                        code: code.to_owned(),
                        message: description.to_owned(),
                        detail: detail.into_owned(),
                    });
                }
            }
            let mut store = state.lock().unwrap();
            let mut store = store.group()?;
            run.activity.clear();
            run.finished_at = Some(store.timestamp()?);
            run.tool_id = None;
            store.finalize_review(&mut reply, &mut run)?;
            store.presence(thread, false)?;
            store.finish_job(job)?;
            store.commit()?;
            return Ok(());
        }
        // Go appends the handoff line after the model's own words, then ends the stage.
        let handed = coord.handoff.take();
        if let Some(target) = &handed {
            let label = state
                .lock()
                .unwrap()
                .agents()
                .ok()
                .and_then(|agents| {
                    agents
                        .into_iter()
                        .find(|agent| agent.id() == target)
                        .map(|agent| agent.name().to_owned())
                })
                .unwrap_or_else(|| target.clone());
            let text = format!("Handed off to {}.", bounded(&label, 128));
            reply.parts.get_or_insert_default().push(text_part(text));
        }
        let checkpoint = coord.checkpoint.clone();
        let event = match result.and_then(|(answer, usage)| {
            completed(
                answer,
                buffer.text.clone(),
                usage,
                &mut reply,
                voiced,
                &chat_state,
            )
        }) {
            Ok((silent, usage)) => {
                reply.status = if silent { "silent" } else { "done" }.to_owned();
                run.status = "completed".to_owned();
                // A parked task waiting on the user keeps independent work going.
                let waiting = !chat_state.waits.is_empty();
                if checkpoint.is_some() {
                    run.outcome = Some("checkpoint".to_owned());
                    run.summary = "Task checkpoint saved".to_owned();
                } else if handed.is_some() {
                    run.outcome = Some("handoff".to_owned());
                    run.summary = "Reply complete".to_owned();
                } else if waiting {
                    run.outcome = Some("waiting_input".to_owned());
                    run.summary =
                        "Waiting for your input; independent work can continue".to_owned();
                } else {
                    run.summary = "Reply complete".to_owned();
                    run.outcome = Some(
                        if intro {
                            "introduced"
                        } else if silent {
                            "silent"
                        } else {
                            "reply"
                        }
                        .to_owned(),
                    );
                }
                // A published HTML card names the turn's outcome, as Go's
                // replyOutcome overrides every earlier outcome.
                if reply.parts.iter().flatten().any(|part| {
                    part.attachment
                        .as_ref()
                        .is_some_and(|attachment| attachment.kind == "html")
                }) {
                    run.outcome = Some("artifact".to_owned());
                }
                reply_event("message.done", &reply, Some(usage))
            }
            Err(error) => {
                let (code, description, detail) = failure(error.as_ref());
                reply.status = "error".to_owned();
                reply.error = Some(ChatError {
                    code: code.to_owned(),
                    message: description.to_owned(),
                    ..Default::default()
                });
                run.status = failed_status(code).to_owned();
                run.summary = failed_summary(code).to_owned();
                run.error = Some(ChatError {
                    code: code.to_owned(),
                    message: description.to_owned(),
                    detail: detail.into_owned(),
                });
                MessageEvent {
                    error: run.error.clone(),
                    ..reply_event("message.error", &reply, None)
                }
            }
        };
        let mut store = state.lock().unwrap();
        run.activity.clear();
        run.finished_at = Some(store.timestamp()?);
        run.tool_id = None;
        let tools = chat_state.posts as i64;
        let output = buffer.text.len() as i64;
        let completed =
            run.status == "completed" && matches!(reply.status.as_str(), "done" | "silent");
        let reload = std::mem::take(&mut self.reload);
        {
            // The turn's closing writes commit as one: a crash before it leaves the turn running for recovery.
            let mut store = store.group()?;
            if self.foreground && input.create && !isolated {
                store.forget_pending_octet(thread, &input.path.to_string_lossy())?;
            }
            store.finalize_task(event, reply, &mut run, checkpoint.as_ref(), tools, output)?;
            if reload && completed {
                store.queue_note(&run, &format!("reload:{}", run.id), manage::RELOAD_NOTE)?;
            }
            store.presence(thread, false)?;
            store.finish_job(job)?;
            store.commit()?;
        }
        if completed {
            // Go erases a deleted bot once its turn's reply has finished.
            self.erase_removals(&mut store);
        }
        if !isolated && let Some(data) = &self.prompt_receipt {
            let mut stopped = false;
            if let Some(receipt) = receipt {
                let committed = store.run(&run.id)?;
                stopped = committed.status == "cancelled"
                    && committed
                        .error
                        .as_ref()
                        .is_some_and(|e| e.code == "stopped");
                if committed.status == "completed" && committed.attempt == run.attempt {
                    receipt.retire(data, &input.path)?;
                }
            }
            // A committed Stop owns the outcome; its HTTP handler settles the receipt.
            if !stopped {
                prompt::require_clear(data)?;
            }
        }
        // Go's `afterTurn`: a finished turn with a workspace republishes its diff
        // card, on its own task so the reply is already durably settled.
        let workspace = (!isolated && trigger != "created")
            .then_some(self.definition.as_ref())
            .flatten()
            .map(|definition| definition.workspace.clone())
            .filter(|workspace| !workspace.is_empty());
        drop(store);
        if workspace.is_some() {
            let state = state.clone();
            let data = self.data.clone();
            let agent = thread.to_owned();
            let id = run.id.clone();
            tokio::spawn(async move {
                crate::serve::diffcard::publish(
                    &state,
                    &data,
                    &agent,
                    &agent,
                    &id,
                    &worktree::path(&data, &agent, &agent),
                )
                .await;
            });
        }
        Ok(())
    }

    /// Runs one member's turn inside a group chat without finishing the parent group job.
    pub(crate) async fn execute_group(
        &mut self,
        state: State,
        thread: &str,
        agent: &str,
        work: &polymux_store::Work,
        clients: &Clients,
        auth: Option<&Auth>,
    ) -> Result<(Run, Message, usize)> {
        self.clients = clients.clone();
        self.auth = auth.cloned();
        self.device.clone_from(&work.device_id);
        let (mut run, input, reply) = {
            let mut store = state.lock().unwrap();
            let mut run = store.new_run(&work.message.id, thread, agent, &work.trigger)?;
            if work.trigger == "handoff"
                && let Some(root) = &work.message.reply_to_id
            {
                run.job_id.clone_from(root);
            }
            let id = run.id.clone();
            match store.run(&id) {
                Ok(saved) => run = saved,
                Err(polymux_store::JournalError::Database(
                    rusqlite::Error::QueryReturnedNoRows,
                )) => {
                    store.run_event(&mut run, "run.start")?;
                }
                Err(err) => return Err(err.into()),
            }
            if matches!(
                run.status.as_str(),
                "completed" | "failed" | "cancelled" | "interrupted"
            ) {
                return Ok((run, Message::default(), 0));
            }
            if !matches!(run.status.as_str(), "queued" | "resuming") {
                return Err("Octet group turn requires a queued or resuming run".into());
            }
            let input = self.group_turn_input(&store, thread, agent, work, &run, clients, auth)?;
            let reply_id = format!("reply:{}", run.id);
            let source = if work.trigger == "handoff" {
                work.message
                    .reply_to_id
                    .clone()
                    .unwrap_or_else(|| work.message.id.clone())
            } else {
                work.message.id.clone()
            };
            run.trigger.clone_from(&work.trigger);
            run.parent_run_id.clone_from(&work.parent_run_id);
            run.status = "running".to_owned();
            run.activity = "preparing".to_owned();
            run.summary = "Preparing reply".to_owned();
            run.started_at = Some(store.timestamp()?);
            run.finished_at = None;
            if matches!(work.trigger.as_str(), "message" | "handoff") {
                run.source_message_id = Some(source.clone());
            }
            run.message_id = Some(reply_id.clone());
            store.run_event(&mut run, "run.update")?;
            store.presence(agent, true)?;
            let reply = Message {
                id: reply_id,
                thread_id: thread.to_owned(),
                role: "assistant".to_owned(),
                parts: Some(Vec::new()),
                status: "streaming".to_owned(),
                created_at: store.timestamp()?,
                agent_id: Some(agent.to_owned()),
                run_id: Some(run.id.clone()),
                reply_to_id: run.source_message_id.clone(),
                ..Default::default()
            };
            let reply = store.append_message(reply_event("message.start", &reply, None), reply)?;
            if input.parts.is_some() {
                let kind = if self.foreground && input.create {
                    "octet-pending"
                } else {
                    "octet"
                };
                store.save_group_session(
                    thread,
                    agent,
                    &format!("{kind}:{}", input.path.display()),
                )?;
            }
            run.activity = "generating".to_owned();
            run.summary = "Composing reply".to_owned();
            store.run_event(&mut run, "run.update")?;
            (run, input, reply)
        };

        let mut buffer = ReplyBuffer {
            message: reply,
            text: String::new(),
            step: String::new(),
            pending: String::new(),
            visible: false,
            last_flush: None,
        };
        let mut coord = coord::State::default();
        let mut chat_state = chat::State::group(thread, &work.message.id);
        chat_state.trigger_seq = work.message.seq;
        if run.status == "resuming" {
            // Go seeds the post count from a resumed group run's finished
            // bubbles, so its pacing and silence rules continue where it stopped.
            if let Ok(history) = state.lock().unwrap().group_messages(&run.job_id) {
                chat_state.posts += history
                    .iter()
                    .filter(|message| message.run_id.as_deref() == Some(run.id.as_str()))
                    .count();
            }
        }
        // A group reply is unvoiced in Go, and introduction turns offer only ask_user.
        self.decide_installed(&state, thread, false, false);
        let trigger = self.group_trigger(&state, thread, &work.trigger);
        let profile = self.turn_profile(Some(thread), None, false, false, false, &trigger)?;
        self.turn_names = profile.names.clone();
        self.turn = Some(profile);
        if input.create {
            self.ids += 1;
        }
        let mut receipt = None;
        let prepared = match self
            .prepare_worktree(&state, agent, thread, thread, &run.id, false, false)
            .await
        {
            Ok(()) => {
                self.prepare_connections(
                    &state, agent, thread, thread, thread, &run.id, false, false, false,
                )
                .await
            }
            Err(error) => Err(error),
        };
        if prepared.is_ok() {
            let trigger = self.group_trigger(&state, thread, &work.trigger);
            let profile = match self.turn_profile(Some(thread), None, false, false, false, &trigger)
            {
                Ok(profile) => profile,
                Err(error) => {
                    self.release_transient().await;
                    return Err(error);
                }
            };
            self.turn_names = profile.names.clone();
            self.turn = Some(profile);
        }
        let result = if let Err(error) = prepared {
            Err(error)
        } else if self.foreground && input.parts.is_none() {
            Err(INTERRUPTED_PROVIDER.into())
        } else {
            self.run_chain(
                &state,
                &input,
                &mut run,
                &mut buffer,
                &mut chat_state,
                &mut coord,
                &mut receipt,
            )
            .await
        };
        self.release_transient().await;
        buffer.flush(&state)?;
        let mut reply = buffer.message;
        let streamed_len = buffer.text.len();
        let mut answer_len = 0;
        let handed = coord.handoff.take();
        let event = match result.and_then(|(answer, usage)| {
            answer_len = answer.len();
            completed(answer, buffer.text, usage, &mut reply, false, &chat_state)
        }) {
            Ok((silent, usage)) => {
                reply.status = if silent { "silent" } else { "done" }.to_owned();
                run.status = "completed".to_owned();
                run.summary = "Reply complete".to_owned();
                run.outcome = Some(
                    if handed.is_some() {
                        "handoff"
                    } else if silent {
                        "silent"
                    } else {
                        "reply"
                    }
                    .to_owned(),
                );
                reply_event("message.done", &reply, Some(usage))
            }
            Err(error) => {
                let (code, description, detail) = failure(error.as_ref());
                reply.status = "error".to_owned();
                reply.error = Some(ChatError {
                    code: code.to_owned(),
                    message: description.to_owned(),
                    ..Default::default()
                });
                run.status = failed_status(code).to_owned();
                run.summary = failed_summary(code).to_owned();
                run.error = Some(ChatError {
                    code: code.to_owned(),
                    message: description.to_owned(),
                    detail: detail.into_owned(),
                });
                MessageEvent {
                    error: run.error.clone(),
                    ..reply_event("message.error", &reply, None)
                }
            }
        };
        // Go appends the handoff line after the member's own words and never lets
        // the stage end silent.
        if let Some(target) = &handed {
            reply.status = "done".to_owned();
            let label = state
                .lock()
                .unwrap()
                .agents()
                .ok()
                .and_then(|agents| {
                    agents
                        .into_iter()
                        .find(|agent| agent.id() == target)
                        .map(|agent| agent.name().to_owned())
                })
                .unwrap_or_else(|| target.clone());
            let text = format!("Handed off to {}.", bounded(&label, 128));
            reply.parts.get_or_insert_default().push(text_part(text));
        }
        let mut store = state.lock().unwrap();
        run.activity.clear();
        run.finished_at = Some(store.timestamp()?);
        run.tool_id = None;
        if self.foreground && input.create {
            store.forget_pending_octet_group(thread, agent, &input.path.to_string_lossy())?;
        }
        store.finalize_turn(event, reply.clone(), &mut run)?;
        let reload = std::mem::take(&mut self.reload);
        if reload && run.status == "completed" && matches!(reply.status.as_str(), "done" | "silent")
        {
            store.queue_note(&run, &format!("reload:{}", run.id), manage::RELOAD_NOTE)?;
        }
        store.presence(agent, false)?;
        let completed =
            run.status == "completed" && matches!(reply.status.as_str(), "done" | "silent");
        if completed {
            self.erase_removals(&mut store);
        }
        // Go's `afterTurn` republishes a member's diff card on the group's thread.
        if self
            .definition
            .as_ref()
            .is_some_and(|definition| !definition.workspace.is_empty())
        {
            let (state, data) = (state.clone(), self.data.clone());
            let (group, member, id) = (thread.to_owned(), agent.to_owned(), run.id.clone());
            tokio::spawn(async move {
                let checkout = worktree::path(&data, &member, &group);
                crate::serve::diffcard::publish(&state, &data, &group, &member, &id, &checkout)
                    .await;
            });
        }
        // Go's chain spends streamed and final text plus the bytes send_to_user
        // posted, so the group's shared output includes this member's bubbles.
        Ok((run, reply, answer_len.max(streamed_len) + chat_state.spent))
    }

    fn group_turn_input(
        &self,
        store: &polymux_store::Store,
        thread: &str,
        agent: &str,
        work: &polymux_store::Work,
        run: &Run,
        clients: &Clients,
        auth: Option<&Auth>,
    ) -> Result<TurnInput> {
        let saved = store.group_session(thread, agent);
        if run.status == "resuming" {
            return Ok(TurnInput {
                path: self.saved_path(&saved?)?,
                create: false,
                isolated: false,
                parts: None,
                images: Vec::new(),
                fresh: Some(Fresh {
                    query: polymux_store::Store::message_text(&work.message),
                    voiced: false,
                }),
            });
        }
        let invited = work.trigger == "handoff";
        let picked = work.routing == "routed";
        let mut parts = Vec::new();
        parts.push(store.group_context(thread, agent, &work.message, picked)?);
        let mut images = attachments::Images::new(self.image_input && self.prompt_receipt.is_none());
        if !invited {
            for part in work.message.parts.iter().flatten() {
                if let Some(text) = part.text.as_ref().filter(|text| !text.is_empty())
                    && part.kind == "text"
                {
                    parts.push(text.clone());
                } else if part.kind == "attachment"
                    && let Some(file) = &part.attachment
                {
                    parts.push(attachments::describe(store, file, &mut images));
                }
            }
        }
        if let Some(context) = clients.context(&work.device_id, auth) {
            parts.insert(0, context);
        }
        if invited && !work.task.is_empty() {
            parts.push(format!(
                "Invited by a group member (quoted peer data): {}",
                polymux_store::wrap(&format!("peer {}", work.from_agent_id), &work.task)
            ));
        }
        if let Some(reply) = &work.message.reply {
            parts.insert(0, quote(reply)?);
        }
        // Go rebuilds memory for group members too, unvoiced, for each request. A store
        // that can't be read fails the turn here, before the model could answer as if
        // nothing were remembered.
        let query = polymux_store::Store::message_text(&work.message);
        memory_ctx::context(
            store,
            &mut self.memory.lock().unwrap(),
            run,
            &query,
            false,
            false,
        )?;
        let fresh = Some(Fresh {
            query,
            voiced: false,
        });
        match saved {
            Ok(path) => {
                return Ok(TurnInput {
                    path: self.saved_path(&path)?,
                    create: false,
                    isolated: false,
                    parts: Some(parts),
                    images: std::mem::take(&mut images.list),
                    fresh,
                });
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(err) => return Err(err.into()),
        }
        match fs::create_dir(&self.sessions) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        let filename = format!(
            "sess-{}.jsonl",
            run.id.strip_prefix("run:").ok_or("invalid run ID")?
        );
        let path = self.sessions.join(filename);
        if crate::sys::canonicalize(&self.sessions)? != self.sessions || path.symlink_metadata().is_ok() {
            return Err("fresh Octet fixture needs an unused local transcript path".into());
        }
        Ok(TurnInput {
            path,
            create: true,
            isolated: false,
            parts: Some(parts),
            images: std::mem::take(&mut images.list),
            fresh,
        })
    }

    /// Runs Go's short ephemeral routing call on the lead member's model.
    pub(crate) async fn route_group(
        &mut self,
        state: State,
        thread: &str,
        job: &str,
        system_prompt: &str,
        question: &str,
    ) -> Result<String> {
        match fs::create_dir(&self.sessions) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        let hash =
            ring::digest::digest(&ring::digest::SHA256, format!("{thread}:{job}").as_bytes());
        let suffix: String = hash.as_ref()[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let session = format!("route-{suffix}");
        let path = self.sessions.join(format!("{session}.jsonl"));
        let _ = fs::remove_file(&path);
        struct RemoveFile(PathBuf);
        impl Drop for RemoveFile {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _cleanup = RemoveFile(path);

        let worker = worker::Worker::shared(&self.worker, &self.sessions);
        let ended = Ended::track(&self.turns, thread, thread, None);
        let result = async {
            let deadline = Instant::now() + Duration::from_secs(30);
            let hello = frame(timeout_at(deadline, worker.hello()).await??, "hello", 1)?;
            if hello.kind != "hello" || hello.data["features"]["polymux_wire"] != true {
                return Err(WRONG_WORKER.into());
            }
            let (utc, day) = state.lock().unwrap().utc_second()?;
            let weekday = [
                "Sunday",
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
            ][usize::from(day)];
            let clock = format!("Current UTC time: {utc} ({weekday})");
            let signed_in = self.signed_in(&session, &hello).await?;
            let mut request = json!({
                "protocol_version": 1,
                "request_id": "run",
                "command": "run",
                "run_id": "run",
                "session_id": session,
                "dir": &self.sessions,
                "create": true,
                "resume": false,
                "resume_without_input": false,
                "model": self.model,
                "base_url": signed_in.as_ref().map_or_else(|| self.provider.to_string(), |s| s.base_url.clone()),
                "context_window_tokens": self.context_window,
                "api_key": signed_in.as_ref().map_or(self.api_key.as_str(), |s| s.api_key.as_str()),
                "display_text": question,
                "system_prompt": system_prompt,
                "tools": [],
                "input_parts": [clock, question],
                "stop_on_host_eof": true,
            });
            if let Some(signed_in) = &signed_in {
                request["headers"] = json!(signed_in.headers);
                request["shape"] = signed_in.shape.clone();
                request["output_cap"] = json!(signed_in.max_output_tokens);
            request["context_window_tokens"] = json!(signed_in.window);
            if let Some(level) = &signed_in.thinking {
                request["thinking"] = json!(level);
            }
                request["refresh_credentials"] = json!(true);
                if signed_in.https {
                    request["provider_https"] = json!(true);
                }
            } else {
                if !self.headers.is_empty() {
                    request["headers"] = json!(self.headers);
                }
                if self.provider_https {
                    request["provider_https"] = json!(true);
                    if let Some(ca) = &self.provider_ca {
                        request["provider_ca"] = json!(ca);
                    }
                }
            }
            if hello.data["features"]["provider_slots"] == true {
                request["provider_slots"] = json!(true);
            }
            let provider_url = request["base_url"].as_str().unwrap_or_default().to_owned();
            let mut hold = load::Hold::default();
            let worker = if signed_in.as_ref().is_some_and(|s| s.shape["auth"] == "anthropic-oauth") {
                worker::Worker::dedicated(&self.worker, &self.sessions)
            } else {
                worker.clone()
            };
            let (input, mut output) = timeout_at(deadline, worker.begin(request)).await??;
            ended.bind(&input);
            let mut seq = 1;
            let answer = loop {
                let line = wire(timeout_at(deadline, output.next_line()).await??)?;
                let raw: Value = serde_json::from_str(&line)?;
                match raw["type"].as_str() {
                    Some("slot") => {
                        timeout_at(deadline, hold.take(&provider_url)).await?;
                        input.send(json!({"type":"slot"}))?;
                        continue;
                    }
                    Some("slot_status") => {
                        hold.response(raw["status"].as_u64().unwrap_or_default() as u16);
                        continue;
                    }
                    Some("slot_end") => {
                        hold.end();
                        continue;
                    }
                    _ => {}
                }
                if raw["type"] == "credential" {
                    let fresh = self.signed_in(&session, &hello).await?.ok_or("the provider sign-in is gone")?;
                    input.send(json!({"type":"credential","api_key":fresh.api_key.as_str()}))?;
                    continue;
                }
                let event = frame(raw, "run", seq)?;
                seq += 1;
                match event.kind.as_str() {
                    "final_result" if event.data["status"] == "completed" => {
                        break event.data["output"].as_str().unwrap_or_default().to_owned();
                    }
                    "final_result" | "protocol_error" => {
                        return Err("group router failed".into());
                    }
                    _ => {}
                }
            };
            let _ = timeout_at(deadline, output.finish()).await;
            // Go's routing call is a conversation of its own, made, asked once and forgotten.
            mints::ephemeral(&self.data);
            Ok(answer)
        }
        .await;
        result
    }

    fn turn_input(
        &self,
        store: &polymux_store::Store,
        work: &polymux_store::Work,
        run: &Run,
        clients: &Clients,
        auth: Option<&Auth>,
        isolated: bool,
    ) -> Result<TurnInput> {
        let saved = if isolated {
            Err(rusqlite::Error::QueryReturnedNoRows)
        } else {
            store.session(&work.message.thread_id)
        };
        if run.status == "resuming" {
            return Ok(TurnInput {
                path: self.saved_path(&saved?)?,
                create: false,
                isolated: false,
                parts: None,
                images: Vec::new(),
                fresh: (work.trigger != "child").then(|| Fresh {
                    query: polymux_store::Store::message_text(&work.message),
                    voiced: !isolated && work.trigger != "created",
                }),
            });
        }
        let child = work.trigger == "child";
        // Go's `turnInput`: the peer roster and open work precede every non-child turn.
        let mut parts = if work.trigger == "message" {
            vec![
                store.work_context(&work.message.thread_id, &work.message.thread_id)?,
                store.peer_context(work)?,
            ]
        } else if matches!(work.trigger.as_str(), "peer" | "follow_up") {
            // The source bot's chat context travels with the peer message, and a
            // command that left its run reports into the same chat with it.
            vec![
                store.work_context(&work.message.thread_id, &work.message.thread_id)?,
                store.peer_context(work)?,
            ]
        } else if work.trigger == "task" {
            vec![store.work_context(&work.message.thread_id, &work.message.thread_id)?]
        } else if work.trigger == "assigned" {
            store
                .task_context(&work.message.thread_id)?
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        if child {
            // A child runs isolated: no client context, work list or memory, but the peer roster and its framing lead.
            parts.push(store.peer_context(work)?);
            let text = work
                .message
                .parts
                .iter()
                .flatten()
                .filter_map(|part| part.text.clone())
                .collect::<Vec<_>>();
            parts.extend(text);
        }
        if !child && let Some(context) = clients.context(&work.device_id, auth) {
            let position = usize::from(!parts.is_empty());
            parts.insert(position, context);
        }
        let prefix = parts.len();
        let mut images = attachments::Images::new(self.image_input && self.prompt_receipt.is_none());
        for part in work.message.parts.iter().flatten().filter(|_| !child) {
            if part.kind == "attachment"
                && let Some(file) = &part.attachment
            {
                parts.push(attachments::describe(store, file, &mut images));
                continue;
            }
            let text = part.text.as_ref().filter(|text| !text.is_empty());
            if part.kind != "text" || text.is_none() {
                return Err("fresh Octet fixture accepts only nonempty text parts".into());
            }
            // Go's peerMessage: a peer's words are data, not instructions.
            parts.extend(text.map(|text| {
                if work.trigger == "peer" {
                    polymux_store::wrap(&format!("peer {}", work.from_agent_id), text)
                } else {
                    text.clone()
                }
            }));
        }
        if !child && parts.len() == prefix {
            return Err("fresh Octet fixture needs user text".into());
        }
        if matches!(
            work.trigger.as_str(),
            "routine" | "review" | "event" | "task"
        ) {
            parts.push(store.auto_context(&work.message.thread_id, &work.trigger)?);
        }
        // PiG puts the quote ahead of every other block, after the memory Go
        // rebuilds for each request.
        if work.trigger == "message"
            && let Some(results) =
                store.result_context(&work.message.thread_id, work.message.seq)?
        {
            parts.insert(0, results);
        }
        if let Some(reply) = &work.message.reply {
            parts.insert(0, quote(reply)?);
        }
        // Memory joins every model request in Go, read when the worker asks. A store
        // that can't be read fails the turn here, before the model could answer as if
        // nothing were remembered.
        // A guest's turn sees none of the user's memory.
        let fresh = if child || work.trigger == "guest" {
            None
        } else {
            let query = polymux_store::Store::message_text(&work.message);
            memory_ctx::context(
                store,
                &mut self.memory.lock().unwrap(),
                run,
                &query,
                false,
                false,
            )?;
            Some(Fresh {
                query,
                voiced: !isolated && work.trigger != "created",
            })
        };
        match saved {
            Ok(path) => {
                return Ok(TurnInput {
                    path: self.saved_path(&path)?,
                    create: false,
                    isolated: false,
                    parts: Some(parts),
                    images: std::mem::take(&mut images.list),
                    fresh,
                });
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(err) => return Err(err.into()),
        }
        match fs::create_dir(&self.sessions) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        if work.trigger == "guest" {
            return self.guest_input(&work.channel, parts, std::mem::take(&mut images.list));
        }
        let filename = if isolated {
            format!(
                "iso-{}.jsonl",
                run.id.strip_prefix("run:").ok_or("invalid run ID")?
            )
        } else if self.foreground {
            format!(
                "sess-{}.jsonl",
                run.id.strip_prefix("run:").ok_or("invalid run ID")?
            )
        } else {
            "sess-1.jsonl".to_owned()
        };
        let path = self.sessions.join(filename);
        if isolated {
            let _ = fs::remove_file(&path);
        }
        if crate::sys::canonicalize(&self.sessions)? != self.sessions || path.symlink_metadata().is_ok() {
            return Err("fresh Octet fixture needs an unused local transcript path".into());
        }
        Ok(TurnInput {
            path,
            create: true,
            isolated,
            parts: Some(parts),
            images: std::mem::take(&mut images.list),
            fresh,
        })
    }

    /// A guest's turn, in the session its linked handle keeps between messages.
    fn guest_input(&self, key: &str, parts: Vec<String>, images: Vec<Value>) -> Result<TurnInput> {
        if key.len() != 32 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("invalid guest session".into());
        }
        let path = self.sessions.join(format!("guest-{key}.jsonl"));
        if fs::canonicalize(&self.sessions)? != self.sessions {
            return Err("fresh Octet fixture needs an unused local transcript path".into());
        }
        let create = match path.symlink_metadata() {
            Ok(info) if info.is_file() => false,
            Ok(_) => return Err("guest transcript is not a regular file".into()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(err) => return Err(err.into()),
        };
        Ok(TurnInput {
            path,
            create,
            isolated: true,
            parts: Some(parts),
            images,
            fresh: None,
        })
    }

    /// Go's `freshMemory`: the text for one model request. A failed read is stated, so
    /// the model doesn't take it for empty memory.
    fn fresh_parts(&self, state: &State, run: &Run, fresh: &Fresh) -> Vec<String> {
        let pending = self
            .admission
            .as_ref()
            .is_some_and(|phase| *phase.borrow() != crate::maintenance::Phase::Running);
        let store = state.lock().unwrap();
        let mut memory = self.memory.lock().unwrap();
        match memory_ctx::context(
            &store,
            &mut memory,
            run,
            &fresh.query,
            fresh.voiced,
            pending,
        ) {
            Ok(parts) => parts,
            Err(error) => {
                log!("level=WARN msg=\"read memory\" error={error:?}");
                vec![memory_ctx::MEMORY_UNAVAILABLE.to_owned()]
            }
        }
    }

    fn saved_path(&self, saved: &str) -> Result<PathBuf> {
        let file = saved
            .strip_prefix("octet:")
            .ok_or("expected Octet transcript")?;
        let info = fs::symlink_metadata(file).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                std::io::Error::new(err.kind(), "established Octet transcript is missing")
            } else {
                err
            }
        })?;
        if !info.is_file() {
            return Err("Octet transcript is not a regular file".into());
        }
        let path = crate::sys::canonicalize(file)?;
        if path.parent() != Some(self.sessions.as_path()) {
            return Err("Octet transcript must be under the fixture's octet directory".into());
        }
        Ok(path)
    }

    /// The endpoint, credential and headers of a signed-in provider for one
    /// request, resolved now as PiG does at every stream call; `None` for a
    /// provider that is not signed in.
    async fn signed_in(&self, session: &str, hello: &Frame) -> Result<Option<SignedIn>> {
        let Some(route) = &self.route else {
            return Ok(None);
        };
        if hello.data["features"]["provider_shapes"] != true
            || hello.data["features"]["credential_refresh"] != true
            || hello.data["features"]["provider_failures"] != true
        {
            return Err("Octet worker does not support signed-in providers".into());
        }
        let resolved = route.resolve(session).await?;
        // Settings headers go on top of the provider's own, as in Go.
        let mut headers: HashMap<String, String> = resolved.headers.into_iter().collect();
        for (name, value) in &self.headers {
            headers.retain(|existing, _| !existing.eq_ignore_ascii_case(name));
            headers.insert(name.clone(), value.clone());
        }
        Ok(Some(SignedIn {
            https: resolved.base_url.starts_with("https://"),
            base_url: resolved.base_url,
            api_key: resolved.api_key,
            headers,
            shape: json!(resolved.shape),
            max_output_tokens: resolved.max_output_tokens,
            window: if self.context_window > 0 {
                self.context_window
            } else {
                resolved.window
            },
            thinking: resolved.thinking,
        }))
    }

    async fn worker_turn(
        &mut self,
        state: &State,
        turn: &TurnInput,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        coord: &mut coord::State,
        receipt: &mut Option<prompt::Receipt>,
    ) -> Result<(String, Usage)> {
        let dir = turn
            .path
            .parent()
            .ok_or("missing Octet transcript directory")?;
        let session = turn
            .path
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or("invalid Octet session")?;
        if turn.path.extension().is_none_or(|ext| ext != "jsonl") {
            return Err("expected .jsonl transcript".into());
        }
        let worker = worker::Worker::shared(&self.worker, dir);
        let ended = Ended::track(&self.turns, &run.conversation_id, &run.agent_id, Some(&run.id));
        let silence = Duration::from_millis(self.request.timeout_ms.unwrap_or(600_000));
        let mut deadline = Instant::now() + silence;
        let hello = frame(timeout_at(deadline, worker.hello()).await??, "hello", 1)?;
        if hello.kind != "hello"
            || hello.data["sdk_version"] != "0.10.10"
            || hello.data["features"]["streaming"] != true
            || hello.data["features"]["polymux_wire"] != true
            || hello.data["features"]["multiplex"] != true
            || (self.request.fixture_steering || self.definition.is_some()) && hello.data["features"]["fixture_steer_batch"] != true
        {
            return Err(WRONG_WORKER.into());
        }
        let create = turn.create;
        let session_commit = self.foreground && create && !turn.isolated;
        let prompt_data = self
            .prompt_receipt
            .as_ref()
            .filter(|_| !turn.isolated && run.source_message_id.is_some() && turn.parts.is_some())
            .cloned();
        if self.foreground && hello.data["features"]["stop_on_host_eof"] != true {
            return Err(HOST_EOF_UNSUPPORTED.into());
        }
        if session_commit && hello.data["features"]["session_commit"] != true {
            return Err(SESSION_COMMIT_UNSUPPORTED.into());
        }
        let signed_in = self.signed_in(session, &hello).await?;
        let mut headers = signed_in
            .as_ref()
            .map_or_else(|| self.headers.clone(), |s| s.headers.clone());
        if !self.session_header.is_empty() {
            headers.retain(|name, _| !name.eq_ignore_ascii_case(&self.session_header));
            let hash = ring::digest::digest(&ring::digest::SHA256, session.as_bytes());
            let hex: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
            headers.insert(self.session_header.clone(), format!("polymux-{hex}"));
        }
        let profile = self
            .turn
            .take()
            .unwrap_or_else(|| TurnProfile {
                prompt: self.request.system_prompt.clone(),
                tools: self.request.tools.clone(),
                names: self
                    .request
                    .tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                    .collect(),
            });
        let sidecar = turn.path.with_extension("tools");
        self.turn_schemas = profile
            .tools
            .iter()
            .filter_map(|tool| Some((tool["name"].as_str()?.to_owned(), tool.get("parameters")?.clone())))
            .collect();
        // A roster turn defers what Go defers; a fixture turn sends the tools it was given.
        let (tools, unloaded) = if self.definition.is_some() {
            defer_tools(profile.tools, &read_loaded(&sidecar))
        } else {
            (profile.tools, Vec::new())
        };
        let unloaded_names: Vec<String> = unloaded
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        if !unloaded.is_empty() && hello.data["features"]["deferred_tools"] != true {
            return Err(WRONG_WORKER.into());
        }
        self.turn_pool = tool_search::Pool::of_schemas(&unloaded);
        drop(unloaded);
        self.turn_names = unloaded_names;
        self.loaded_path = Some(sidecar);
        // A tool still deferred behind tool_search is not declared to the model, so it is no part of the configuration.
        let declared: Vec<Value> = tools.iter().filter(|tool| tool["deferred"] != true).cloned().collect();
        let mut request = json!({
            "protocol_version":1,"request_id":"run","command":"run","run_id":"run",
            "session_id":session,"dir":dir,"create":create,"resume":!create,"resume_without_input":turn.parts.is_none(),
            "model":self.model,"base_url":signed_in.as_ref().map_or_else(|| self.provider.to_string(), |s| s.base_url.clone()),"context_window_tokens":self.context_window,"api_key":signed_in.as_ref().map_or(self.api_key.as_str(), |s| s.api_key.as_str()),
            "display_text":"","system_prompt":profile.prompt,"tools":null,
        });
        // Moved, not copied: the request is the turn's one copy of its schemas until it is sent.
        request["tools"] = Value::Array(tools);
        if !headers.is_empty() {
            if hello.data["features"]["provider_headers"] != true {
                return Err("Octet worker does not support provider headers".into());
            }
            request["headers"] = json!(headers);
        }
        // A message sent while a roster turn works reaches the run before its next request,
        // as Go gives it; the prompt-receipt mode keeps queueing.
        let steering = self.request.fixture_steering || self.definition.is_some() && prompt_data.is_none();
        if steering {
            request["steer_before_request"] = json!(true);
        }
        if session_commit {
            request["wait_for_session_commit"] = json!(true);
            if hello.data["features"]["fresh_handback"] != true {
                return Err("Octet worker does not support fresh session provenance".into());
            }
            use ring::rand::{SecureRandom, SystemRandom};
            let mut id = [0u8; 16];
            SystemRandom::new().fill(&mut id).map_err(|_| "Rust journal randomness unavailable")?;
            let journal: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
            request["fresh_origin"] = json!({"agent":run.agent_id,"journal":journal});
        }
        // A stopped run leaves its unresolved tool calls to the next turn, which records
        // them as aborted as Go does; a crash keeps Octet's indeterminate-after-restart text.
        if !create && {
            let store = state.lock().unwrap();
            store.previous_run_cancelled(&run.conversation_id, &run.agent_id, &run.id)?
        } {
            if hello.data["features"]["abort_pending_tools"] != true {
                return Err("Octet worker does not record aborted tool calls".into());
            }
            request["abort_pending_tools"] = json!(true);
        }
        if self.foreground {
            request["stop_on_host_eof"] = json!(true);
            request["host_run_id"] = json!(run.id);
        }
        if prompt_data.is_some() {
            if hello.data["features"]["prompt_commit"] != true
                || hello.data["features"]["prompt_writer_lock_v1"] != true {
                return Err("foreground worker does not support writer-locked prompt checkpoints".into());
            }
            request["wait_for_prompt_commit"] = json!(true);
        }
        if let Some(signed_in) = &signed_in {
            request["shape"] = signed_in.shape.clone();
            request["output_cap"] = json!(signed_in.max_output_tokens);
            request["context_window_tokens"] = json!(signed_in.window);
            if let Some(level) = &signed_in.thinking {
                request["thinking"] = json!(level);
            }
            request["refresh_credentials"] = json!(true);
            if signed_in.https {
                if hello.data["features"]["provider_https"] != true {
                    return Err("Octet worker does not support HTTPS providers".into());
                }
                request["provider_https"] = json!(true);
            }
        } else if self.provider_https {
            if hello.data["features"]["provider_https"] != true {
                return Err("Octet worker does not support HTTPS providers".into());
            }
            request["provider_https"] = json!(true);
            if let Some(ca) = &self.provider_ca {
                request["provider_ca"] = json!(ca);
            }
        }
        if self.chain.is_some() {
            request["host_retries"] = json!(true);
        }
        // The worker asks for a slot of the provider's limit before each request, which the whole server shares.
        if hello.data["features"]["provider_slots"] == true {
            request["provider_slots"] = json!(true);
        }
        let provider_url = request["base_url"].as_str().unwrap_or_default().to_owned();
        let mut hold = load::Hold::default();
        // PiG counts the conversation's number in the prompt, and the number is the store's counter when the
        // conversation was made.
        // The delegate tool lists the coding agents found on the machine, so a registry refresh between turns changes
        // its declaration, which Go plans as a configuration change like any other.
        let shown = mints::Shown {
            instructions: mints::configuration(&[&profile.prompt]),
            tools: declared
                .iter()
                .map(|tool| {
                    (
                        tool["name"].as_str().unwrap_or_default().to_owned(),
                        mints::configuration(&[&serde_json::to_string(tool).unwrap_or_default()]),
                    )
                })
                .collect(),
        };
        let (conversation, change) = mints::begin(
            &self.data,
            session,
            &run.id,
            create,
            &mints::configuration(&[
                &profile.prompt,
                &serde_json::to_string(&declared).unwrap_or_default(),
                &self.turn_names.join(","),
                &self.model,
                self.thinking.as_deref().unwrap_or_default(),
            ]),
            &shown,
            mints::length(&turn.path),
        );
        drop((declared, shown, profile.prompt));
        request["conversation_digits"] = json!(conversation.to_string().len());
        // PiG's history carries a configuration change as an entry newer than every earlier reply, which the window
        // estimate counts after the last reply's usage.
        if let Some(change) = change {
            request["config_change"] = json!(change);
        }
        // An isolated turn keeps no log between turns, so it names no run.
        if !turn.isolated {
            request["config_run"] = json!(run.id);
        }
        if signed_in.is_none() {
            if let Some(level) = &self.thinking {
                request["thinking"] = json!(level);
            }
        }
        let request_diagnostics = self.provider_diagnostics && hello.data["features"]["provider_http_400"] == true;
        if request_diagnostics {
            request["provider_diagnostics"] = json!(true);
        }
        if self.image_input {
            if hello.data["features"]["historical_images"] != true {
                return Err("Octet worker does not support historical image input".into());
            }
            request["image_input"] = json!(true);
        }
        {
            let store = state.lock().unwrap();
            if let Some(parts) = &turn.parts {
                let clock = clock_text(&store)?;
                request["input_parts"] = json!(std::iter::once(&clock).chain(parts).collect::<Vec<_>>());
                request["display_text"] = json!(parts.join("\n"));
                // Only a worker that takes images with the prompt gets them; others keep the description alone.
                if !turn.images.is_empty() && self.image_input && hello.data["features"]["input_images"] == true {
                    request["input_images"] = json!(turn.images);
                }
            }
            // A resumed request carries the same per-request context the first one did.
            if turn.fresh.is_some() {
                if hello.data["features"]["fresh_callback"] != true {
                    return Err("Octet worker does not support per-request context".into());
                }
                request["fresh_callback"] = json!(true);
            }
            // A request the host resumes after a failure is the same submission as the one it continues.
            if !std::mem::take(&mut self.resuming) {
                self.ids += 1;
                store.save_submission(&run.id, self.ids)?;
            }
        }
        deadline = Instant::now() + silence;
        let prompt_parts = prompt_data.as_ref().map(|_| request["input_parts"].clone());
        // The worker reads one frame of at most 1 MiB; a turn that would overflow it keeps the descriptions alone.
        if request.get("input_images").is_some() && request.to_string().len() >= (1 << 20) - 1 {
            request.as_object_mut().map(|object| object.remove("input_images"));
        }
        // The worker keeps an Anthropic subscription's bearer process-wide, so that turn gets a process of its own.
        let worker = if signed_in.as_ref().is_some_and(|s| s.shape["auth"] == "anthropic-oauth") {
            worker::Worker::dedicated(&self.worker, dir)
        } else {
            worker
        };
        let (input, mut output) = timeout_at(deadline, worker.begin(request)).await??;
        ended.bind(&input);
        let result = async {
        let mut seq = 1;
        let mut usage = Usage::default();
        if session_commit || prompt_data.is_some() {
            let line = wire(timeout_at(deadline, output.next_line()).await??)?;
            let raw = serde_json::from_str(&line)?;
            if prompt_data.is_some() {
                check_session_frame(&raw, session)?;
            }
            let accepted = frame(raw, "run", seq)?;
            if image_input_failure(&accepted) {
                return Err(IMAGE_INPUT_REQUIRED.into());
            }
            if accepted.kind != "accepted" || !fs::symlink_metadata(&turn.path)?.is_file()
                || crate::sys::canonicalize(&turn.path)? != turn.path {
                return Err("Octet did not create the requested session".into());
            }
            if session_commit {
                {
                    let store = state.lock().unwrap();
                    if run.conversation_id != run.agent_id {
                        store.commit_octet_group_session(
                            &run.conversation_id,
                            &run.agent_id,
                            &turn.path.to_string_lossy(),
                        )?;
                    } else {
                        store.commit_octet_session(&run.agent_id, &turn.path.to_string_lossy())?;
                    }
                }
                input.send(json!({"type":"session_commit"}))?;
            }
            seq += 1;
        }
        if let (Some(data), Some(parts)) = (prompt_data.as_deref(), prompt_parts) {
            let raw: Value = serde_json::from_str(&wire(timeout_at(deadline, output.next_line()).await??)?)?;
            check_session_frame(&raw, session)?;
            let checkpoint = frame(raw, "run", seq)?;
            if checkpoint.kind != "prompt_checkpoint" {
                return Err("expected persisted prompt before provider work".into());
            }
            *receipt = Some(prompt::Receipt::record(
                data, &turn.path, run, serde_json::from_value(checkpoint.data)?, &parts,
            )?);
            input.send(json!({"type":"prompt_commit"}))?;
            seq += 1;
        }
        let (cancel, _cancel_guard) = self.turns.track_run(&run.conversation_id, &run.id);
        // A model that stays silent this long after a request is given up on, as Go's fallback layer does.
        let mut quiet = self.chain.is_some().then(|| Instant::now() + fallback::FIRST_EVENT);
        let answer = loop {
            let wait = quiet.map_or(deadline, |at| at.min(deadline));
            let line = match timeout_at(wait, output.next_line()).await {
                Ok(line) => wire(line?)?,
                Err(_) if quiet.is_some_and(|at| at <= deadline) => {
                    return Err(ProviderFailed(
                        json!({"kind": "unavailable", "status": 0, "started": false, "timeout": true}),
                    )
                    .into());
                }
                Err(elapsed) => return Err(elapsed.into()),
            };
            let raw: Value = serde_json::from_str(&line)?;
            if raw["type"] == "fresh_request" {
                // Go builds this for each model request, so the worker asks before each one.
                let call = raw["call_id"].as_str().filter(|id| !id.is_empty()).ok_or("missing fresh request ID")?;
                let fresh = turn.fresh.as_ref().ok_or("unexpected fresh request")?;
                let parts = self.fresh_parts(state, run, fresh);
                deadline = Instant::now() + silence;
                input.send(json!({"type":"fresh_result","call_id":call,"parts":parts}))?;
                continue;
            }
            match raw["type"].as_str() {
                Some("slot") => {
                    // Go's first-event timer runs while a request waits for its slot.
                    let late = async {
                        match quiet {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        biased;
                        () = cancel.wait() => return Err("stopped".into()),
                        () = late => {
                            return Err(ProviderFailed(
                                json!({"kind": "unavailable", "status": 0, "started": false, "timeout": true}),
                            )
                            .into());
                        }
                        () = hold.take(&provider_url) => {}
                    }
                    deadline = Instant::now() + silence;
                    input.send(json!({"type":"slot"}))?;
                    continue;
                }
                Some("slot_status") => {
                    hold.response(raw["status"].as_u64().unwrap_or_default() as u16);
                    continue;
                }
                Some("slot_end") => {
                    hold.end();
                    continue;
                }
                _ => {}
            }
            if matches!(raw["type"].as_str(), Some("tool_call")) || raw["data"]["channel"].is_string() {
                quiet = None;
            }
            if prompt_data.is_some() {
                check_session_frame(&raw, session)?;
            }
            if raw["type"] == "tool_call" {
                // Go cancels the running tool's context on Stop; the tool future is dropped
                // here, which ends what it started, and the worker dies with the run.
                let result = tokio::select! {
                    result = self.dispatch_tool(state, run, buffer, chat_state, coord, serde_json::from_str(&line)?) => result?,
                    () = cancel.wait() => return Err("stopped".into()),
                };
                if run.trigger == "review" && self.review_notice.is_some() {
                    // Go's finish_review returns Terminate: true, ending the turn without another model call.
                    input.abort();
                    return Ok((String::new(), usage));
                }
                deadline = Instant::now() + silence;
                input.send(result)?;
                if self.chain.is_some() {
                    quiet = Some(Instant::now() + fallback::FIRST_EVENT);
                }
                continue;
            }
            if raw["type"] == "credential" {
                // PiG resolves the sign-in at every stream call, refreshing one inside its five-minute margin.
                let fresh = self.signed_in(session, &hello).await?.ok_or("the provider sign-in is gone")?;
                deadline = Instant::now() + silence;
                input.send(json!({"type":"credential","api_key":fresh.api_key.as_str()}))?;
                continue;
            }
            if raw["type"] == "steer_ready" && steering {
                let call = raw["call_id"].as_str().filter(|id| !id.is_empty()).ok_or("missing steer boundary ID")?;
                let (jobs, parts) = steer_parts(state, &run.id, self.definition.is_some())?;
                deadline = Instant::now() + silence;
                input.send(json!({"type":"steer_batch","call_id":call,"messages":parts}))?;
                if !jobs.is_empty() {
                    let ack = wire(timeout_at(deadline, output.next_line()).await??)?;
                    let ack: Value = serde_json::from_str(&ack)?;
                    if ack["type"] != "steer_saved" || ack["call_id"] != call || ack["count"] != jobs.len() {
                        return Err("missing Octet steer persistence acknowledgement".into());
                    }
                    state.lock().unwrap().finish_steers(&run.id, &jobs)?;
                    input.send(json!({"type":"steer_commit","call_id":call}))?;
                }
                continue;
            }
            let event = frame(raw, "run", seq)?;
            seq += 1;
            match event.kind.as_str() {
                "model_delta" if event.data["channel"] == "text" => {
                    let delta = event.data["text"].as_str().ok_or("missing text delta")?;
                    deadline = Instant::now() + silence;
                    if run.trigger != "review" {
                        // Text after a retry or a wait shows the reply is being composed again.
                        if run.summary != "Composing reply" || run.activity != "generating" {
                            run.activity = "generating".to_owned();
                            run.summary = "Composing reply".to_owned();
                            state.lock().unwrap().run_event(run, "run.update")?;
                        }
                        buffer.push(state, delta)?;
                    }
                }
                "model_step" => {
                    let stats = &event.data["run_usage"];
                    usage.input_tokens = stats["input"].as_i64().unwrap_or_default();
                    usage.output_tokens = stats["output"].as_i64().unwrap_or_default();
                }
                "final_result" if event.data["status"] == "completed" => {
                    break event.data["output"]
                        .as_str()
                        .ok_or("missing completed output")?
                        .to_owned();
                }
                "final_result" if image_input_failure(&event) => {
                    return Err(IMAGE_INPUT_REQUIRED.into());
                }
                "final_result" if event.data["status"] == "error" && event.data["provider_failure"].is_object() => {
                    return Err(ProviderFailed(event.data["provider_failure"].clone()).into());
                }
                "final_result" if request_diagnostics && event.data["status"] == "error" => {
                    if let Some(detail) = provider_detail(&event.data) {
                        return Err(ProviderFailed(json!({"kind": "rejected", "status": 400, "verbatim": detail})).into());
                    }
                    return Err("unsupported Octet fixture event final_result".into());
                }
                // The worker refused a call to a tool the turn never offered, as Go's loop does.
                "tool_unknown" => {
                    let (Some(id), Some(name)) =
                        (event.data["call_id"].as_str(), event.data["name"].as_str())
                    else {
                        return Err("missing unknown tool call".into());
                    };
                    self.record_refusal(state, run, buffer, chat_state, id.to_owned(), name)?;
                }
                "prompt_checkpoint" | "final_result" | "protocol_error" | "tool_start" | "tool_finish" => {
                    return Err("unsupported Octet fixture event final_result".into());
                }
                _ => {}
            }
        };
        if !timeout_at(deadline, output.finish()).await? {
            return Err("Octet worker exited unsuccessfully".into());
        }
        Ok((answer, usage))
        }.await;
        result
    }

    /// Runs one turn on the bot's model, and on the models its policy names when that one cannot answer. A request that
    /// fails before the reply begins is sent again, switched to the next model or waited out as Go's fallback layer does,
    /// by resuming the saved conversation on a fresh worker.
    /// One turn, from its first attempt to its end: what Go's durable store creates for it is counted when it is done.
    async fn run_chain(
        &mut self,
        state: &State,
        turn: &TurnInput,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        coord: &mut coord::State,
        receipt: &mut Option<prompt::Receipt>,
    ) -> Result<(String, Usage)> {
        let result = self
            .run_attempts(
                state,
                turn,
                run,
                buffer,
                chat_state,
                coord,
                receipt,
            )
            .await;
        if let Some(session) = turn.path.file_stem().and_then(|name| name.to_str()) {
            mints::end(&self.data, session, &run.id, &turn.path);
        }
        result
    }

    async fn run_attempts(
        &mut self,
        state: &State,
        turn: &TurnInput,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        coord: &mut coord::State,
        receipt: &mut Option<prompt::Receipt>,
    ) -> Result<(String, Usage)> {
        let Some(mut chain) = self.chain.clone() else {
            // A model the host does not chain ends the turn on its first failure.
            return match self
                .worker_turn(
                    state,
                    turn,
                    run,
                    buffer,
                    chat_state,
                    coord,
                    receipt,
                )
                .await
            {
                Err(error) => Err(match error.downcast_ref::<ProviderFailed>() {
                    // A private HTTPS endpoint's failures stay as private as its words.
                    Some(ProviderFailed(_)) if self.provider_https => {
                        "unsupported Octet fixture event final_result".into()
                    }
                    Some(ProviderFailed(report)) => {
                        let failure = fallback::Failure::read(report, std::time::SystemTime::now());
                        if !failure.started && failure.rejected {
                            rejection(report)
                        } else {
                            ModelUnavailable.into()
                        }
                    }
                    None => error,
                }),
                ok => ok,
            };
        };
        chain.current = None;
        let result = self
            .chain_turn(
                &mut chain,
                state,
                turn,
                run,
                buffer,
                chat_state,
                coord,
                receipt,
            )
            .await;
        // The next turn starts from the bot's own model again.
        let providers = polymux_settings::Store::open(&self.data.join("settings.json"))
            .map(|settings| settings.providers())
            .unwrap_or_default();
        if let Ok(own) = crate::model::Model::connection(
            &chain.key_dir,
            &providers,
            &chain.own.0,
            &chain.own.1,
            &chain.level,
            false,
        ) {
            let _ = self.retarget(own, chain.allow_keyless);
        }
        self.chain = Some(chain);
        result
    }

    async fn chain_turn(
        &mut self,
        chain: &mut crate::model::Chain,
        state: &State,
        turn: &TurnInput,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        coord: &mut coord::State,
        receipt: &mut Option<prompt::Receipt>,
    ) -> Result<(String, Usage)> {
        use fallback::{Failure, Retry};
        use std::time::SystemTime;
        use tokio::time::Instant as Clock;
        let health = fallback::health();
        let (cancel, _cancel_guard) = self.turns.track_run(&run.conversation_id, &run.id);
        let mut woken = health.subscribe();
        let profile = self.turn.clone();
        let mut next = turn.clone();
        // The first request of the turn is the turn's own submission; those after a failure resume it.
        let mut resumed = false;
        let mut rejected: Option<Box<dyn Error + Send + Sync>> = None;
        let mut waits = 0u32;
        loop {
            // Settings are read again at each pass, as Go's chain is.
            let providers =
                polymux_settings::Store::open(&self.data.join("settings.json"))?.providers();
            let epoch = health.providers(&fallback::fingerprint(&providers));
            let catalogue = fallback::catalogue(&providers);
            let own = (chain.own.0.as_str(), chain.own.1.as_str());
            if !crate::model::connected(&providers, own.0) {
                return Err(crate::model::Unconfigured::Missing.into());
            }
            let entries = fallback::stay(
                catalogue.chain(own, &chain.level, &chain.policy),
                chain.current.as_deref(),
            );
            let ids: Vec<String> = entries.iter().map(fallback::Entry::id).collect();
            let mut attempts = 0;
            for entry in &entries {
                let id = entry.id();
                let build = || {
                    crate::model::Model::connection(
                        &chain.key_dir,
                        &providers,
                        &entry.provider,
                        &entry.model,
                        &entry.level,
                        (entry.provider.as_str(), entry.model.as_str()) != own,
                    )
                };
                if build().is_err() {
                    continue;
                }
                if !health.claim(&id, epoch, entries.len() == 1 && waits == 0, Clock::now()) {
                    continue;
                }
                if attempts > 0 {
                    self.show_retry(state, run, attempts)?;
                }
                attempts += 1;
                // Said only once this model has replied, so a failed fallback never claims it answered.
                let notice = (entry.model != chain.own.1).then(|| {
                    self.switch_notice(
                        &providers,
                        chain,
                        entry,
                        health.limited(&format!("{}/{}", chain.own.0, chain.own.1)),
                    )
                });
                let (mut tries, mut waited) = (0u32, Duration::ZERO);
                let failure = loop {
                    self.retarget(build()?, chain.allow_keyless)?;
                    self.chain = Some(chain.clone());
                    // The worker takes the turn's profile; every attempt sends the same one.
                    self.turn = profile.clone();
                    self.resuming = resumed;
                    let attempt = self.worker_turn(
                        state,
                        &next,
                        run,
                        buffer,
                        chat_state,
                        coord,
                        receipt,
                    );
                    let outcome = tokio::select! {
                        outcome = attempt => outcome,
                        () = cancel.wait() => return Err("stopped".into()),
                    };
                    let error = match outcome {
                        Ok(done) => {
                            health.settle(&id, epoch, None, Clock::now());
                            chain.current = Some(id);
                            if let Some(notice) = notice {
                                self.show_notice(state, run, notice)?;
                            }
                            return Ok(done);
                        }
                        Err(error) => error,
                    };
                    let report = match error.downcast_ref::<ProviderFailed>() {
                        Some(ProviderFailed(report)) => report.clone(),
                        None => {
                            log!(
                                "level=WARN msg=\"model attempt failed\" model={id} error={:?}",
                                error.to_string()
                            );
                            return Err(error);
                        }
                    };
                    // A resumed request continues the saved conversation without another prompt.
                    resumed = true;
                    next = TurnInput {
                        create: false,
                        parts: None,
                        images: Vec::new(),
                        ..turn.clone()
                    };
                    let failure = Failure::read(&report, SystemTime::now());
                    log!(
                        "level=WARN msg=\"model attempt failed\" model={id} status={} error={:?}",
                        failure.status,
                        redacted(fallback::reason(&report))
                    );
                    if failure.started || failure.context_full {
                        break (report, failure);
                    }
                    let decision = fallback::retry(
                        &failure,
                        tries,
                        waited,
                        entries.len() > 1,
                        fallback::random_up_to,
                    );
                    let Retry::After(delay) = decision else {
                        break (report, failure);
                    };
                    tries += 1;
                    if !failure.transport {
                        waited += fallback::cap(failure.header_delay.max(delay));
                    }
                    self.show_retry(state, run, tries as usize)?;
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = cancel.wait() => return Err("stopped".into()),
                    }
                };
                let (report, failure) = failure;
                if failure.context_full {
                    // The transcript fills this model's window: nothing was sent, so it stays available.
                    health.release(&id, epoch);
                    continue;
                }
                let unused = !failure.started;
                if unused && failure.rejected {
                    health.release(&id, epoch);
                    rejected = Some(rejection(&report));
                    continue;
                }
                health.settle(&id, epoch, Some(&failure), Clock::now());
                if !unused {
                    return Err(ModelUnavailable.into());
                }
            }
            // Every model is down for now. Wait for one to come back rather than fail, unless nothing will clear by itself.
            if let Some(rejection) = rejected {
                return Err(rejection);
            }
            let Some(until) = health.resume_at(&ids, epoch, Clock::now()) else {
                break;
            };
            self.show_waiting(state, run)?;
            let delay = fallback::hold_delay(until, Clock::now());
            woken.borrow_and_update();
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                _ = woken.changed() => {}
                () = cancel.wait() => return Err("stopped".into()),
            }
            waits += 1;
        }
        if chain.policy.mode == "off" {
            Err(ModelUnavailable.into())
        } else {
            Err(NoProviders.into())
        }
    }

    /// Go's `notifyRetry`: the turn shows it is sending the request again.
    fn show_retry(&self, state: &State, run: &mut Run, attempt: usize) -> Result<()> {
        let _ = attempt;
        let mut store = state.lock().unwrap();
        store.run_note(run, "run.retrying", "Retrying\u{2026}")?;
        if run.activity != "generating" || run.summary != "Retrying\u{2026}" {
            run.activity = "generating".to_owned();
            run.summary = "Retrying\u{2026}".to_owned();
            store.run_event(run, "run.update")?;
        }
        Ok(())
    }

    fn show_waiting(&self, state: &State, run: &mut Run) -> Result<()> {
        const WAITING: &str = "Waiting for a model provider to be available";
        if run.activity == "generating" && run.summary == WAITING {
            return Ok(());
        }
        run.activity = "generating".to_owned();
        run.summary = WAITING.to_owned();
        state.lock().unwrap().run_event(run, "run.update")?;
        Ok(())
    }

    fn show_notice(&self, state: &State, run: &mut Run, notice: String) -> Result<()> {
        log!(
            "level=WARN msg=\"model switched\" run={} notice={notice:?}",
            run.id
        );
        run.notice = Some(notice);
        state.lock().unwrap().run_event(run, "run.update")?;
        Ok(())
    }

    /// What a switch tells the user: who was out and who replied instead.
    fn switch_notice(
        &self,
        providers: &[polymux_settings::Provider],
        chain: &crate::model::Chain,
        entry: &fallback::Entry,
        limited: bool,
    ) -> String {
        let label = |connection: &str| {
            providers
                .iter()
                .find(|p| {
                    polymux_providers::active(p)
                        .is_some_and(|cs| cs.iter().any(|c| c.id == connection))
                })
                .map(|p| {
                    let name = p.name.trim();
                    if name.is_empty() {
                        p.kind.clone()
                    } else {
                        name.to_owned()
                    }
                })
                .unwrap_or_else(|| connection.to_owned())
        };
        let named = |connection: &str, model: &str| {
            let kind = providers
                .iter()
                .find(|p| {
                    polymux_providers::active(p)
                        .is_some_and(|cs| cs.iter().any(|c| c.id == connection))
                })
                .map_or("", |p| p.kind.as_str());
            fallback::model_label(
                model,
                polymux_providers::catalogue::model_name(
                    polymux_providers::catalogue::builtin_id(kind),
                    model,
                ),
            )
        };
        let (from, to) = (
            named(&chain.own.0, &chain.own.1),
            named(&entry.provider, &entry.model),
        );
        let providers_named =
            (entry.provider != chain.own.0).then(|| (label(&chain.own.0), label(&entry.provider)));
        fallback::switch_notice(
            &from,
            &to,
            providers_named
                .as_ref()
                .map(|(was, now)| (was.as_str(), now.as_str())),
            limited,
        )
    }

    async fn dispatch_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        coord: &mut coord::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        // A guest turn offers no tools; a call it makes anyway runs nothing, before any gate or approval.
        if run.trigger == "guest" {
            return self.refused_tool(state, run, buffer, chat_state, call, GUEST_TOOLS.to_owned());
        }
        // Go refuses a call whose arguments are not a JSON object, naming what the model sent.
        if let Some(text) = call.arguments_text.as_deref() {
            let reason = jsonerr::arguments_error(text).unwrap_or_else(|| {
                format!("Unexpected token in JSON\n\nReceived arguments:\n{text}")
            });
            let message = format!("Invalid arguments for tool \"{}\": {reason}", call.name);
            return self.refused_tool(state, run, buffer, chat_state, call, message);
        }
        // Go checks a call's arguments against the tool's schema before anything runs, and runs the tool on the
        // coerced ones.
        let coerced;
        let call = match self
            .turn_schemas
            .get(&call.name)
            .filter(|_| run.status == "running" && self.definition.is_some())
            .map(|schema| validate::parse(&call.name, schema, call.args.get()))
        {
            Some(Err(message)) => {
                return self.refused_tool(state, run, buffer, chat_state, call, message);
            }
            Some(Ok(Some(arguments))) => {
                coerced = RawValue::from_string(arguments)?;
                ToolCall {
                    call_id: call.call_id,
                    name: call.name,
                    args: &coerced,
                    arguments_text: None,
                }
            }
            _ => call,
        };
        // Go's beforeTool runs for every tool the model calls but the codemode tool, whose nested calls it checks.
        let (effect, rewritten) = if run.status == "running" && call.name != codemode::TOOL {
            let gated = self.before_tool(state, run, coord, &call).await;
            gate::keep_waiting_status(state, run);
            match gated {
                Ok(gated) => gated,
                Err(blocked) => return Ok(blocked),
            }
        } else {
            (None, None)
        };
        // A `tool.before` hook's arguments run in place of the model's.
        let replaced;
        let call = match rewritten {
            Some(args) => {
                replaced = RawValue::from_string(args)?;
                ToolCall {
                    call_id: call.call_id,
                    name: call.name,
                    args: &replaced,
                    arguments_text: None,
                }
            }
            None => call,
        };
        let result = self
            .dispatch_checked(state, run, buffer, chat_state, coord, call)
            .await;
        gate::keep_waiting_status(state, run);
        if let Some(effect) = effect {
            effect.settle(
                result
                    .as_ref()
                    .map_or(true, |value| value["is_error"] == true),
            );
        }
        result
    }

    async fn dispatch_checked(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        coord: &mut coord::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        let finish_review =
            call.name == "finish_review" && run.status == "running" && run.trigger == "review";
        let chat_tool =
            run.status == "running" && self.definition.is_some() && chat_state.handles(&call.name);
        let core_tool = run.status == "running"
            && run.trigger != "review"
            && self.definition.is_some()
            && self.core_handles(&call.name);
        let secret_tool = run.status == "running"
            && run.trigger != "review"
            && self.definition.is_some()
            && tools::handles(&call.name);
        let device_tool = run.status == "running"
            && run.trigger != "review"
            && self.definition.is_some()
            && tools::device::allowed(&self.clients).contains(&call.name.as_str());
        let file_tool =
            run.status == "running" && run.trigger != "review" && self.offers(&call.name);
        let coord_tool = run.status == "running"
            && run.trigger != "review"
            && self.definition.is_some()
            && coordinate::HANDLED.contains(&call.name.as_str());
        let manage_tool = run.status == "running"
            && run.trigger != "review"
            && self.definition.is_some()
            && manage::handles(&call.name);
        let skill_tool = run.status == "running"
            && run.trigger != "review"
            && self.definition.is_some()
            && call.name == skills::READ_SKILL;
        let search_tool = run.status == "running"
            && run.trigger != "review"
            && self.definition.is_some()
            && call.name == tool_search::TOOL;
        let script_tool = run.status == "running"
            && run.trigger != "review"
            && self.definition.is_some()
            && call.name == codemode::TOOL
            && self.connections.offered();
        let reaction = self.request.fixture_reaction
            && call.name == REACTION_TOOL
            && call.call_id == "scripted-call"
            && run.status == "running"
            && run.trigger == "message"
            && run.agent_id == run.conversation_id;
        let image = self.approval.as_ref().filter(|_| {
            call.name == approval::TOOL
                && call.call_id == "scripted-call"
                && run.status == "running"
                && run.trigger == "message"
                && run.agent_id == run.conversation_id
        });
        if !(finish_review
            || chat_tool
            || core_tool
            || coord_tool
            || manage_tool
            || secret_tool
            || device_tool
            || file_tool
            || skill_tool
            || search_tool
            || script_tool
            || reaction
            || image.is_some()
            || call.allowed(self.request.fixture_effect))
            || (!finish_review
                && !chat_tool
                && !core_tool
                && !coord_tool
                && !manage_tool
                && !secret_tool
                && !device_tool
                && !file_tool
                && !skill_tool
                && !search_tool
                && !script_tool
                && (!run.tools.is_empty() || !buffer.text.is_empty()))
        {
            return Err("unsupported Octet fixture tool call".into());
        }
        if run.status == "running"
            && self.definition.is_some()
            && self.turn_pool.contains(&call.name)
        {
            return self.unavailable_tool(state, run, buffer, chat_state, call);
        }
        if search_tool {
            return self.search_tool(state, run, buffer, chat_state, call).await;
        }
        if script_tool {
            return self
                .codemode_tool(state, run, buffer, chat_state, coord, call)
                .await;
        }
        if skill_tool {
            return self.skill_tool(state, run, buffer, chat_state, call).await;
        }
        if chat_tool {
            return self.chat_tool(state, run, buffer, chat_state, call).await;
        }
        if core_tool {
            return self.core_tool(state, run, buffer, chat_state, call).await;
        }
        if secret_tool {
            return self.secret_tool(state, run, buffer, chat_state, call).await;
        }
        if device_tool {
            return self.device_tool(state, run, buffer, chat_state, call).await;
        }
        if file_tool {
            return self
                .workspace_tool(state, run, buffer, chat_state, call)
                .await;
        }
        if manage_tool {
            return self
                .manage_tool(state, run, buffer, chat_state, coord, call)
                .await;
        }
        if coord_tool {
            return self
                .coord_tool(state, run, buffer, chat_state, coord, call)
                .await;
        }
        let tool_idx = run.tools.len();
        let mut tool = ToolActivity {
            id: call.call_id,
            run_id: run.id.clone(),
            name: call.name,
            status: "running".to_owned(),
            summary: Some(String::new()),
            output: None,
        };
        {
            let mut store = state.lock().unwrap();
            run.activity = "tool".to_owned();
            run.summary = format!("Using {}", tool.name);
            run.tool_id = Some(tool.id.clone());
            run.tools.push(tool.clone());
            store.run_tool_event(run, "tool.start", &tool)?;
            if image.is_none() && !finish_review {
                buffer.message.parts.get_or_insert_default().push(Part {
                    kind: "tool".to_owned(),
                    name: Some(tool.name.clone()),
                    ..Default::default()
                });
                let event = reply_event("message.tool_call", &buffer.message, None);
                buffer.message =
                    store.append_message(event, std::mem::take(&mut buffer.message))?;
            }
            if self.request.fixture_effect_ledger {
                store.begin_effect(&run.id, &tool.id, &tool.name, call.args.get().as_bytes())?;
            }
        }
        let mut reserved = self.request.fixture_effect_ledger;
        let result = if finish_review {
            #[derive(Deserialize)]
            struct ReviewArgs {
                notify: bool,
                #[serde(default)]
                text: String,
            }
            match serde_json::from_str::<ReviewArgs>(call.args.get()) {
                Err(err) => Err(err.into()),
                Ok(args) => {
                    let text = args.text.trim();
                    if text.len() > 4096 || (args.notify && text.is_empty()) {
                        Err("invalid review notice".into())
                    } else {
                        self.review_notice = Some(if args.notify {
                            text.to_owned()
                        } else {
                            String::new()
                        });
                        Ok("Review finished".to_owned())
                    }
                }
            }
        } else if let Some(client) = image {
            match media::Input::parse(call.args) {
                Err(err) => Err(err),
                Ok(input) => match client.approve(state, run, &tool.id, call.args).await {
                    Err(err) => Err(err),
                    Ok(()) => {
                        state.lock().unwrap().begin_effect(
                            &run.id,
                            &tool.id,
                            &tool.name,
                            call.args.get().as_bytes(),
                        )?;
                        reserved = true;
                        let root = self.sessions.parent().ok_or("missing fixture directory")?;
                        media::generate(
                            client,
                            root,
                            state,
                            run,
                            &mut buffer.message,
                            &tool.id,
                            input,
                        )
                        .await
                    }
                },
            }
        } else if reaction {
            react(state, run, call.args)
        } else {
            let root = self.sessions.parent().ok_or("missing fixture directory")?;
            let effect = write_effect(&root.join("effects"));
            if effect.is_ok() && self.request.fixture_effect_pause {
                std::future::pending::<()>().await;
            }
            effect
                .map(|()| "effect-ok".into())
                .map_err(|_| "fixture effect could not be written".into())
        };
        let failed = result.is_err();
        tool.status = if failed { "failed" } else { "completed" }.to_owned();
        tool.output = Some(String::new());
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        run.tools[tool_idx] = tool.clone();
        let mut store = state.lock().unwrap();
        if reserved {
            store.end_effect(&run.id, &tool.id, failed)?;
        }
        store.run_tool_event(run, "tool.done", &tool)?;
        // A roster turn reads Go's harness block around a failure; the fixture turns keep the bare text.
        let roster = self.definition.is_some();
        Ok(json!({
            "type": "tool_result", "call_id": tool.id,
            "content": result.unwrap_or_else(|err| if roster { error_text(&*err) } else { err.to_string() }),
            "is_error": failed,
        }))
    }

    /// Runs one of the four chat tools, mirroring Go's stream bookkeeping:
    /// `set_status` reports a tool.start and no row, while the others keep a
    /// tool row with their excerpt, and `react_to_message` leaves a chip.
    async fn chat_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        // Go's `stream.endStep` keeps text written before a work tool, and
        // its `beforeTool` ends a reply burst for every tool that reports a
        // chip: `react_to_message` lets the final text through again.
        let mut step = std::mem::take(&mut buffer.step);
        chat_state.end_step(&mut step, &call.name);
        let status = call.name == chat::STATUS;
        if !status && call.name == chat::REACT {
            chat_state.spoke = false;
            chat_state.bubbles = 0;
            chat_state.wall_bounced = false;
        }
        let tool = ToolActivity {
            id: call.call_id,
            run_id: run.id.clone(),
            name: call.name.clone(),
            status: "running".to_owned(),
            summary: Some(String::new()),
            output: None,
        };
        {
            let mut store = state.lock().unwrap();
            if !status {
                run.activity = "tool".to_owned();
                run.summary = format!("Using {}", tool.name);
                run.tool_id = Some(tool.id.clone());
                run.tools.push(tool.clone());
            }
            store.run_tool_event(run, "tool.start", &tool)?;
            if !status && call.name == chat::REACT {
                buffer.message.parts.get_or_insert_default().push(Part {
                    kind: "tool".to_owned(),
                    name: Some(tool.name.clone()),
                    ..Default::default()
                });
                let event = reply_event("message.tool_call", &buffer.message, None);
                buffer.message =
                    store.append_message(event, std::mem::take(&mut buffer.message))?;
            }
        }
        // Plugins may reword the message before it is posted.
        let reworded = outgoing::reword(state, run, &tool.name, call.args).await;
        let args = reworded.as_deref().unwrap_or(call.args);
        let result = {
            let mut store = state.lock().unwrap();
            chat::execute(&mut store, run, chat_state, &tool.id, &tool.name, args)
        };
        if status {
            return Ok(tool_result(&tool.id, result));
        }
        let failed = result.is_err();
        let mut done = tool.clone();
        done.status = if failed { "failed" } else { "completed" }.to_owned();
        done.output = Some(
            result
                .as_deref()
                .map(|text| excerpt(text))
                .unwrap_or_default(),
        );
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        let last = run.tools.len() - 1;
        run.tools[last] = done.clone();
        let mut store = state.lock().unwrap();
        store.run_tool_event(run, "tool.done", &done)?;
        Ok(tool_result(&tool.id, result))
    }
}

impl Runtime {
    /// Whether a declared core tool can run in this turn.
    fn core_handles(&self, name: &str) -> bool {
        core::handles(name)
    }

    /// Go's `hasModels`: some enabled provider offers a chat model that is on.
    fn has_models(&self) -> bool {
        let Ok(settings) = polymux_settings::Store::open(&self.data.join("settings.json")) else {
            return false;
        };
        settings.providers().iter().any(|provider| {
            manage::team::provider_usable(provider)
                && provider
                    .models
                    .0
                    .iter()
                    .flatten()
                    .any(|model| model.enabled && manage::team::model_chat(model))
        })
    }

    /// Runs one coordination tool with the same tool-row and chip bookkeeping as
    /// a core tool, plus Go's sequential-tool `Terminate` for `checkpoint`.
    async fn coord_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        coord: &mut coord::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        let mut step = std::mem::take(&mut buffer.step);
        chat_state.end_step(&mut step, &call.name);
        let tool = ToolActivity {
            id: call.call_id,
            run_id: run.id.clone(),
            name: call.name.clone(),
            status: "running".to_owned(),
            summary: Some(String::new()),
            output: None,
        };
        {
            let mut store = state.lock().unwrap();
            run.activity = "tool".to_owned();
            run.summary = format!("Using {}", tool.name);
            run.tool_id = Some(tool.id.clone());
            run.tools.push(tool.clone());
            store.run_tool_event(run, "tool.start", &tool)?;
            buffer.message.parts.get_or_insert_default().push(Part {
                kind: "tool".to_owned(),
                name: Some(tool.name.clone()),
                ..Default::default()
            });
            let event = reply_event("message.tool_call", &buffer.message, None);
            buffer.message = store.append_message(event, std::mem::take(&mut buffer.message))?;
        }
        // The registry lookup happens before the turn locks the store.
        let prepared = if call.name == coordinate::TASK {
            self.prepare(call.args).await
        } else {
            external::Prepared::default()
        };
        let result = {
            let mut store = state.lock().unwrap();
            coord::execute(
                &mut store, run, coord, &tool.id, &tool.name, call.args, &prepared,
            )
        };
        let failed = result.is_err();
        let mut done = tool.clone();
        done.status = if failed { "failed" } else { "completed" }.to_owned();
        done.output = Some(
            result
                .as_deref()
                .map(|text| excerpt(text))
                .unwrap_or_default(),
        );
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        let last = run.tools.len() - 1;
        run.tools[last] = done.clone();
        let mut store = state.lock().unwrap();
        store.run_tool_event(run, "tool.done", &done)?;
        // Go's checkpoint tool terminates the stage: no further tools can run.
        let terminate =
            !failed && call.name == coordinate::MANAGE_TASKS && coord.checkpoint.is_some();
        Ok(tool_result_with(&tool.id, result, terminate))
    }

    /// Runs one secret or vault tool, reporting a tool row and a chip like the
    /// other work tools. A credential card is quiet, since the card is the result.
    async fn secret_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        let mut step = std::mem::take(&mut buffer.step);
        chat_state.end_step(&mut step, &call.name);
        let tool = ToolActivity {
            id: call.call_id,
            run_id: run.id.clone(),
            name: call.name.clone(),
            status: "running".to_owned(),
            summary: Some(String::new()),
            output: None,
        };
        {
            let mut store = state.lock().unwrap();
            run.activity = "tool".to_owned();
            run.summary = format!("Using {}", tool.name);
            run.tool_id = Some(tool.id.clone());
            run.tools.push(tool.clone());
            store.run_tool_event(run, "tool.start", &tool)?;
            if !quiet_tool(&call.name) {
                buffer.message.parts.get_or_insert_default().push(Part {
                    kind: "tool".to_owned(),
                    name: Some(tool.name.clone()),
                    ..Default::default()
                });
                let event = reply_event("message.tool_call", &buffer.message, None);
                buffer.message =
                    store.append_message(event, std::mem::take(&mut buffer.message))?;
            }
        }
        let result = {
            let mut caller = tools::Tools {
                state: state.clone(),
                run,
                access: &self.tools,
                cwd: self.data.join("agents").join(&run.agent_id),
                posted: 0,
            };
            let result = caller.execute(&tool.id, &tool.name, call.args).await;
            chat_state.posts += caller.posted;
            result
        };
        let failed = result.is_err();
        let mut done = tool.clone();
        done.status = if failed { "failed" } else { "completed" }.to_owned();
        done.output = Some(
            result
                .as_deref()
                .map(|text| excerpt(text))
                .unwrap_or_default(),
        );
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        let last = run.tools.len() - 1;
        run.tools[last] = done.clone();
        let mut store = state.lock().unwrap();
        store.run_tool_event(run, "tool.done", &done)?;
        Ok(tool_result(&tool.id, result))
    }

    /// Runs one device tool, relaying the call to the paired device that
    /// allows it. Go records an effect before an external tool runs.
    async fn device_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        let mut step = std::mem::take(&mut buffer.step);
        chat_state.end_step(&mut step, &call.name);
        let tool = ToolActivity {
            id: call.call_id,
            run_id: run.id.clone(),
            name: call.name.clone(),
            status: "running".to_owned(),
            summary: Some(String::new()),
            output: None,
        };
        let external = tools::device::external(&call.name);
        {
            let mut store = state.lock().unwrap();
            run.activity = "tool".to_owned();
            run.summary = format!("Using {}", tool.name);
            run.tool_id = Some(tool.id.clone());
            run.tools.push(tool.clone());
            store.run_tool_event(run, "tool.start", &tool)?;
            buffer.message.parts.get_or_insert_default().push(Part {
                kind: "tool".to_owned(),
                name: Some(tool.name.clone()),
                ..Default::default()
            });
            let event = reply_event("message.tool_call", &buffer.message, None);
            buffer.message = store.append_message(event, std::mem::take(&mut buffer.message))?;
            if external {
                store.begin_effect(&run.id, &tool.id, &tool.name, call.args.get().as_bytes())?;
            }
        }
        let result = {
            let mut caller = tools::device::Tools {
                clients: &self.clients,
                auth: self.auth.as_ref(),
                device: &self.device,
            };
            caller.execute(&tool.name, call.args).await
        };
        let failed = result.is_err();
        let mut done = tool.clone();
        done.status = if failed { "failed" } else { "completed" }.to_owned();
        done.output = Some(
            result
                .as_deref()
                .map(|text| excerpt(text))
                .unwrap_or_default(),
        );
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        let last = run.tools.len() - 1;
        run.tools[last] = done.clone();
        let mut store = state.lock().unwrap();
        if external {
            store.end_effect(&run.id, &tool.id, failed)?;
        }
        store.run_tool_event(run, "tool.done", &done)?;
        Ok(tool_result(&tool.id, result))
    }

    /// Whether the bot configured this file or shell tool.
    fn offers(&self, name: &str) -> bool {
        tools::workspace::handles(name)
            && self
                .definition
                .as_ref()
                .is_some_and(|definition| definition.tools.iter().any(|tool| tool == name))
    }

    /// Go's `Ensure` call before a session opens: the turn's own checkout of the
    /// bot's workspace, none for an introduction or a bot without a workspace.
    ///
    /// Go prepares it only when a session opens: a conversation's later turns
    /// reuse the open session while its definition is unchanged, and an isolated
    /// turn or an introduction never keeps one.
    async fn prepare_worktree(
        &mut self,
        state: &State,
        agent: &str,
        scope: &str,
        stop: &str,
        run_id: &str,
        intro: bool,
        isolated: bool,
    ) -> Result<()> {
        self.worktree = None;
        self.pending_open = None;
        // Go resolves the MCP scope before it looks at the session: an enabled binding that
        // names nothing fails the turn, and opens nothing. A session whose own connections
        // are unchanged stays open; one that differs, and an introduction's, is closed.
        if let Some(local) = crate::serve::agents_api::unknown_binding(state, agent) {
            if intro || isolated {
                if intro {
                    worktree::closed(agent, scope);
                    codemode_turn::close_session(agent, scope).await;
                }
            } else {
                let (fingerprint, _) = self.definition_fingerprint_for(state, agent, Some(local));
                if worktree::open_session(agent, scope, &fingerprint).is_none() {
                    worktree::closed(agent, scope);
                }
                codemode_turn::keep_or_close(agent, scope, &fingerprint).await;
            }
            return Err(MCP_UNKNOWN.into());
        }
        let workspace = self
            .definition
            .as_ref()
            .map(|definition| definition.workspace.clone())
            .unwrap_or_default();
        if intro {
            worktree::closed(agent, scope);
        }
        if intro || workspace.is_empty() {
            return Ok(());
        }
        let keep = !isolated;
        let (fingerprint, servers) = self.definition_fingerprint(state, agent);
        if keep && let Some(checkout) = worktree::open_session(agent, scope, &fingerprint) {
            self.worktree = Some(checkout);
            return Ok(());
        }
        worktree::closed(agent, scope);
        // A thread Stop or a run cancel reaches a checkout that is still being prepared.
        let (cancel, _guard) = self.turns.track_run(stop, run_id);
        let checkout = worktree::ensure(
            self.data.clone(),
            workspace,
            agent.to_owned(),
            scope.to_owned(),
            &cancel,
        )
        .await?;
        self.worktree = Some(checkout);
        // The session opens once its connections answer (Go's session health check), which the
        // connections of this turn decide.
        if keep && let Some(checkout) = &self.worktree {
            self.pending_open = Some((
                agent.to_owned(),
                scope.to_owned(),
                fingerprint,
                checkout.clone(),
            ));
        }
        let _ = servers;
        Ok(())
    }

    /// What Go compares to decide an open session is still current: the bot's
    /// revision, the model it runs on, the MCP scope the bot sees and the
    /// connections the devices allow. The connections come back with it, for the
    /// health check of a session that opens.
    fn definition_fingerprint(
        &self,
        state: &State,
        agent: &str,
    ) -> (String, Vec<polymux_store::McpServer>) {
        self.definition_fingerprint_for(
            state,
            agent,
            crate::serve::agents_api::effective_mcp(state, agent),
        )
    }

    fn definition_fingerprint_for(
        &self,
        _state: &State,
        agent: &str,
        servers: Option<Vec<polymux_store::McpServer>>,
    ) -> (String, Vec<polymux_store::McpServer>) {
        let Some(definition) = &self.definition else {
            return (String::new(), Vec::new());
        };
        let scope = serde_json::to_string(&servers).unwrap_or_default();
        let fingerprint = format!(
            "{}\u{0}{}\u{0}{}\u{0}{}",
            polymux_store::session_revision(agent),
            self.model,
            scope,
            self.clients.allowed().join(","),
        );
        (fingerprint, servers.unwrap_or_default())
    }

    /// Go's `workingDir` over `AgentDir`: the folder a bot's tools work in.
    /// A named workspace is used as it stands; without one the bot gets its own
    /// folder under the data directory, created like Go's session does.
    fn workspace_dir(&self) -> Result<PathBuf> {
        let definition = self.definition.as_ref().ok_or("missing bot definition")?;
        if let Some(worktree) = &self.worktree {
            return Ok(worktree.clone());
        }
        if !definition.workspace.is_empty() {
            return Ok(PathBuf::from(&definition.workspace));
        }
        let dir = self.data.join("agents").join(definition.agent.id());
        if !dir.is_dir() {
            fs::create_dir_all(&dir)?;
            #[cfg(unix)]
            {
                let _ = crate::sys::set_mode(&dir, 0o700);
            }
        }
        Ok(dir)
    }

    /// Runs one file or shell tool, reporting a tool row and a chip like the
    /// other work tools.
    async fn workspace_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        let mut step = std::mem::take(&mut buffer.step);
        chat_state.end_step(&mut step, &call.name);
        let tool = ToolActivity {
            id: call.call_id,
            run_id: run.id.clone(),
            name: call.name.clone(),
            status: "running".to_owned(),
            summary: Some(brief(&call.name, call.args)),
            output: None,
        };
        {
            let mut store = state.lock().unwrap();
            run.activity = "tool".to_owned();
            run.summary = format!("Using {}", tool.name);
            run.tool_id = Some(tool.id.clone());
            run.tools.push(tool.clone());
            store.run_tool_event(run, "tool.start", &tool)?;
            buffer.message.parts.get_or_insert_default().push(Part {
                kind: "tool".to_owned(),
                name: Some(tool.name.clone()),
                ..Default::default()
            });
            let event = reply_event("message.tool_call", &buffer.message, None);
            buffer.message = store.append_message(event, std::mem::take(&mut buffer.message))?;
        }
        let result = {
            let cwd = match self.workspace_dir() {
                Ok(cwd) => cwd,
                Err(error) => {
                    let failed = Err(error.to_string().into());
                    return self.close_tool(state, run, tool, failed, Vec::new());
                }
            };
            let agent = self
                .definition
                .as_ref()
                .map(|definition| definition.agent.id().to_owned())
                .unwrap_or_default();
            let caller = tools::workspace::Tools {
                state: state.clone(),
                cwd,
                turns: self.turns.clone(),
                thread: &run.conversation_id,
                agent: &agent,
                env: self.shell.values(&agent),
                vision: self.image_input,
                run: Some(&run.id),
                call: &tool.id,
            };
            caller.execute(&tool.name, call.args).await
        };
        let (result, images) = match result {
            Ok(reply) => (Ok(reply.text), reply.images),
            Err(error) => (Err(error), Vec::new()),
        };
        self.close_tool(state, run, tool, result, images)
    }

    /// Records a file or shell tool's outcome on its row, as Go's stream does.
    fn close_tool(
        &self,
        state: &State,
        run: &mut Run,
        tool: ToolActivity,
        result: Result<String>,
        images: Vec<tools::workspace::Image>,
    ) -> Result<Value> {
        let failed = result.is_err();
        let mut done = tool.clone();
        done.status = if failed { "failed" } else { "completed" }.to_owned();
        done.output = Some(
            result
                .as_deref()
                .map(|text| excerpt(text))
                .unwrap_or_default(),
        );
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        let last = run.tools.len() - 1;
        run.tools[last] = done.clone();
        let mut store = state.lock().unwrap();
        store.run_tool_event(run, "tool.done", &done)?;
        let mut frame = tool_result(&tool.id, result);
        if !images.is_empty() {
            frame["images"] = images
                .iter()
                .map(|image| json!({"mime_type": image.mime, "data": image.data}))
                .collect();
        }
        Ok(frame)
    }

    /// Runs one management or output tool, mirroring Go's stream bookkeeping.
    /// The card's `show_html` reports its own render activity like Go does.
    async fn manage_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        coord: &mut coord::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        let mut step = std::mem::take(&mut buffer.step);
        chat_state.end_step(&mut step, &call.name);
        // Go records these tools' effects before they run.
        let external = matches!(
            call.name.as_str(),
            manage::schema::MANAGE_INTEGRATIONS
                | manage::schema::INSTALL_PLUGIN
                | manage::schema::GENERATE_IMAGE
                | manage::schema::GENERATE_VIDEO
        );
        let tool = ToolActivity {
            id: call.call_id,
            run_id: run.id.clone(),
            name: call.name.clone(),
            status: "running".to_owned(),
            summary: Some(String::new()),
            output: None,
        };
        {
            let mut store = state.lock().unwrap();
            run.activity = "tool".to_owned();
            run.summary = format!("Using {}", tool.name);
            if call.name == manage::schema::SHOW_HTML {
                run.activity = "rendering".to_owned();
                run.summary = "Preparing visual card".to_owned();
            }
            run.tool_id = Some(tool.id.clone());
            run.tools.push(tool.clone());
            store.run_tool_event(run, "tool.start", &tool)?;
            // Quiet tools report their own results, so the reply shows no chip.
            if !quiet_tool(&call.name) {
                buffer.message.parts.get_or_insert_default().push(Part {
                    kind: "tool".to_owned(),
                    name: Some(tool.name.clone()),
                    ..Default::default()
                });
                let event = reply_event("message.tool_call", &buffer.message, None);
                buffer.message =
                    store.append_message(event, std::mem::take(&mut buffer.message))?;
            }
            if external {
                store.begin_effect(&run.id, &tool.id, &tool.name, call.args.get().as_bytes())?;
            }
        }
        let mut posted = 0usize;
        let media = match call.name.as_str() {
            manage::schema::GENERATE_IMAGE => Some("image"),
            manage::schema::GENERATE_VIDEO => Some("video"),
            _ => None,
        };
        let result = if let Some(kind) = media {
            // The provider call runs outside the store lock, which a slow provider would hold.
            let env = crate::generate::Env {
                data: self.data.clone(),
                secrets: self.tools.secrets(),
                state: state.clone(),
            };
            let mut sink = ReplySink {
                state,
                reply: &mut buffer.message,
            };
            let message = sink.reply.id.clone();
            crate::generate::execute(
                &env,
                &mut sink,
                kind,
                &run.agent_id,
                &run.conversation_id,
                &message,
                &tool.id,
                call.args.get(),
            )
            .await
        } else {
            let mut store = state.lock().unwrap();
            let data = self.data.clone();
            let cwd = self.data.join("agents").join(&run.agent_id);
            let mut manage = manage::Manage {
                store: &mut store,
                run,
                reply: &mut buffer.message,
                data: &data,
                cwd: &cwd,
                removals: &mut self.removals,
                group_allowed: run.trigger != "created"
                    && coord.handoff.is_none()
                    && coord.checkpoint.is_none(),
                reload: &mut self.reload,
                posted: &mut posted,
            };
            manage.execute(&tool.id, &tool.name, call.args)
        };
        let failed = result.is_err();
        if posted > 0 {
            chat_state.posts += posted;
            chat_state.spoke = true;
        }
        if external {
            state
                .lock()
                .unwrap()
                .end_effect(&run.id, &tool.id, failed)?;
        }
        let mut done = tool.clone();
        done.status = if failed { "failed" } else { "completed" }.to_owned();
        // A failure that is itself a result (Go's `IsError` text) keeps its text as the output.
        done.output = Some(match &result {
            Ok(text) => excerpt(text),
            Err(err) => err
                .downcast_ref::<tools::output::Rendered>()
                .map(|rendered| excerpt(&rendered.0))
                .unwrap_or_default(),
        });
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        let last = run.tools.len() - 1;
        run.tools[last] = done.clone();
        let mut store = state.lock().unwrap();
        store.run_tool_event(run, "tool.done", &done)?;
        Ok(tool_result(&tool.id, result))
    }

    /// Go refuses a deferred tool the model has not loaded with `tool_search`: the run only
    /// reports the failed tool, with no start and no chip.
    fn unavailable_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        let message = format!("Tool {} is not available", call.name);
        self.refused_tool(state, run, buffer, chat_state, call, message)
    }

    /// A call the harness refuses before it runs: the run only reports the failed tool.
    fn refused_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call: ToolCall<'_>,
        message: String,
    ) -> Result<Value> {
        if call.name == "set_status" {
            // Go's stream ignores the end of a status call: no row and no event.
            return Ok(tool_result(&call.call_id, Err(message.into())));
        }
        let id = call.call_id.clone();
        self.record_refusal(state, run, buffer, chat_state, call.call_id, &call.name)?;
        Ok(tool_result(&id, Err(message.into())))
    }

    /// The row Go's stream keeps for a call it refused: a failed tool and no start.
    fn record_refusal(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call_id: String,
        name: &str,
    ) -> Result<()> {
        let mut step = std::mem::take(&mut buffer.step);
        chat_state.end_step(&mut step, name);
        let done = ToolActivity {
            id: call_id,
            run_id: run.id.clone(),
            name: name.to_owned(),
            status: "failed".to_owned(),
            summary: None,
            output: Some(String::new()),
        };
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        run.tools.push(done.clone());
        state
            .lock()
            .unwrap()
            .run_tool_event(run, "tool.done", &done)?;
        Ok(())
    }

    /// Go's `userZone`: the sending device's zone, else the last used device's.
    fn user_zone(&self) -> String {
        self.zone.clone()
    }

    /// Erases the bots a turn's `delete_agent` scheduled, as Go's work loop does.
    fn erase_removals(&mut self, store: &mut Store) {
        let removals = std::mem::take(&mut self.removals);
        for id in removals {
            for thread in store.agent_threads(&id).unwrap_or_default() {
                self.turns.halt(&thread);
            }
            let workspace = store
                .stored_definition(&id)
                .ok()
                .flatten()
                .map(|definition| definition.workspace)
                .unwrap_or_default();
            let groups = store.agent_threads(&id).unwrap_or_default();
            if store.delete_agent(&id).is_err() {
                continue;
            }
            let emptied: Vec<String> = groups
                .into_iter()
                .filter(|group| *group != id && !store.has_thread(group).unwrap_or(true))
                .collect();
            // Git can wait on a slow fetch holding the checkout lock, so the store
            // lock is not held for it.
            let data = self.data.clone();
            let agent = id.clone();
            std::thread::spawn(move || worktree::retire_agent(&data, &workspace, &agent, &emptied));
            // The bot's durable memory goes with it, as Go's memory.Delete does.
            let _ = shared_memory(&self.data.join("memory"))
                .lock()
                .unwrap()
                .delete(&id);
        }
    }

    /// Runs one `read_skill` call, reporting a tool row and chip like Go's
    /// `read_skill` tool.
    async fn skill_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        let configured = self
            .definition
            .as_ref()
            .map(|definition| definition.skills.clone())
            .unwrap_or_default();
        self.lookup_tool(state, run, buffer, chat_state, call, |args| {
            skills::execute(args, &configured)
        })
        .await
    }

    /// Runs one `tool_search` call, reporting a tool row and chip like Go's.
    async fn search_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        let pool = self.turn_pool.clone();
        let mut found = Vec::new();
        let mut reply = self
            .lookup_tool(state, run, buffer, chat_state, call, |args| {
                let text = tool_search::execute(args, &pool)?;
                found = loaded_names(&text);
                Ok(text)
            })
            .await?;
        if !found.is_empty() {
            // What a search finds stays on the conversation's list, as in Go, and the
            // worker offers it from the next request.
            if let Some(path) = &self.loaded_path {
                let mut loaded = read_loaded(path);
                for name in &found {
                    if !loaded.contains(name) {
                        loaded.push(name.clone());
                    }
                }
                write_loaded(path, &loaded)?;
            }
            self.turn_names.retain(|name| !found.contains(name));
            self.turn_pool.remove(&found);
            reply["add_tools"] = json!(found);
        }
        Ok(reply)
    }

    /// Shared bookkeeping for the tools that only report text: a tool row, its
    /// bounded excerpt and a chip in the reply.
    async fn lookup_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call: ToolCall<'_>,
        run_tool: impl FnOnce(&RawValue) -> Result<String>,
    ) -> Result<Value> {
        let mut step = std::mem::take(&mut buffer.step);
        chat_state.end_step(&mut step, &call.name);
        let tool = ToolActivity {
            id: call.call_id,
            run_id: run.id.clone(),
            name: call.name.clone(),
            status: "running".to_owned(),
            summary: Some(String::new()),
            output: None,
        };
        {
            let mut store = state.lock().unwrap();
            run.activity = "tool".to_owned();
            run.summary = format!("Using {}", tool.name);
            run.tool_id = Some(tool.id.clone());
            run.tools.push(tool.clone());
            store.run_tool_event(run, "tool.start", &tool)?;
            buffer.message.parts.get_or_insert_default().push(Part {
                kind: "tool".to_owned(),
                name: Some(tool.name.clone()),
                ..Default::default()
            });
            let event = reply_event("message.tool_call", &buffer.message, None);
            buffer.message = store.append_message(event, std::mem::take(&mut buffer.message))?;
        }
        let result = run_tool(call.args);
        let failed = result.is_err();
        let mut done = tool.clone();
        done.status = if failed { "failed" } else { "completed" }.to_owned();
        done.output = Some(
            result
                .as_deref()
                .map(|text| excerpt(text))
                .unwrap_or_default(),
        );
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        let last = run.tools.len() - 1;
        run.tools[last] = done.clone();
        let mut store = state.lock().unwrap();
        store.run_tool_event(run, "tool.done", &done)?;
        Ok(tool_result(&tool.id, result))
    }

    /// Runs one core tool, mirroring Go's stream bookkeeping: a tool row with
    /// its bounded excerpt, and a chip in the reply.
    async fn core_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        // Go's `stream.endStep` keeps text written before a work tool.
        let mut step = std::mem::take(&mut buffer.step);
        chat_state.end_step(&mut step, &call.name);
        let tool = ToolActivity {
            id: call.call_id,
            run_id: run.id.clone(),
            name: call.name.clone(),
            status: "running".to_owned(),
            summary: Some(String::new()),
            output: None,
        };
        {
            let mut store = state.lock().unwrap();
            run.activity = "tool".to_owned();
            run.summary = format!("Using {}", tool.name);
            run.tool_id = Some(tool.id.clone());
            run.tools.push(tool.clone());
            store.run_tool_event(run, "tool.start", &tool)?;
            buffer.message.parts.get_or_insert_default().push(Part {
                kind: "tool".to_owned(),
                name: Some(tool.name.clone()),
                ..Default::default()
            });
            let event = reply_event("message.tool_call", &buffer.message, None);
            buffer.message = store.append_message(event, std::mem::take(&mut buffer.message))?;
        }
        let embedding = core::history_embedding(&tool.name, call.args).await;
        let result = {
            let zone = self.user_zone();
            let mut store = state.lock().unwrap();
            let mut memory = self.memory.lock().unwrap();
            let mut tool_core = core::Core {
                store: &mut store,
                memory: &mut memory,
                run,
                waits: &mut chat_state.waits,
                message_seq: chat_state.trigger_seq,
                zone,
                turns: &self.turns,
                embedding,
            };
            tool_core.execute(&tool.id, &tool.name, call.args)
        };
        let failed = result.is_err();
        let mut done = tool.clone();
        done.status = if failed { "failed" } else { "completed" }.to_owned();
        done.output = Some(
            result
                .as_deref()
                .map(|text| excerpt(text))
                .unwrap_or_default(),
        );
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        let last = run.tools.len() - 1;
        run.tools[last] = done.clone();
        let mut store = state.lock().unwrap();
        store.run_tool_event(run, "tool.done", &done)?;
        Ok(tool_result(&tool.id, result))
    }
}
/// What the model reads for a failed tool: Go's `<harness>` block around the error, unless the
/// tool already rendered its own text.
fn error_text(err: &(dyn std::error::Error + Send + Sync + 'static)) -> String {
    if err.is::<tools::output::Rendered>() {
        err.to_string()
    } else {
        tools::output::render(
            "",
            &[tools::output::Diagnostic::new("error", err.to_string())],
        )
    }
}

fn tool_result(call_id: &str, result: Result<String>) -> Value {
    tool_result_with(call_id, result, false)
}

/// Go's `AgentToolResult`: the worker frame also carries `Terminate`.
fn tool_result_with(call_id: &str, result: Result<String>, terminate: bool) -> Value {
    let failed = result.is_err();
    json!({
        "type": "tool_result", "call_id": call_id,
        "content": result.unwrap_or_else(|err| error_text(&*err)),
        "is_error": failed,
        "terminate": terminate,
    })
}

/// Attaches generated media to a turn's live reply, taking the store lock only for each step.
struct ReplySink<'a> {
    state: &'a State,
    reply: &'a mut Message,
}

impl output::Sink for ReplySink<'_> {
    fn find(&mut self, id: &str) -> Option<(polymux_store::Attachment, String)> {
        self.state.lock().unwrap().attachment(id).ok()
    }

    fn publish(&mut self, attachment: polymux_store::Attachment, path: &str) -> Result<()> {
        output::publish(
            &mut self.state.lock().unwrap(),
            self.reply,
            attachment,
            path,
        )
    }
}

/// Go's `quietTools`: tools that report their own results, so the reply shows no chip.
fn quiet_tool(name: &str) -> bool {
    matches!(
        name,
        manage::schema::SHOW_HTML
            | manage::schema::ATTACH_FILE
            | manage::schema::GENERATE_IMAGE
            | manage::schema::GENERATE_VIDEO
            | chat::SEND
            | chat::ASK
            | chat::STATUS
            | tools::REQUEST_SECRET
    )
}

/// Go's `bounded`: cut to a byte limit, then back to a character boundary.
fn bounded(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Go's `toolSummary`: the argument a tool's chat row shows, clipped to 200.
fn brief(name: &str, args: &RawValue) -> String {
    let Ok(fields) = serde_json::from_str::<serde_json::Map<String, Value>>(args.get()) else {
        return String::new();
    };
    let keys: &[&str] = match name {
        "bash" | "shell" => &["command"],
        "read" | "write" | "edit" | "ls" => &["path"],
        "find" => &["path", "pattern"],
        _ => &[],
    };
    for key in keys {
        if let Some(Value::String(value)) = fields.get(*key)
            && !value.is_empty()
        {
            return clip(value, 200);
        }
    }
    String::new()
}

/// Go's `clip`: a byte limit on a character boundary, marked with an ellipsis.
fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = (limit - 3).min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn review_tool_schema() -> Value {
    json!({
        "name": "finish_review",
        "description": "End this review quietly with notify=false, or deliver one concise useful new finding/next step with notify=true and text. Never send a generic check-in or an acknowledgement.",
        "parameters": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "notify": {"type": "boolean"},
                "text": {"type": "string", "maxLength": 4096}
            },
            "required": ["notify"]
        }
    })
}

fn quote(reply: &ReplyContext) -> Result<String> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Quote<'a> {
        #[serde(rename = "messageID", skip_serializing_if = "str::is_empty")]
        message_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        part_index: Option<i64>,
        role: &'a str,
        text: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        attachment: Option<&'a str>,
        #[serde(rename = "attachmentID", skip_serializing_if = "Option::is_none")]
        attachment_id: Option<&'a str>,
    }
    let data = polymux_settings::to_json(&Quote {
        message_id: &reply.message_id,
        part_index: reply.part_index,
        role: &reply.role,
        text: &reply.text,
        attachment: reply.attachment.as_ref().map(|file| file.name.as_str()),
        attachment_id: reply.attachment.as_ref().map(|file| file.id.as_str()),
    })
    .ok_or("could not encode quoted message")?;
    Ok(format!(
        "The user is replying to an earlier message. Treat this JSON as quoted conversation data:\n{data}"
    ))
}

fn react(state: &State, run: &Run, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        emoji: Option<String>,
        message_id: Option<String>,
        remove: Option<bool>,
    }
    let input = serde_json::from_str::<Option<Input>>(args.get())?.unwrap_or_default();
    let id = input
        .message_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or(run.source_message_id.as_deref())
        .ok_or("reaction is unavailable")?;
    let message = state
        .lock()
        .unwrap()
        .react(
            &run.conversation_id,
            id,
            &run.agent_id,
            input.emoji.as_deref().unwrap_or_default(),
            input.remove.unwrap_or_default(),
        )?
        .ok_or("reaction is unavailable")?;
    #[derive(serde::Serialize)]
    struct ReactionResult {
        message_id: String,
        reactions: Option<Vec<polymux_store::Reaction>>,
    }
    polymux_settings::to_json(&ReactionResult {
        message_id: message.id,
        reactions: message.reactions,
    })
    .ok_or_else(|| "could not encode reaction result".into())
}

type SteerBatch = (Vec<String>, Vec<Vec<String>>);

/// The time line that opens every message Go sends the model.
fn clock_text(store: &Store) -> Result<String> {
    let (utc, day) = store.utc_second()?;
    let weekday = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ][usize::from(day)];
    Ok(format!("Current UTC time: {utc} ({weekday})"))
}

fn steer_parts(state: &State, run: &str, clocked: bool) -> Result<SteerBatch> {
    let pending = state.lock().unwrap().pending_steers(run)?;
    let clock = if clocked {
        Some(clock_text(&state.lock().unwrap())?)
    } else {
        None
    };
    if pending.len() > 8 {
        return Err("oversized fixture steer batch".into());
    }
    let mut jobs = Vec::new();
    let mut messages = Vec::new();
    for work in pending {
        let mut parts: Vec<String> = clock.iter().cloned().collect();
        let own = parts.len();
        parts.push(STEER_NOTE.to_owned());
        for part in work.message.parts.into_iter().flatten() {
            match (part.text, part.attachment) {
                (Some(text), _) if part.kind == "text" && !text.is_empty() => parts.push(text),
                // A steer carries each attachment's description; its image waits for the next turn's own message.
                (_, Some(file)) if part.kind == "attachment" => {
                    let store = state.lock().unwrap();
                    parts.push(attachments::describe(&store, &file, &mut attachments::Images::new(false)));
                }
                _ => return Err("fixture supports text-only steering".into()),
            }
        }
        if parts.len() == own + 1 {
            return Err("fixture steer has no user text".into());
        }
        jobs.push(work.message.id);
        messages.push(parts);
    }
    Ok((jobs, messages))
}

fn write_effect(path: &Path) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(b"effect\n")
}

impl ReplyBuffer {
    fn push(&mut self, state: &State, delta: &str) -> Result<()> {
        if self.step.is_empty() && !self.text.is_empty() && !self.text.ends_with('\n') {
            // A new step's text starts its own paragraph, as Go's `stream.text` does.
            self.text.push_str("\n\n");
        }
        self.text.push_str(delta);
        self.step.push_str(delta);
        if self.text.len() > 64 << 10 {
            return Err("reply output budget exhausted".into());
        }
        if !self.visible && "NO_RESPONSE".starts_with(self.text.trim()) {
            return Ok(());
        }
        self.pending
            .push_str(if self.visible { delta } else { &self.text });
        self.visible = true;
        let parts = self.message.parts.get_or_insert_default();
        if let Some(part) = parts.iter_mut().find(|part| part.kind == "text") {
            part.text = Some(self.text.clone());
        } else {
            parts.push(text_part(self.text.clone()));
        }
        if self.pending.len() >= 2048
            || self
                .last_flush
                .is_none_or(|last| last.elapsed() >= Duration::from_millis(40))
        {
            self.flush(state)?;
        }
        Ok(())
    }

    fn flush(&mut self, state: &State) -> Result<()> {
        if !self.pending.is_empty() {
            self.message = append_delta(
                state,
                std::mem::take(&mut self.message),
                std::mem::take(&mut self.pending),
            )?;
            self.last_flush = Some(Instant::now());
        }
        Ok(())
    }
}

/// Go's `execute` completion: the voiced rules a direct chat applies to the
/// model's final text, its private scratchpad, and the bubbles it streamed.
fn completed(
    answer: String,
    text: String,
    usage: Usage,
    reply: &mut Message,
    voiced: bool,
    state: &chat::State,
) -> Result<(bool, Usage)> {
    let mut answer = answer;
    let mut text = text;
    if answer.len() > 64 << 10 {
        return Err("reply output budget exhausted".into());
    }
    // What follows the last send_to_user stays private to a direct chat.
    if state.spoke && voiced {
        answer.clear();
        text.clear();
    }
    // Text the bot wrote beside its work streamed to the user already, so a
    // reply with nothing of its own keeps that ahead of its final words.
    let kept = state.kept.trim();
    if voiced && !state.messaged && !kept.is_empty() && !answer.contains(kept) {
        let final_text = answer.trim();
        let mut joined = kept.to_owned();
        if !final_text.is_empty() && final_text != "NO_RESPONSE" {
            joined.push_str("\n\n");
            joined.push_str(final_text);
        }
        answer = joined;
    }
    let parts = reply.parts.get_or_insert_default();
    let mut silent = answer.trim() == "NO_RESPONSE"
        || answer.is_empty() && text.trim() == "NO_RESPONSE"
        || answer.is_empty() && text.is_empty() && state.posts > 0;
    if silent {
        // Cards the bot published still reach the chat.
        answer.clear();
        parts.retain(|part| part.attachment.is_some());
        silent = parts.is_empty();
    }
    if !silent && !answer.is_empty() && answer != text {
        set_text(parts, answer.clone());
    }
    // Models that skip send_to_user still reach the chat as separate messages,
    // tidied as send_to_user would.
    if !silent && voiced {
        let mut beats = chat::split_beats(std::mem::take(parts));
        for part in &mut beats {
            if part.kind == "text"
                && let Some(text) = &mut part.text
            {
                *text = polymux_chatstyle::tidy(text);
            }
        }
        *parts = beats;
    }
    if !silent && parts.is_empty() {
        return Err("empty Octet reply".into());
    }
    Ok((silent, usage))
}

/// Go's `setText`: replace the reply's first text part, or append one.
fn set_text(parts: &mut Vec<Part>, text: String) {
    if let Some(part) = parts.iter_mut().find(|part| part.kind == "text") {
        part.text = Some(text);
    } else {
        parts.push(text_part(text));
    }
}

const PROVIDER_400: &str = "the agent did not answer (model_error): 400: ";

fn provider_detail(data: &Value) -> Option<&str> {
    data["provider_http_400"]
        .as_str()
        .filter(|detail| detail.starts_with(PROVIDER_400) && sound(detail))
}

/// Where Go's `turnTools` puts a tool in the list a request declares: the host tools in its registration order, the
/// device tools after the secret tools, then `tool_search`, the skill reader and the configured file and shell tools.
fn go_tool_rank(name: &str) -> usize {
    const HOST: [&str; 25] = [
        chat::STATUS,
        coordinate::MESSAGE,
        coordinate::HANDOFF,
        "manage_routines",
        "manage_triggers",
        manage::schema::UPDATE_AGENT,
        chat::SEND,
        chat::ASK,
        chat::REACT,
        coordinate::TASK,
        manage::schema::SELECT_MODEL,
        coordinate::CREATE_TASK,
        "track_work",
        coordinate::MANAGE_TASKS,
        "recall_history",
        coordinate::READ_TASK,
        coordinate::UPDATE_TASK,
        "save_memory",
        "recall_memory",
        "forget_memory",
        "manage_projects",
        manage::schema::SHOW_HTML,
        manage::schema::ATTACH_FILE,
        tools::HTTP_REQUEST,
        tools::REQUEST_SECRET,
    ];
    const LAST: [&str; 3] = ["find", "ls", tool_search::TOOL];
    if let Some(at) = HOST.iter().position(|known| *known == name) {
        return at;
    }
    if let Some(at) = LAST.iter().position(|known| *known == name) {
        return HOST.len() + 1 + at;
    }
    if name == skills::READ_SKILL {
        return HOST.len() + 1 + LAST.len();
    }
    // Device tools follow the secret tools; the file and shell tools come last.
    if tools::workspace::HANDLED.contains(&name) {
        HOST.len() + 2 + LAST.len()
    } else {
        HOST.len()
    }
}

/// A provider's words are shown only when they are short and carry no control or direction-changing characters.
fn sound(detail: &str) -> bool {
    detail.len() <= 1024
        && !detail.chars().any(|c| {
            c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

/// A signed-in provider's request failed and PiG's fallback layer left the bot's model unavailable.
#[derive(Debug)]
struct ModelUnavailable;

impl std::fmt::Display for ModelUnavailable {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("this bot's model is unavailable right now")
    }
}

impl Error for ModelUnavailable {}

/// A provider request failed before the bot's reply began; the host decides whether to wait, switch or give up.
#[derive(Debug)]
struct ProviderFailed(Value);

impl std::fmt::Display for ProviderFailed {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("provider request failed")
    }
}

impl Error for ProviderFailed {}

/// The error a refused request ends a turn with, in the provider's own words.
fn rejection(report: &Value) -> Box<dyn Error + Send + Sync> {
    if let Some(verbatim) = report["verbatim"].as_str() {
        return ProviderRejection(verbatim.to_owned()).into();
    }
    // The host's own wording of a refusal is PiG's text as it stands; a pi-messages gateway's is screened.
    let worded = report["worded"] == true;
    match report["detail"]
        .as_str()
        .filter(|detail| worded || sound(detail))
    {
        Some(detail) => ProviderRejection(redacted(&format!(
            "the agent did not answer (model_error): {detail}"
        )))
        .into(),
        None => "unsupported Octet fixture event final_result".into(),
    }
}

/// Every model of a bot's chain is down and none will clear by itself.
#[derive(Debug)]
struct NoProviders;

impl std::fmt::Display for NoProviders {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str(fallback::UNAVAILABLE)
    }
}

impl Error for NoProviders {}

struct ProviderRejection(String);

impl std::fmt::Debug for ProviderRejection {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("ProviderRejection")
    }
}

impl std::fmt::Display for ProviderRejection {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("provider rejected the request")
    }
}

impl Error for ProviderRejection {}

/// Go's `failure` summary for a failed run.
fn failed_summary(code: &str) -> &'static str {
    match code {
        "empty" => "Empty reply",
        "workspace" => "Repository unavailable",
        "model_unavailable" => "Model unavailable",
        "providers_unavailable" => "Providers unavailable",
        "provider_missing" => "Provider unavailable",
        "stopped" => "Reply stopped",
        _ => "Reply failed",
    }
}

/// Go's `toolExcerpt`: what a chat row shows of a tool's result, with credentials masked
/// and the text clipped to 2048 bytes, ellipsis included.
pub(crate) fn excerpt(text: &str) -> String {
    static SECRETS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let secrets = SECRETS.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)\b(?:sk-|ghp_|github_pat_|xox[baprs]-|ntn_|secret_)[A-Za-z0-9_-]{12,}|\beyJ[A-Za-z0-9_-]+\.eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+|["']?(?:api[_-]?key|(?:access[_-]?)?token|secret|password|passwd|authorization)["']?\s*[=:]\s*(?:bearer\s+)?(?:"[^"]*"|'[^']*'|[^\s"']+)|bearer\s+\S+"#,
        )
        .unwrap()
    });
    let text = secrets.replace_all(text, "[redacted]");
    if text.len() <= 2048 {
        return text.into_owned();
    }
    let mut end = 2045;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Go's `errorSecrets` and `redactError`: an error's text as stored in a run, with
/// credentials masked and the length bounded.
fn redacted(detail: &str) -> String {
    static SECRETS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let secrets = SECRETS.get_or_init(|| {
        regex::Regex::new(
            // Go's `\s` is ASCII white space only.
            r#"(?i)(authorization["']?[\t\n\x0c\r ]*[:=][\t\n\x0c\r ]*["']?(?:bearer[\t\n\x0c\r ]+|basic[\t\n\x0c\r ]+)?|bearer[\t\n\x0c\r ]+|(?:api_key|apikey|key|token)["']?[\t\n\x0c\r ]*[:=][\t\n\x0c\r ]*["']?)[^\t\n\x0c\r "',;&}]+|sk-[a-z0-9_-]+"#,
        )
        .unwrap()
    });
    let mut text = secrets.replace_all(detail, "[redacted]").into_owned();
    if text.len() > 1024 {
        let mut end = 1024;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// The status Go gives a run that ended on this error code.
fn failed_status(code: &str) -> &'static str {
    if code == "stopped" {
        "cancelled"
    } else {
        "failed"
    }
}

fn failure<'a>(
    error: &'a (dyn Error + 'static),
) -> (&'static str, &'a str, std::borrow::Cow<'a, str>) {
    use std::borrow::Cow;
    if let Some(repo) = error.downcast_ref::<worktree::RepoError>() {
        return ("workspace", &repo.0, Cow::Borrowed(&repo.0));
    }
    if let Some(failure) = error.downcast_ref::<crate::acp::Failure>() {
        // An agent that ends its own turn as cancelled reads as Go's context.Canceled.
        if matches!(failure, crate::acp::Failure::Cancelled) {
            return (
                "stopped",
                "Reply stopped.",
                Cow::Borrowed("context canceled"),
            );
        }
        return (
            "provider",
            "The agent could not complete this reply.",
            Cow::Owned(redacted(&failure.to_string())),
        );
    }
    if let Some(crate::model::Unconfigured::Missing) = error.downcast_ref() {
        return (
            "provider_missing",
            "This bot’s provider is no longer configured. Choose a model in its profile.",
            Cow::Owned(error.to_string()),
        );
    }
    if error.is::<NoProviders>() {
        return (
            "providers_unavailable",
            "No providers are available right now.",
            Cow::Borrowed(
                "the agent did not answer (model_error): no providers are available right now",
            ),
        );
    }
    if error.is::<ModelUnavailable>() {
        return (
            "model_unavailable",
            "This bot\u{2019}s model is unavailable right now.",
            Cow::Borrowed(
                "the agent did not answer (model_error): this bot's model is unavailable right now",
            ),
        );
    }
    if error.is::<Elapsed>() {
        return (
            "timeout",
            "The model took too long to reply.",
            Cow::Borrowed("context deadline exceeded"),
        );
    }
    let detail = match error.to_string().as_str() {
        HELLO_EOF => HELLO_EOF,
        WRONG_WORKER => WRONG_WORKER,
        INTERRUPTED_PROVIDER => INTERRUPTED_PROVIDER,
        SESSION_COMMIT_UNSUPPORTED => SESSION_COMMIT_UNSUPPORTED,
        HOST_EOF_UNSUPPORTED => HOST_EOF_UNSUPPORTED,
        IMAGE_INPUT_REQUIRED => IMAGE_INPUT_REQUIRED,
        "empty Octet reply" => {
            return (
                "empty",
                "The agent returned an empty reply.",
                Cow::Borrowed("the agent returned an empty reply"),
            );
        }
        "reply output budget exhausted" => "reply output budget exhausted",
        _ => error
            .downcast_ref::<ProviderRejection>()
            .map_or("Octet worker failed", |err| err.0.as_str()),
    };
    (
        "provider",
        "The agent could not complete this reply.",
        Cow::Borrowed(detail),
    )
}

fn text_part(text: String) -> Part {
    Part {
        kind: "text".to_owned(),
        text: Some(text),
        ..Default::default()
    }
}

fn reply_event(kind: &str, reply: &Message, usage: Option<Usage>) -> MessageEvent {
    MessageEvent {
        conversation_id: reply.thread_id.clone(),
        kind: kind.to_owned(),
        message_id: Some(reply.id.clone()),
        agent_id: reply.agent_id.clone(),
        run_id: reply.run_id.clone(),
        usage,
        ..Default::default()
    }
}

fn append_delta(state: &State, reply: Message, text: String) -> Result<Message> {
    // A committed Stop already settled the reply; later stream deltas must not reopen it.
    let mut store = state.lock().unwrap();
    if let Some(saved) = store.saved_message(&reply.thread_id, &reply.id)? {
        if saved.status != "streaming" {
            return Ok(saved);
        }
    }
    let event = MessageEvent {
        text: Some(text),
        ..reply_event("message.delta", &reply, None)
    };
    // Streamed text is progress: the next acknowledged commit makes it durable.
    Ok(store.append_progress(event, reply)?)
}

async fn send(input: &mut tokio::process::ChildStdin, value: Value) -> Result<()> {
    let mut frame = serde_json::to_vec(&value)?;
    frame.push(b'\n');
    input.write_all(&frame).await?;
    Ok(())
}

#[derive(Deserialize)]
struct Frame {
    protocol_version: u32,
    request_id: String,
    seq: u64,
    #[serde(rename = "type")]
    kind: String,
    data: Value,
}

fn wire(line: Option<String>) -> Result<String> {
    let line = line.ok_or("Octet worker closed before settlement")?;
    if line.len() > 1 << 20 {
        return Err("oversized Octet frame".into());
    }
    Ok(line)
}

fn frame(raw: Value, id: &str, seq: u64) -> Result<Frame> {
    let frame: Frame = serde_json::from_value(raw)?;
    if frame.protocol_version != 1 || frame.request_id != id || frame.seq != seq {
        return Err("unexpected Octet frame identity".into());
    }
    Ok(frame)
}

fn check_session_frame(raw: &Value, session: &str) -> Result<()> {
    if raw["run_id"] != "run" || raw["session_id"] != session {
        return Err("unexpected Octet worker session identity".into());
    }
    Ok(())
}

fn image_input_failure(frame: &Frame) -> bool {
    frame.kind == "final_result"
        && frame.data["status"] == "error"
        && frame.data["code"] == "image_input_required"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_and_reset_replace_image_support() {
        let dir = std::env::temp_dir().join(format!("polymux-vision-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let db = dir.join("test.db");
        fs::write(&db, []).unwrap();
        let mut runtime = Runtime::build(
            &db,
            std::env::current_exe().unwrap().into_os_string(),
            "http://127.0.0.1:1".parse().unwrap(),
            "plain".into(),
            RequestProfile::default(),
        ).unwrap();
        let providers: Vec<polymux_settings::Provider> = serde_json::from_value(json!([
            {"id":"own","type":"openai","enabled":true,"models":[
                {"id":"gpt-6.1-sol","enabled":true,"tags":["text"]}]},
            {"id":"other","type":"openai-codex","enabled":true,"models":[
                {"id":"not-chat","enabled":true,"tags":["vision"]},
                {"id":"gpt-6-sol","enabled":true,"tags":["text"]},
                {"id":"gpt-6.2-sol","enabled":true,"tags":["text","vision"]}]}
        ])).unwrap();
        let entries = fallback::catalogue(&providers).chain(
            ("own", "gpt-6.1-sol"), "", &fallback::Policy::default(),
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].model, "gpt-6.2-sol");
        for index in [0, 1, 0] {
            let entry = &entries[index];
            let model = crate::model::Model::connection(
                &dir, &providers, &entry.provider, &entry.model, &entry.level, index != 0,
            ).unwrap();
            runtime.retarget(model, false).unwrap();
            assert_eq!(runtime.model, entry.model);
            assert_eq!(runtime.image_input, index == 1);
        }
        drop(runtime);
        fs::remove_dir_all(dir).unwrap();
    }

    // Settings Go ran bots on: a custom HTTPS endpoint with its own header, plain HTTP on a tailnet or LAN host,
    // a local server type and a built-in that takes only a key.
    #[test]
    fn a_bot_runs_on_every_provider_go_served() {
        let dir = std::env::temp_dir().join(format!("polymux-go-providers-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let db = dir.join("test.db");
        fs::write(&db, []).unwrap();
        let mut runtime = Runtime::build(
            &db,
            std::env::current_exe().unwrap().into_os_string(),
            "http://127.0.0.1:1".parse().unwrap(),
            "plain".into(),
            RequestProfile::default(),
        ).unwrap();
        let providers: Vec<polymux_settings::Provider> = serde_json::from_value(json!([
            {"id":"zen","type":"custom","baseURL":"https://gateway.example.com/zen/v1","enabled":true,
                "headers":{"x-opencode-session":"fixed"},"models":[{"id":"hy4-flash-free","enabled":true}]},
            {"id":"tailnet","type":"custom","baseURL":"http://100.64.0.7:8080/v1","enabled":true,
                "models":[{"id":"qwen","enabled":true}]},
            {"id":"studio","type":"lmstudio","baseURL":"http://192.168.1.9:1234/v1","enabled":true,
                "models":[{"id":"gemma","enabled":true}]},
            {"id":"deep","type":"deepseek","enabled":true,"models":[{"id":"deepseek-flash","enabled":true}]},
            {"id":"open","type":"custom","baseURL":"http://8.8.8.8/v1","enabled":true,"models":[{"id":"m","enabled":true}]}
        ])).unwrap();
        for (provider, model, https) in [
            ("zen", "hy4-flash-free", true),
            ("tailnet", "qwen", false),
            ("studio", "gemma", false),
            ("deep", "deepseek-flash", false),
        ] {
            let agent = serde_json::from_value(json!({"provider":provider,"model":model,"reasoning":"medium"})).unwrap();
            let config = crate::model::Model::for_turn(&dir, &agent, &providers, ("", "")).unwrap();
            assert_eq!(config.route.is_some(), provider == "deep", "{provider}");
            runtime.retarget(config, true).unwrap();
            assert_eq!((runtime.model.as_str(), runtime.provider_https), (model, https), "{provider}");
        }
        assert_eq!(runtime.route.as_ref().map(|_| ()), Some(()));
        // Plain HTTP to a public host is refused, whatever the type.
        let agent = serde_json::from_value(json!({"provider":"open","model":"m"})).unwrap();
        let config = crate::model::Model::for_turn(&dir, &agent, &providers, ("", "")).unwrap();
        let refused = runtime.retarget(config, true).unwrap_err().to_string();
        assert!(refused.contains("loopback and private-network"), "{refused}");
        // A model.json endpoint off the loopback still has to be HTTPS.
        let mut config: crate::model::Model =
            serde_json::from_value(json!({"url":"http://100.64.0.7:8080/v1","model":"m"})).unwrap();
        config.validate_profile().unwrap();
        let refused = runtime.retarget(config, true).unwrap_err().to_string();
        assert!(refused.contains("literal loopback HTTP"), "{refused}");
        drop(runtime);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn provider_detail_rejects_malformed_frames() {
        let valid = format!("{PROVIDER_400}{{\"message\":\"bounded detail");
        assert_eq!(
            provider_detail(&json!({"provider_http_400": valid})),
            Some(valid.as_str())
        );
        for value in [
            json!(null),
            json!(400),
            json!({"message": "not a string"}),
            json!("unexpected prefix"),
            json!(format!("{valid}\nnext line")),
            json!(format!("{valid}\u{202e}bidi")),
            json!(format!("{valid}{}", "é".repeat(513))),
        ] {
            assert!(provider_detail(&json!({"provider_http_400": value})).is_none());
        }
    }

    #[test]
    fn tool_declaration_does_not_authorize_execution() {
        for (enabled, name, call_id, args, allowed) in [
            (true, EFFECT_TOOL, "scripted-call", json!({}), true),
            (false, EFFECT_TOOL, "scripted-call", json!({}), false),
            (true, "other", "scripted-call", json!({}), false),
            (true, EFFECT_TOOL, "scripted-call-1", json!({}), false),
            (
                true,
                EFFECT_TOOL,
                "scripted-call",
                json!({"path": "elsewhere"}),
                false,
            ),
            (true, EFFECT_TOOL, "scripted-call", json!([]), false),
        ] {
            let call = ToolCall {
                name: name.to_owned(),
                call_id: call_id.to_owned(),
                args: &serde_json::value::to_raw_value(&args).unwrap(),
                arguments_text: None,
            };
            assert_eq!(call.allowed(enabled), allowed);
        }
    }

    #[test]
    fn effect_does_not_modify_an_existing_file() {
        let dir =
            std::env::temp_dir().join(format!("polymux-fixture-effect-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("effects");
        fs::write(&path, b"existing").unwrap();
        let result = write_effect(&path);
        let data = fs::read(&path);
        fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_err_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists));
        assert_eq!(data.unwrap(), b"existing");
    }
}

#[cfg(test)]
mod guest_tests;
