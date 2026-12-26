//! Go's `acp.go`: runs one conversation on an external Agent Client Protocol
//! process over stdio JSON-RPC 2.0.
use super::types::*;
use crate::stop::Cancel;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{mpsc, oneshot},
    time::timeout,
};

/// How long the initialize handshake and the session calls may take.
const HANDSHAKE: Duration = Duration::from_secs(30);

/// Launches one external agent session.
#[derive(Clone, Debug, Default)]
pub(crate) struct Config {
    pub command: String,
    pub args: Vec<String>,
    /// Variables added to the server's environment, as `KEY=VALUE`.
    pub env: Vec<String>,
    /// The absolute working directory the agent runs in.
    pub cwd: PathBuf,
    /// Resumes a prior session when the agent supports loading; empty starts a
    /// new one.
    pub session_id: String,
    /// The working rules a new session is told before its first prompt.
    pub brief: String,
}

/// What one turn reports back to the chat.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Delta {
    Text(String),
    ToolStart {
        id: String,
        name: String,
        brief: String,
    },
    ToolDone {
        id: String,
        name: String,
        failed: bool,
        output: String,
    },
}

/// Why a turn or a session ended.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The turn was cancelled, by Stop or by the agent's own stop reason.
    Cancelled,
    /// The agent refused the task.
    Refused,
    /// The session was closed.
    Closed,
    /// The agent exited while a call was in flight.
    Exited(String),
    Protocol(String),
    Io(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(formatter, "acp: the turn was cancelled"),
            Self::Refused => write!(formatter, "acp: the agent refused the task"),
            Self::Closed => write!(formatter, "acp: session closed"),
            Self::Exited(method) => write!(formatter, "acp: agent exited during {method}"),
            Self::Protocol(message) | Self::Io(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for Failure {}

/// One response frame, as the call that waits for it sees it.
struct Response {
    result: Option<Value>,
    error: Option<RpcError>,
}

/// The turn's own bookkeeping, shared with the reader.
#[derive(Default)]
struct Turn {
    /// Everything the agent wrote this turn.
    text: String,
    /// Set by a tool call, so the text that follows starts a new paragraph.
    broken: bool,
    /// Tool names by call ID, for the updates that carry only an ID.
    tracked: HashMap<String, String>,
}

/// One opened conversation with an external ACP agent.
pub(crate) struct Session {
    child: Option<Child>,
    stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Response>>>>,
    turn: Arc<Mutex<Turn>>,
    reader: tokio::task::JoinHandle<()>,
    next: AtomicI64,
    closed: bool,
    session_id: String,
    brief: Mutex<Option<String>>,
    /// The agent's process group, which on Windows ends with the session.
    _group: crate::sys::Group,
}

impl Session {
    /// Launches the agent process and establishes a session: the initialize
    /// handshake, then the loaded session or a new one.
    pub(crate) async fn open(
        cfg: &Config,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Delta>), Failure> {
        if cfg.command.trim().is_empty() {
            return Err(Failure::Protocol("acp: no command configured".to_owned()));
        }
        if cfg.cwd.as_os_str().is_empty() {
            return Err(Failure::Protocol(
                "acp: session needs a working directory".to_owned(),
            ));
        }
        let mut command = Command::new(&cfg.command);
        command
            .args(&cfg.args)
            .current_dir(&cfg.cwd)
            .envs(cfg.env.iter().filter_map(|entry| {
                let (key, value) = entry.split_once('=')?;
                Some((key.to_owned(), value.to_owned()))
            }))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Its own process group lets Close stop whatever it spawned, such as the
        // agent behind an npx wrapper.
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        #[cfg(windows)]
        command.creation_flags(crate::sys::SUSPENDED);
        let mut child = command
            .spawn()
            .map_err(|err| Failure::Io(format!("acp: start {}: {err}", cfg.command)))?;
        let group = crate::sys::adopt(child.id())
            .map_err(|err| Failure::Io(format!("acp: start {}: {err}", cfg.command)))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| Failure::Io(format!("acp: start {}: no stdin", cfg.command)))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Failure::Io(format!("acp: start {}: no stdout", cfg.command)))?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    eprintln!("acp agent stderr: {line}");
                }
            });
        }
        let (deltas, received) = mpsc::unbounded_channel();
        let stdin = Arc::new(tokio::sync::Mutex::new(Some(stdin)));
        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Response>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let turn = Arc::new(Mutex::new(Turn::default()));
        let reader = tokio::spawn(read_loop(
            stdout,
            stdin.clone(),
            pending.clone(),
            turn.clone(),
            deltas,
        ));
        let mut session = Self {
            child: Some(child),
            stdin,
            pending,
            turn,
            reader,
            next: AtomicI64::new(0),
            closed: false,
            session_id: String::new(),
            brief: Mutex::new(None),
            _group: group,
        };
        let idle = Cancel::default();
        let initialized: InitializeResponse = session
            .ask(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                    "clientInfo": {"name": "polymux", "version": "1"},
                }),
                &idle,
            )
            .await?;
        if !cfg.session_id.is_empty() && initialized.capabilities.load_session {
            let loaded = session
                .ask::<Value>(
                    "session/load",
                    json!({"cwd": cfg.cwd.to_string_lossy(), "sessionId": cfg.session_id, "mcpServers": []}),
                    &idle,
                )
                .await;
            if loaded.is_ok() {
                session.session_id = cfg.session_id.clone();
                return Ok((session, received));
            }
            // A missing or unloadable session falls back to starting fresh.
        }
        let created: NewSessionResponse = session
            .ask(
                "session/new",
                json!({"cwd": cfg.cwd.to_string_lossy(), "mcpServers": []}),
                &idle,
            )
            .await?;
        session.session_id = created.session_id;
        if !cfg.brief.is_empty() {
            *session.brief.lock().unwrap() = Some(cfg.brief.clone());
        }
        Ok((session, received))
    }

    /// Sends one handshake request and decodes its result.
    async fn ask<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        cancel: &Cancel,
    ) -> Result<T, Failure> {
        let value = timeout(HANDSHAKE, self.call(method, params, cancel))
            .await
            .map_err(|_| Failure::Protocol(format!("acp: {method}: timed out")))??;
        serde_json::from_value(value.unwrap_or(Value::Null))
            .map_err(|err| Failure::Protocol(format!("acp: {method}: {err}")))
    }

    /// The session identity Polymux saves to reopen this conversation.
    #[allow(dead_code)]
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Runs one prompt turn and returns the agent's final text.
    pub(crate) async fn send(
        &self,
        prompt: Vec<Value>,
        cancel: &Cancel,
    ) -> Result<String, Failure> {
        if prompt.is_empty() {
            return Err(Failure::Protocol("acp: empty prompt".to_owned()));
        }
        let mut prompt = prompt;
        if let Some(brief) = self.brief.lock().unwrap().take() {
            prompt.insert(0, json!({"type": "text", "text": brief}));
        }
        {
            let mut turn = self.turn.lock().unwrap();
            turn.text.clear();
            turn.broken = false;
        }
        let params = json!({"sessionId": self.session_id, "prompt": prompt});
        let response = self.call("session/prompt", params, cancel).await?;
        let text = self.turn.lock().unwrap().text.clone();
        let stop: PromptResponse = response
            .map(|value| serde_json::from_value(value).unwrap_or_default())
            .unwrap_or_default();
        match stop.stop_reason.as_str() {
            "cancelled" => Err(Failure::Cancelled),
            "refusal" => Err(Failure::Refused),
            // `end_turn`, `max_tokens`, `max_turn_requests` and anything newer
            // all end the turn normally.
            _ => Ok(text),
        }
    }

    /// Asks the agent to cancel the in-flight turn.
    pub(crate) async fn abort(&self) -> Result<(), Failure> {
        write(
            &self.stdin,
            &json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": self.session_id}}),
        )
        .await
    }

    /// Ends the session and stops the agent process. Closing stdin asks the
    /// agent to exit; its process group is terminated only if it doesn't.
    pub(crate) async fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.stdin.lock().await.take();
        if let Some(mut child) = self.child.take() {
            let pid = child.id();
            if timeout(Duration::from_secs(5), child.wait()).await.is_err() {
                if let Some(pid) = pid {
                    crate::sys::terminate_group(pid);
                }
                if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                    if let Some(pid) = pid {
                        crate::sys::kill_group(pid);
                    }
                    let _ = child.wait().await;
                }
            }
        }
        self.reader.abort();
    }

    /// Sends a request and waits for its response, or for the turn's cancel.
    async fn call(
        &self,
        method: &str,
        params: Value,
        cancel: &Cancel,
    ) -> Result<Option<Value>, Failure> {
        if self.closed {
            return Err(Failure::Closed);
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, sender);
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(err) = write(&self.stdin, &frame).await {
            self.pending.lock().unwrap().remove(&id);
            return Err(err);
        }
        tokio::select! {
            biased;
            _ = cancel.wait() => {
                self.pending.lock().unwrap().remove(&id);
                let _ = self.abort().await;
                Err(Failure::Cancelled)
            }
            answer = receiver => match answer {
                Ok(response) => match response.error {
                    Some(error) => Err(Failure::Protocol(error.to_string())),
                    None => Ok(response.result),
                },
                Err(_) => Err(Failure::Exited(method.to_owned())),
            },
        }
    }
}

/// Sends one frame on the agent's stdin.
async fn write(
    stdin: &tokio::sync::Mutex<Option<ChildStdin>>,
    value: &Value,
) -> Result<(), Failure> {
    let mut frame = serde_json::to_vec(value)
        .map_err(|err| Failure::Protocol(format!("acp: encode: {err}")))?;
    frame.push(b'\n');
    let mut guard = stdin.lock().await;
    let Some(input) = guard.as_mut() else {
        return Err(Failure::Closed);
    };
    input
        .write_all(&frame)
        .await
        .map_err(|err| Failure::Io(format!("acp: write: {err}")))
}

struct Reader {
    stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Response>>>>,
    turn: Arc<Mutex<Turn>>,
    deltas: mpsc::UnboundedSender<Delta>,
}

async fn read_loop(
    stdout: tokio::process::ChildStdout,
    stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Response>>>>,
    turn: Arc<Mutex<Turn>>,
    deltas: mpsc::UnboundedSender<Delta>,
) {
    let reader = Reader {
        stdin,
        pending,
        turn,
        deltas,
    };
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        reader.dispatch(&line).await;
    }
    // Dropping the waiters tells every in-flight call the agent has gone.
    reader.pending.lock().unwrap().clear();
}

impl Reader {
    async fn dispatch(&self, line: &str) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let method = value["method"].as_str().unwrap_or_default().to_owned();
        let id = value["id"].as_i64();
        match (method.is_empty(), id) {
            (false, Some(id)) => self.request(id, &method, &value["params"]).await,
            (false, None) => self.notification(&method, &value["params"]),
            (true, Some(id)) => {
                let error = value
                    .get("error")
                    .and_then(|error| serde_json::from_value(error.clone()).ok());
                let response = Response {
                    result: value.get("result").cloned(),
                    error,
                };
                if let Some(sender) = self.pending.lock().unwrap().remove(&id) {
                    let _ = sender.send(response);
                }
            }
            (true, None) => {}
        }
    }

    /// Answers agent-to-client requests. Polymux advertises no filesystem or
    /// terminal capability, so the only expected request is a tool permission.
    async fn request(&self, id: i64, method: &str, params: &Value) {
        let frame = if method == "session/request_permission" {
            match serde_json::from_value::<PermissionRequest>(params.clone()) {
                Err(_) => {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "invalid permission request"}})
                }
                Ok(request) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"outcome": match select_permission(&request.options) {
                        Some(option) => json!({"outcome": "selected", "optionId": option}),
                        None => json!({"outcome": "cancelled"}),
                    }},
                }),
            }
        } else {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not supported by Polymux"}})
        };
        let _ = write(&self.stdin, &frame).await;
    }

    fn notification(&self, method: &str, params: &Value) {
        if method != "session/update" {
            return;
        }
        #[derive(Deserialize)]
        struct Note {
            #[serde(default)]
            update: SessionUpdate,
        }
        let Ok(note) = serde_json::from_value::<Note>(params.clone()) else {
            return;
        };
        self.update(note.update);
    }

    /// Turns one session/update into a delta and accumulates the turn's text.
    fn update(&self, update: SessionUpdate) {
        match update.session_update.as_str() {
            "agent_message_chunk" => {
                let block = update
                    .content
                    .as_ref()
                    .and_then(|content| {
                        serde_json::from_value::<ContentBlock>(content.clone()).ok()
                    })
                    .unwrap_or_default();
                if block.kind != "text" || block.text.is_empty() {
                    return;
                }
                let mut text = block.text;
                {
                    let mut turn = self.turn.lock().unwrap();
                    if turn.broken && !turn.text.is_empty() && !turn.text.ends_with("\n\n") {
                        text = format!("\n\n{}", text.trim_start_matches('\n'));
                    }
                    turn.broken = false;
                    turn.text.push_str(&text);
                }
                let _ = self.deltas.send(Delta::Text(text));
            }
            "tool_call" => {
                let name = update
                    .name
                    .as_deref()
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&update.title)
                    .to_owned();
                let name = if name.is_empty() {
                    "tool".to_owned()
                } else {
                    name
                };
                {
                    let mut turn = self.turn.lock().unwrap();
                    turn.tracked
                        .insert(update.tool_call_id.clone(), name.clone());
                    turn.broken = true;
                }
                let _ = self.deltas.send(Delta::ToolStart {
                    id: update.tool_call_id,
                    name,
                    brief: brief(update.raw_input.as_ref()),
                });
            }
            "tool_call_update" => {
                let finished = update.status == "completed" || update.status == "failed";
                let name = {
                    let mut turn = self.turn.lock().unwrap();
                    let name = turn.tracked.get(&update.tool_call_id).cloned();
                    if finished {
                        turn.tracked.remove(&update.tool_call_id);
                    }
                    name
                };
                if finished {
                    let _ = self.deltas.send(Delta::ToolDone {
                        id: update.tool_call_id,
                        name: name.unwrap_or_else(|| "tool".to_owned()),
                        failed: update.status == "failed",
                        output: output_text(update.content.as_ref()),
                    });
                }
            }
            _ => {}
        }
    }
}

/// Picks the least-privilege allow option. The attached agent is a worker the
/// user explicitly configured, so its tool use within the session cwd is
/// permitted; reject-only prompts are declined.
fn select_permission(options: &[PermissionOption]) -> Option<String> {
    for kind in ["allow_once", "allow_always"] {
        if let Some(option) = options.iter().find(|option| option.kind == kind) {
            return Some(option.id.clone());
        }
    }
    None
}

/// Summarizes a tool call's input for the chat row.
fn brief(raw: Option<&Value>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    for key in ["command", "path", "file_path", "query", "pattern", "url"] {
        if let Some(value) = raw.get(key).and_then(Value::as_str)
            && !value.is_empty()
        {
            return truncate(value, 200);
        }
    }
    String::new()
}

/// Excerpts a finished tool call's content for the chat row.
fn output_text(raw: Option<&Value>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    let Ok(content) = serde_json::from_value::<Vec<ToolCallContent>>(raw.clone()) else {
        return String::new();
    };
    let mut parts = Vec::new();
    let mut size = 0;
    for entry in content {
        if entry.kind == "content" && entry.content.kind == "text" {
            size += entry.content.text.len();
            parts.push(entry.content.text);
            if size >= 2048 {
                break;
            }
        }
    }
    truncate(&parts.join("\n"), 2048)
}

/// Keeps at most `limit` bytes, marking a cut with an ellipsis.
fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Lines, StdinLock, Write};

    /// The session ID the fake agent reports from session/new.
    const CREATED: &str = "fake-session";
    /// A prompt containing this makes the fake exit mid-turn.
    const CRASH: &str = "fake-agent-crash";
    /// A prompt containing this makes the fake answer with the prompt's text blocks.
    const ECHO: &str = "fake-agent-echo";
    /// A prompt containing this makes the fake stream a chunk, then hold until
    /// session/cancel.
    const WAIT: &str = "fake-agent-wait";
    /// The fake writes this file when a session/cancel arrives.
    const CANCEL: &str = "POLYMUX_ACP_TEST_CANCEL";

    /// The scripted agent, mirrored from Go's `acptest`: this test binary
    /// re-executes itself as the agent when the environment asks for it.
    #[test]
    fn fake_agent() {
        if std::env::var("POLYMUX_ACP_TEST_AGENT").as_deref() != Ok("1") {
            return;
        }
        serve();
    }

    fn config(session_id: &str) -> Config {
        Config {
            command: std::env::current_exe()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            args: vec![
                "--exact".to_owned(),
                "acp::client::tests::fake_agent".to_owned(),
                "--nocapture".to_owned(),
            ],
            env: vec!["POLYMUX_ACP_TEST_AGENT=1".to_owned()],
            cwd: std::env::temp_dir(),
            session_id: session_id.to_owned(),
            brief: String::new(),
        }
    }

    fn blocks(text: &str) -> Vec<Value> {
        vec![json!({"type": "text", "text": text})]
    }

    async fn open(session_id: &str) -> (Session, mpsc::UnboundedReceiver<Delta>) {
        Session::open(&config(session_id)).await.expect("session")
    }

    /// Runs one turn, collecting its deltas.
    async fn turn(
        session: &Session,
        received: &mut mpsc::UnboundedReceiver<Delta>,
        prompt: &str,
    ) -> (Result<String, Failure>, Vec<Delta>) {
        let cancel = Cancel::default();
        let sending = session.send(blocks(prompt), &cancel);
        tokio::pin!(sending);
        let mut deltas = Vec::new();
        let answer = loop {
            tokio::select! {
                delta = received.recv() => {
                    if let Some(delta) = delta {
                        deltas.push(delta);
                    }
                }
                result = &mut sending => break result,
            }
        };
        // The reply can win the race against deltas the agent sent before it.
        while let Ok(delta) = received.try_recv() {
            deltas.push(delta);
        }
        (answer, deltas)
    }

    #[tokio::test]
    async fn send_streams_text_and_tools() {
        let (session, mut received) = open("").await;
        assert_eq!(session.session_id(), CREATED);
        let (answer, deltas) = turn(&session, &mut received, "do it").await;
        // Text after a tool call starts a new paragraph instead of running on.
        assert_eq!(
            answer.unwrap(),
            "Reading the notes.\n\nHello from ACP [allow-once]"
        );
        assert!(deltas.contains(&Delta::ToolStart {
            id: "t1".to_owned(),
            name: "Read file".to_owned(),
            brief: "notes.md".to_owned(),
        }));
        assert!(deltas.contains(&Delta::ToolDone {
            id: "t1".to_owned(),
            name: "Read file".to_owned(),
            failed: false,
            output: "notes".to_owned(),
        }));
    }

    #[tokio::test]
    async fn open_loads_a_known_session() {
        let (session, _received) = open("known").await;
        assert_eq!(session.session_id(), "known");
    }

    #[tokio::test]
    async fn open_starts_fresh_when_the_session_is_missing() {
        let (session, _received) = open("missing").await;
        assert_eq!(session.session_id(), CREATED);
    }

    #[tokio::test]
    async fn close_ends_the_session() {
        let (mut session, _received) = open("").await;
        session.close().await;
        assert!(matches!(
            session.send(blocks("do it"), &Cancel::default()).await,
            Err(Failure::Closed)
        ));
    }

    #[tokio::test]
    async fn a_new_session_is_briefed_once() {
        let mut cfg = config("");
        cfg.brief = "WORKER RULES".to_owned();
        let (session, _received) = Session::open(&cfg).await.expect("session");
        let first = session
            .send(blocks("fake-agent-echo one"), &Cancel::default())
            .await
            .unwrap();
        assert_eq!(first, "WORKER RULES\nfake-agent-echo one");
        let second = session
            .send(blocks("fake-agent-echo two"), &Cancel::default())
            .await
            .unwrap();
        assert_eq!(second, "fake-agent-echo two");
    }

    #[tokio::test]
    async fn a_loaded_session_is_not_briefed_again() {
        let mut cfg = config("known");
        cfg.brief = "WORKER RULES".to_owned();
        let (session, _received) = Session::open(&cfg).await.expect("session");
        let text = session
            .send(blocks("fake-agent-echo"), &Cancel::default())
            .await
            .unwrap();
        assert_eq!(text, "fake-agent-echo");
    }

    #[tokio::test]
    async fn send_rejects_an_empty_prompt() {
        let (session, _received) = open("").await;
        assert!(session.send(Vec::new(), &Cancel::default()).await.is_err());
    }

    #[tokio::test]
    async fn abort_cancels_the_turn() {
        let marker =
            std::env::temp_dir().join(format!("polymux-acp-cancel-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let mut opening = config("");
        opening.env.push(format!("{CANCEL}={}", marker.display()));
        let (session, mut received) = Session::open(&opening).await.expect("session");
        let cancel = Cancel::default();
        let sending = session.send(blocks(WAIT), &cancel);
        tokio::pin!(sending);
        let mut streamed = false;
        let answer = loop {
            tokio::select! {
                delta = received.recv() => {
                    if matches!(delta, Some(Delta::Text(_))) && !streamed {
                        streamed = true;
                        // A Stop asks the agent to end its turn.
                        session.abort().await.expect("abort");
                    }
                }
                result = &mut sending => break result,
            }
        };
        assert!(matches!(answer, Err(Failure::Cancelled)));
        assert!(marker.exists(), "the agent never received session/cancel");
        let _ = std::fs::remove_file(&marker);
    }

    #[tokio::test]
    async fn crash_fails_the_turn() {
        let (session, mut received) = open("").await;
        let (answer, _deltas) = turn(&session, &mut received, CRASH).await;
        assert!(answer.is_err());
    }

    #[tokio::test]
    async fn open_needs_a_command() {
        let mut empty = config("");
        empty.command = "  ".to_owned();
        assert!(Session::open(&empty).await.is_err());
    }

    // The scripted agent itself, speaking ACP on the test binary's stdio.

    fn serve() {
        let stdin = std::io::stdin();
        let mut out = std::io::stdout();
        let mut lines = stdin.lock().lines();
        while let Some(Ok(line)) = lines.next() {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let id = value["id"].as_i64();
            match value["method"].as_str().unwrap_or_default() {
                "initialize" => respond(
                    &mut out,
                    id,
                    json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}),
                ),
                "session/new" => respond(&mut out, id, json!({"sessionId": CREATED})),
                "session/load" => {
                    let wanted = value["params"]["sessionId"].as_str().unwrap_or_default();
                    if wanted == CREATED || wanted == "known" {
                        respond(&mut out, id, json!({}));
                    } else {
                        respond_error(&mut out, id, -32002, "unknown session");
                    }
                }
                "session/prompt" => {
                    let prompt = prompt_text(&value);
                    if prompt.contains(CRASH) {
                        std::process::exit(1);
                    }
                    if prompt.contains(ECHO) {
                        update(
                            &mut out,
                            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": prompt}}),
                        );
                        respond(&mut out, id, json!({"stopReason": "end_turn"}));
                    } else if prompt.contains(WAIT) {
                        hold(&mut out, &mut lines, id);
                    } else {
                        prompt_turn(&mut out, &mut lines, id);
                    }
                }
                _ => {}
            }
        }
    }

    fn prompt_text(value: &Value) -> String {
        value["params"]["prompt"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|block| block["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }

    fn prompt_turn(out: &mut std::io::Stdout, lines: &mut Lines<StdinLock<'_>>, id: Option<i64>) {
        update(
            out,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Reading the notes."}}),
        );
        update(
            out,
            json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read file", "rawInput": {"path": "notes.md"}}),
        );
        update(
            out,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "notes"}}]}),
        );
        let chosen = ask_permission(out, lines);
        let text = if chosen == "allow-once" {
            "Hello from ACP [allow-once]"
        } else {
            "Hello from ACP"
        };
        update(
            out,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
        );
        respond(out, id, json!({"stopReason": "end_turn"}));
    }

    /// Streams a chunk, then answers the prompt as cancelled once session/cancel
    /// arrives.
    fn hold(out: &mut std::io::Stdout, lines: &mut Lines<StdinLock<'_>>, id: Option<i64>) {
        update(
            out,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Working"}}),
        );
        while let Some(Ok(line)) = lines.next() {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value["method"] == "session/cancel" {
                if let Ok(path) = std::env::var(CANCEL) {
                    let _ = std::fs::write(path, "cancelled");
                }
                respond(out, id, json!({"stopReason": "cancelled"}));
                return;
            }
        }
    }

    /// Sends a permission request and returns the selected option ID.
    fn ask_permission(out: &mut std::io::Stdout, lines: &mut Lines<StdinLock<'_>>) -> String {
        const ASK: i64 = 900;
        send(
            out,
            &json!({"jsonrpc": "2.0", "id": ASK, "method": "session/request_permission",
            "params": {"options": [
                {"optionId": "reject", "kind": "reject_once"},
                {"optionId": "allow-once", "kind": "allow_once"},
            ]}}),
        );
        while let Some(Ok(line)) = lines.next() {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value["id"].as_i64() == Some(ASK) {
                return value["result"]["outcome"]["optionId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
            }
        }
        String::new()
    }

    fn update(out: &mut std::io::Stdout, update: Value) {
        send(
            out,
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {"update": update}}),
        );
    }

    fn respond(out: &mut std::io::Stdout, id: Option<i64>, result: Value) {
        send(out, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn respond_error(out: &mut std::io::Stdout, id: Option<i64>, code: i64, message: &str) {
        send(
            out,
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        );
    }

    fn send(out: &mut std::io::Stdout, value: &Value) {
        let _ = writeln!(out, "{value}");
        let _ = out.flush();
    }
}
