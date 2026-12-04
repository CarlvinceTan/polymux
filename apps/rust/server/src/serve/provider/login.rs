//! Live provider sign-in sessions (`POST /providers/logins`, `GET`, `/answer`, `DELETE`).
//! Ports Go's `provider_login.go`, PiG's API-key login flows, and core OAuth PKCE/device flows.

use super::scope::{
    GUARD, INVALID_LOGIN, LOGIN_ENDED, connection_missing, decode_fields, discovery_client,
    projection, save,
};
use super::{CATALOGUE, Http, json_reply, scalar};
use crate::serve::settings::INVALID_JSON;
use crate::{Body, fail, full};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use polymux_providers::{
    AuthKind, Credential, Credentials, Keychain, PREFIX, hex, models as catalogue_models,
    new_connection_id, next_name, options, random,
};
use polymux_settings::{GoList, Provider, ProviderConnection, to_json};
use ring::digest;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{Notify, oneshot, watch},
};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const LOGIN_KEPT: Duration = Duration::from_secs(2 * 60);
const POLL_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_LOGINS: usize = 4;

#[derive(Clone, Serialize)]
pub(crate) struct LoginChoice {
    id: String,
    label: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
}

#[derive(Clone, Serialize)]
pub(crate) struct LoginPrompt {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
    message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    placeholder: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    options: Vec<LoginChoice>,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoginEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    instructions: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    user_code: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    verification_uri: String,
}

#[derive(Clone, Serialize)]
pub(crate) struct ProviderLogin {
    id: String,
    revision: i64,
    events: Vec<LoginEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<LoginPrompt>,
    done: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<Value>,
}

struct SessionState {
    login: ProviderLogin,
    answers: HashMap<i64, oneshot::Sender<String>>,
}

struct LoginSession {
    state: Mutex<SessionState>,
    changed: Notify,
    cancel: watch::Sender<bool>,
    target: String,
    provider: String,
    existing: bool,
}

#[derive(Default)]
pub(crate) struct LoginManager {
    sessions: Mutex<HashMap<String, Arc<LoginSession>>>,
}

impl LoginManager {
    pub(crate) fn cancel_all(&self) {
        let list: Vec<Arc<LoginSession>> =
            self.sessions.lock().unwrap().values().cloned().collect();
        for session in list {
            session.cancel();
        }
    }

    fn find(&self, id: &str) -> Option<Arc<LoginSession>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }
}

enum LoginErr {
    Cancelled,
    TimedOut,
    InvalidKey,
    Failed,
}

impl LoginSession {
    fn new(
        id: String,
        target: String,
        provider: String,
        existing: bool,
    ) -> (Arc<Self>, watch::Receiver<bool>) {
        let (cancel, rx) = watch::channel(false);
        (
            Arc::new(Self {
                state: Mutex::new(SessionState {
                    login: ProviderLogin {
                        id,
                        revision: 0,
                        events: Vec::new(),
                        prompt: None,
                        done: false,
                        error: String::new(),
                        provider: None,
                    },
                    answers: HashMap::new(),
                }),
                changed: Notify::new(),
                cancel,
                target,
                provider,
                existing,
            }),
            rx,
        )
    }

    fn cancel(&self) {
        self.cancel.send_replace(true);
    }

    fn update(&self, f: impl FnOnce(&mut SessionState)) {
        {
            let mut state = self.state.lock().unwrap();
            f(&mut state);
            state.login.revision += 1;
        }
        self.changed.notify_waiters();
    }

    async fn snapshot(&self, after: i64, wait: Duration) -> ProviderLogin {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let notified = self.changed.notified();
            {
                let state = self.state.lock().unwrap();
                if state.login.revision > after || state.login.done {
                    return state.login.clone();
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.state.lock().unwrap().login.clone();
            }
        }
    }

    fn notify(&self, event: LoginEvent) {
        self.update(|state| state.login.events.push(event));
    }

    async fn ask(
        &self,
        mut cancel: watch::Receiver<bool>,
        kind: &str,
        message: impl Into<String>,
        placeholder: impl Into<String>,
        options: Vec<LoginChoice>,
    ) -> Result<String, LoginErr> {
        if *cancel.borrow() {
            return Err(LoginErr::Cancelled);
        }
        let (tx, rx) = oneshot::channel();
        let message = message.into();
        let placeholder = placeholder.into();
        let kind = kind.to_owned();
        let mut prompt_id = 0i64;
        self.update(|state| {
            prompt_id = state.login.revision + 1;
            state.login.prompt = Some(LoginPrompt {
                id: prompt_id,
                kind,
                message,
                placeholder,
                options,
            });
            state.answers.insert(prompt_id, tx);
        });
        let result = tokio::select! {
            answer = rx => match answer {
                Ok(value) => Ok(value),
                Err(_) => Err(LoginErr::Cancelled),
            },
            _ = cancel.wait_for(|stopped| *stopped) => Err(LoginErr::Cancelled),
        };
        self.update(|state| {
            state.answers.remove(&prompt_id);
            if state
                .login
                .prompt
                .as_ref()
                .is_some_and(|p| p.id == prompt_id)
            {
                state.login.prompt = None;
            }
        });
        result
    }
}

pub(super) async fn start(http: &Arc<Http>, request: Request<Incoming>) -> Response<Body> {
    let settings = &http.settings;
    let mut kind = String::new();
    let mut auth = String::new();
    let mut provider = String::new();
    let mut connection = String::new();
    if let Err(message) = decode_fields(request.into_body(), |field, value| match field {
        "type" => scalar(&mut kind, value),
        "auth" => scalar(&mut auth, value),
        "provider" => scalar(&mut provider, value),
        "connection" => scalar(&mut connection, value),
        _ => Err(INVALID_JSON),
    })
    .await
    {
        return fail(StatusCode::BAD_REQUEST, "invalid_request", message);
    }
    let existing = !provider.is_empty();
    let mut target = connection.clone();
    if existing {
        kind.clear();
        for stored in settings.store.providers() {
            if stored.id != provider {
                continue;
            }
            kind = stored.kind.clone();
            if !target.is_empty()
                && !stored
                    .connections
                    .0
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(|candidate| candidate.id == target)
            {
                return connection_missing();
            }
        }
        if target.is_empty() {
            target = new_connection_id(&provider);
        }
    }
    let Some(builtin) = CATALOGUE.builtin(&kind) else {
        return fail(StatusCode::BAD_REQUEST, "invalid_login", INVALID_LOGIN);
    };
    if !options(&CATALOGUE)
        .iter()
        .any(|option| option.kind == kind && option.auth == auth)
    {
        return fail(StatusCode::BAD_REQUEST, "invalid_login", INVALID_LOGIN);
    }
    let device_id = if auth == "oauth" {
        match login_device(&http.data) {
            Some(id) => id,
            None => {
                return fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "login_device",
                    "Couldn\u{2019}t prepare sign-in on this server.",
                );
            }
        }
    } else {
        String::new()
    };
    if provider.is_empty() {
        let mut suffix = [0u8; 16];
        if !random::fill(&mut suffix) {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server",
                "The server could not complete this request.",
            );
        }
        provider = format!("{kind}-{}", hex(&suffix));
        target = provider.clone();
    }
    let mut token_bytes = [0u8; 16];
    if !random::fill(&mut token_bytes) {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server",
            "The server could not complete this request.",
        );
    }
    let login_id = hex(&token_bytes);
    let (session, cancel_rx) =
        LoginSession::new(login_id.clone(), target.clone(), provider, existing);
    {
        let mut map = http.logins.sessions.lock().unwrap();
        let mut active = 0usize;
        for pending in map.values() {
            let done = pending.state.lock().unwrap().login.done;
            if done {
                continue;
            }
            active += 1;
            if pending.target == target {
                return fail(
                    StatusCode::CONFLICT,
                    "login_pending",
                    "This provider already has a sign-in in progress.",
                );
            }
        }
        if active >= MAX_LOGINS {
            return fail(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_logins",
                "Finish or cancel another sign-in first.",
            );
        }
        map.insert(login_id.clone(), session.clone());
    }
    let api_key_label = builtin
        .api_key
        .clone()
        .unwrap_or_else(|| builtin.name.clone());
    let http_bg = http.clone();
    let session_bg = session.clone();
    tokio::spawn(async move {
        let run = tokio::time::timeout(
            LOGIN_TIMEOUT,
            run_flow(
                &http_bg,
                &session_bg,
                cancel_rx.clone(),
                &kind,
                &auth,
                &api_key_label,
                &device_id,
            ),
        )
        .await;
        let outcome = match run {
            Ok(inner) => inner,
            Err(_) => {
                session_bg.cancel();
                Err(LoginErr::TimedOut)
            }
        };
        session_bg.update(|state| {
            state.login.done = true;
            state.login.prompt = None;
            state.answers.clear();
            match outcome {
                Ok(saved) => {
                    state.login.provider = Some(saved);
                }
                Err(LoginErr::Cancelled) => {
                    state.login.error = "Sign-in cancelled.".into();
                }
                Err(LoginErr::TimedOut) => {
                    state.login.error = "Sign-in timed out. Start again.".into();
                }
                Err(LoginErr::InvalidKey) => {
                    state.login.error =
                        "This API key was rejected. Check it and start sign-in again.".into();
                }
                Err(LoginErr::Failed) => {
                    state.login.error =
                        "Couldn\u{2019}t connect this provider. Start sign-in again.".into();
                }
            }
        });
        let logins = http_bg.logins.clone();
        let id = login_id;
        tokio::spawn(async move {
            tokio::time::sleep(LOGIN_KEPT).await;
            logins.sessions.lock().unwrap().remove(&id);
        });
    });
    let snap = session.snapshot(-1, Duration::ZERO).await;
    json_reply(to_json(&snap))
}

pub(super) async fn read(http: &Http, id: &str, query: Option<&str>) -> Response<Body> {
    let Some(session) = http.logins.find(id) else {
        return fail(StatusCode::NOT_FOUND, "unknown_login", LOGIN_ENDED);
    };
    let after = query
        .and_then(|q| {
            form_urlencoded::parse(q.as_bytes())
                .find(|(k, _)| k == "after")
                .and_then(|(_, v)| v.parse::<i64>().ok())
        })
        .unwrap_or(-1);
    let snap = session.snapshot(after, POLL_TIMEOUT).await;
    json_reply(to_json(&snap))
}

pub(super) async fn answer(http: &Http, id: &str, request: Request<Incoming>) -> Response<Body> {
    let Some(session) = http.logins.find(id) else {
        return fail(StatusCode::NOT_FOUND, "unknown_login", LOGIN_ENDED);
    };
    let mut prompt: i64 = 0;
    let mut value = String::new();
    if let Err(message) = decode_fields(request.into_body(), |field, raw| match field {
        "prompt" => scalar(&mut prompt, raw),
        "value" => scalar(&mut value, raw),
        _ => Err(INVALID_JSON),
    })
    .await
    {
        return fail(StatusCode::BAD_REQUEST, "invalid_request", message);
    }
    let sender = {
        let mut state = session.state.lock().unwrap();
        let matches_current = state
            .login
            .prompt
            .as_ref()
            .is_some_and(|active| active.id == prompt);
        if !matches_current || !state.answers.contains_key(&prompt) {
            return fail(
                StatusCode::CONFLICT,
                "stale_prompt",
                "This step has already moved on.",
            );
        }
        let active = state.login.prompt.as_ref().unwrap();
        if active.kind == "secret" && value.trim().is_empty() {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_key",
                "Enter an API key or token.",
            );
        }
        if active.kind == "select" && !active.options.iter().any(|opt| opt.id == value) {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_choice",
                "Choose one of the listed options.",
            );
        }
        let tx = state.answers.remove(&prompt).unwrap();
        state.login.prompt = None;
        state.login.revision += 1;
        tx
    };
    session.changed.notify_waiters();
    let _ = sender.send(value);
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(full(""))
        .unwrap()
}

pub(super) fn cancel(http: &Http, id: &str) -> Response<Body> {
    let Some(session) = http.logins.find(id) else {
        return fail(StatusCode::NOT_FOUND, "unknown_login", LOGIN_ENDED);
    };
    session.cancel();
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(full(""))
        .unwrap()
}

async fn run_flow(
    http: &Http,
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
    kind: &str,
    auth: &str,
    api_key_label: &str,
    _device_id: &str,
) -> Result<Value, LoginErr> {
    let credential = if auth == "oauth" {
        run_oauth(session, cancel.clone(), kind).await?
    } else {
        run_api_key(session, cancel.clone(), kind, api_key_label).await?
    };
    if *cancel.borrow() {
        return Err(LoginErr::Cancelled);
    }
    finish(http, session, cancel, kind, credential).await
}

async fn run_api_key(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
    kind: &str,
    label: &str,
) -> Result<Credential, LoginErr> {
    match kind {
        "amazon-bedrock" => bedrock_login(session, cancel).await,
        "google-vertex" => vertex_login(session, cancel).await,
        "cloudflare-workers-ai" => cloudflare_login(session, cancel, false).await,
        "cloudflare-ai-gateway" => cloudflare_login(session, cancel, true).await,
        _ => {
            let key = session
                .ask(cancel, "secret", format!("Enter {label}"), "", Vec::new())
                .await?;
            Ok(Credential::api_key(&key))
        }
    }
}

async fn bedrock_login(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    let method = session
        .ask(
            cancel.clone(),
            "select",
            "Select Amazon Bedrock authentication method:",
            "",
            vec![
                choice("bearer-token", "Bearer token"),
                choice("aws-profile", "AWS profile"),
                choice("credential-chain", "Existing AWS credential chain"),
            ],
        )
        .await?;
    if method == "bearer-token" {
        let key = session
            .ask(
                cancel,
                "secret",
                "Enter Amazon Bedrock bearer token",
                "",
                Vec::new(),
            )
            .await?;
        return Ok(Credential::api_key(&key));
    }
    session.notify(LoginEvent {
        kind: "info".into(),
        message:
            "Amazon Bedrock supports AWS profiles, IAM credentials, and role-based credentials."
                .into(),
        url: "https://docs.aws.amazon.com/sdkref/latest/guide/standardized-credentials.html".into(),
        ..Default::default()
    });
    if method == "aws-profile" {
        let profile = session
            .ask(cancel, "text", "Enter AWS profile name", "", Vec::new())
            .await?;
        let mut cred = Credential::api_key("");
        cred.env = Some(BTreeMap::from([(
            b"AWS_PROFILE".to_vec(),
            profile.into_bytes(),
        )]));
        return Ok(cred);
    }
    if method != "credential-chain" {
        return Err(LoginErr::Failed);
    }
    let _ = session
        .ask(
            cancel,
            "text",
            "Configure AWS credentials, then press Enter to continue",
            "",
            Vec::new(),
        )
        .await?;
    Ok(Credential::api_key(""))
}

async fn vertex_login(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    let method = session
        .ask(
            cancel.clone(),
            "select",
            "Select Google Vertex AI authentication method:",
            "",
            vec![
                choice("api-key", "Google Cloud API key"),
                choice("adc", "Application Default Credentials"),
                choice("service-account", "Service account credentials file"),
            ],
        )
        .await?;
    if method == "api-key" {
        let key = session
            .ask(
                cancel,
                "secret",
                "Enter Google Cloud API key",
                "",
                Vec::new(),
            )
            .await?;
        return Ok(Credential::api_key(&key));
    }
    if method != "adc" && method != "service-account" {
        return Err(LoginErr::Failed);
    }
    let msg = if method == "service-account" {
        "Provide a service account credentials file, project, and location."
    } else {
        "Run `gcloud auth application-default login`, then provide the project and location."
    };
    session.notify(LoginEvent {
        kind: "info".into(),
        message: msg.into(),
        url: "https://cloud.google.com/docs/authentication/provide-credentials-adc".into(),
        ..Default::default()
    });
    let project = session
        .ask(
            cancel.clone(),
            "text",
            "Enter Google Cloud project ID",
            "",
            Vec::new(),
        )
        .await?;
    let location = session
        .ask(
            cancel.clone(),
            "text",
            "Enter Google Cloud location",
            "",
            Vec::new(),
        )
        .await?;
    let mut env = BTreeMap::from([
        (b"GOOGLE_CLOUD_PROJECT".to_vec(), project.into_bytes()),
        (b"GOOGLE_CLOUD_LOCATION".to_vec(), location.into_bytes()),
    ]);
    if method == "service-account" {
        let path = session
            .ask(
                cancel,
                "text",
                "Enter service account credentials file path",
                "",
                Vec::new(),
            )
            .await?;
        if !path.is_empty() {
            env.insert(
                b"GOOGLE_APPLICATION_CREDENTIALS".to_vec(),
                path.into_bytes(),
            );
        }
    }
    let mut cred = Credential::api_key("");
    cred.env = Some(env);
    Ok(cred)
}

async fn cloudflare_login(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
    gateway: bool,
) -> Result<Credential, LoginErr> {
    let key = session
        .ask(
            cancel.clone(),
            "secret",
            "Enter Cloudflare API key",
            "",
            Vec::new(),
        )
        .await?;
    let account = session
        .ask(
            cancel.clone(),
            "text",
            "Enter Cloudflare account ID",
            "",
            Vec::new(),
        )
        .await?;
    let mut env = BTreeMap::from([(b"CLOUDFLARE_ACCOUNT_ID".to_vec(), account.into_bytes())]);
    if gateway {
        let gw = session
            .ask(
                cancel,
                "text",
                "Enter Cloudflare AI Gateway ID",
                "",
                Vec::new(),
            )
            .await?;
        env.insert(b"CLOUDFLARE_GATEWAY_ID".to_vec(), gw.into_bytes());
    }
    let mut cred = Credential::api_key(&key);
    cred.env = Some(env);
    Ok(cred)
}

async fn run_oauth(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
    kind: &str,
) -> Result<Credential, LoginErr> {
    match kind {
        "anthropic" => oauth_anthropic(session, cancel).await,
        "openrouter" => oauth_openrouter(session, cancel).await,
        "openai" | "openai-codex" => oauth_openai(session, cancel).await,
        "github-copilot" => oauth_copilot(session, cancel).await,
        _ => Err(LoginErr::Failed),
    }
}

fn generate_pkce() -> Result<(String, String), LoginErr> {
    let mut bytes = [0u8; 32];
    if !random::fill(&mut bytes) {
        return Err(LoginErr::Failed);
    }
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let challenge = URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, verifier.as_bytes()));
    Ok((verifier, challenge))
}

async fn bind_callback(
    preferred_port: u16,
    path: String,
    expected_state: Option<String>,
) -> Option<(String, oneshot::Receiver<String>, watch::Sender<bool>)> {
    let listener = match TcpListener::bind(("127.0.0.1", preferred_port)).await {
        Ok(l) => l,
        Err(_) if preferred_port != 0 => TcpListener::bind(("127.0.0.1", 0)).await.ok()?,
        Err(_) => return None,
    };
    let port = listener.local_addr().ok()?.port();
    let redirect = format!("http://localhost:{port}{path}");
    let (code_tx, code_rx) = oneshot::channel();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut code_tx = Some(code_tx);
        loop {
            let accepted = tokio::select! {
                _ = stop_rx.wait_for(|s| *s) => break,
                res = listener.accept() => res,
            };
            let Ok((mut socket, _)) = accepted else {
                break;
            };
            let mut buf = [0u8; 4096];
            let Ok(n) = socket.read(&mut buf).await else {
                continue;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let Some(target) = req.lines().next().and_then(|l| l.split_whitespace().nth(1)) else {
                continue;
            };
            let (req_path, query) = target.split_once('?').unwrap_or((target, ""));
            if req_path != path {
                let _ = socket
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    .await;
                continue;
            }
            let mut code = String::new();
            let mut state = String::new();
            for (k, v) in form_urlencoded::parse(query.as_bytes()) {
                if k == "code" {
                    code = v.into_owned();
                } else if k == "state" {
                    state = v.into_owned();
                }
            }
            let state_ok = expected_state.as_deref().is_none_or(|exp| exp == state);
            if !code.is_empty() && state_ok {
                let body = "<html><body><h1>Sign-in complete</h1><p>You can close this tab and return to Polymux.</p></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                if let Some(tx) = code_tx.take() {
                    let _ = tx.send(code);
                }
                break;
            } else {
                let _ = socket
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        }
    });
    Some((redirect, code_rx, stop_tx))
}

fn parse_code_and_state(input: &str) -> (String, Option<String>) {
    let v = input.trim();
    if let Ok(parsed) = url::Url::parse(v) {
        let mut code = String::new();
        let mut state = None;
        for (k, val) in parsed.query_pairs() {
            if k == "code" {
                code = val.into_owned();
            } else if k == "state" {
                state = Some(val.into_owned());
            }
        }
        return (code, state);
    }
    if let Some((c, s)) = v.split_once('#') {
        return (c.to_owned(), Some(s.to_owned()));
    }
    if v.contains("code=") {
        let mut code = String::new();
        let mut state = None;
        for (k, val) in form_urlencoded::parse(v.as_bytes()) {
            if k == "code" {
                code = val.into_owned();
            } else if k == "state" {
                state = Some(val.into_owned());
            }
        }
        return (code, state);
    }
    (v.to_owned(), None)
}

async fn oauth_anthropic(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
    const SCOPES: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
    let method = session
        .ask(
            cancel.clone(),
            "select",
            "Select Anthropic login method:",
            "",
            vec![
                choice("browser", "Browser login (default)"),
                choice("copy_code", "Copy code login (headless)"),
            ],
        )
        .await?;
    let (verifier, challenge) = generate_pkce()?;
    let (redirect_uri, callback_rx, callback_stop) = if method == "copy_code" {
        (
            "https://platform.claude.com/oauth/code/callback".to_owned(),
            None,
            None,
        )
    } else if let Some((uri, rx, stop)) =
        bind_callback(53692, "/callback".into(), Some(verifier.clone())).await
    {
        (uri, Some(rx), Some(stop))
    } else {
        ("http://localhost:53692/callback".to_owned(), None, None)
    };
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("code", "true")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", SCOPES)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &verifier)
        .finish();
    session.notify(LoginEvent {
        kind: "auth_url".into(),
        url: format!("https://claude.ai/oauth/authorize?{query}"),
        instructions: "Complete login in your browser. If the browser is on another machine, paste the final redirect URL here.".into(),
        ..Default::default()
    });
    let placeholder = if method == "copy_code" {
        "code#state"
    } else {
        redirect_uri.as_str()
    };
    let raw_input = race_callback_or_manual(
        session,
        cancel.clone(),
        callback_rx,
        callback_stop,
        "Complete login in your browser, or paste the authorization code / redirect URL here:",
        placeholder,
    )
    .await?;
    let (code, pasted_state) = parse_code_and_state(&raw_input);
    let state = pasted_state.unwrap_or_else(|| verifier.clone());
    let body = serde_json::json!({
        "grant_type": "authorization_code",
        "client_id": CLIENT_ID,
        "code": code,
        "state": state,
        "redirect_uri": redirect_uri,
        "code_verifier": verifier,
    })
    .to_string();
    let resp = discovery_client()
        .post("https://platform.claude.com/v1/oauth/token")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| LoginErr::Failed)?;
    if !resp.status().is_success() {
        return Err(LoginErr::Failed);
    }
    let doc: Value = resp
        .bytes()
        .await
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or(LoginErr::Failed)?;
    let access = doc
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let refresh = doc
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expires_in = doc
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    if access.is_empty() {
        return Err(LoginErr::Failed);
    }
    Ok(oauth_credential(
        access,
        refresh,
        now_millis() + expires_in * 1000 - 5 * 60 * 1000,
    ))
}

async fn oauth_openrouter(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    let (verifier, challenge) = generate_pkce()?;
    let mut suffix = [0u8; 16];
    if !random::fill(&mut suffix) {
        return Err(LoginErr::Failed);
    }
    let path = format!("/oauth/callback/{}", hex(&suffix));
    let (redirect_uri, callback_rx, callback_stop) = bind_callback(0, path, None)
        .await
        .map(|(u, r, s)| (u, Some(r), Some(s)))
        .ok_or(LoginErr::Failed)?;
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("callback_url", &redirect_uri)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .finish();
    session.notify(LoginEvent {
        kind: "auth_url".into(),
        url: format!("https://openrouter.ai/auth?{query}"),
        ..Default::default()
    });
    let raw_input = race_callback_or_manual(
        session,
        cancel,
        callback_rx,
        callback_stop,
        "Complete sign-in in your browser, or paste the authorization code / redirect URL here:",
        &redirect_uri,
    )
    .await?;
    let (code, _) = parse_code_and_state(&raw_input);
    let body = serde_json::json!({
        "code": code,
        "code_verifier": verifier,
        "code_challenge_method": "S256",
    })
    .to_string();
    let resp = discovery_client()
        .post("https://openrouter.ai/api/v1/auth/keys")
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| LoginErr::Failed)?;
    if !resp.status().is_success() {
        return Err(LoginErr::Failed);
    }
    let doc: Value = resp
        .bytes()
        .await
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or(LoginErr::Failed)?;
    let key = doc.get("key").and_then(Value::as_str).unwrap_or("");
    if key.is_empty() {
        return Err(LoginErr::Failed);
    }
    Ok(oauth_credential(key, "", (1i64 << 53) - 1))
}

async fn oauth_openai(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
    let method = session
        .ask(
            cancel.clone(),
            "select",
            "Select OpenAI Codex login method:",
            "",
            vec![
                choice("browser", "Browser login (default)"),
                choice("device_code", "Device code login (headless)"),
            ],
        )
        .await?;
    if method == "device_code" {
        return Err(LoginErr::Failed);
    }
    let (verifier, challenge) = generate_pkce()?;
    let mut state_bytes = [0u8; 16];
    if !random::fill(&mut state_bytes) {
        return Err(LoginErr::Failed);
    }
    let state = hex(&state_bytes);
    let (redirect_uri, callback_rx, callback_stop) =
        match bind_callback(1455, "/auth/callback".into(), Some(state.clone())).await {
            Some((u, r, s)) => (u, Some(r), Some(s)),
            None => ("http://localhost:1455/auth/callback".to_owned(), None, None),
        };
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", "openid profile email offline_access")
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .finish();
    session.notify(LoginEvent {
        kind: "auth_url".into(),
        url: format!("https://auth.openai.com/oauth/authorize?{query}"),
        instructions: "A browser window should open. Complete login to finish.".into(),
        ..Default::default()
    });
    let raw_input = race_callback_or_manual(
        session,
        cancel,
        callback_rx,
        callback_stop,
        "Complete login in your browser, or paste the authorization code / redirect URL here:",
        &redirect_uri,
    )
    .await?;
    let (code, _) = parse_code_and_state(&raw_input);
    let form = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("code", &code)
        .append_pair("code_verifier", &verifier)
        .append_pair("redirect_uri", &redirect_uri)
        .finish();
    let resp = discovery_client()
        .post("https://auth.openai.com/oauth/token")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .map_err(|_| LoginErr::Failed)?;
    if !resp.status().is_success() {
        return Err(LoginErr::Failed);
    }
    let doc: Value = resp
        .bytes()
        .await
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or(LoginErr::Failed)?;
    let access = doc
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let refresh = doc
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expires_in = doc
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    if access.is_empty() {
        return Err(LoginErr::Failed);
    }
    Ok(oauth_credential(
        access,
        refresh,
        now_millis() + expires_in * 1000,
    ))
}

async fn oauth_copilot(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    let _domain = session
        .ask(
            cancel,
            "text",
            "GitHub Enterprise domain (leave blank for github.com)",
            "github.example.com",
            Vec::new(),
        )
        .await?;
    Err(LoginErr::Failed)
}

async fn race_callback_or_manual(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
    callback_rx: Option<oneshot::Receiver<String>>,
    callback_stop: Option<watch::Sender<bool>>,
    message: &str,
    placeholder: &str,
) -> Result<String, LoginErr> {
    let manual = session.ask(cancel, "manual_code", message, placeholder, Vec::new());
    let result = match callback_rx {
        Some(rx) => {
            tokio::select! {
                Ok(code) = rx => Ok(code),
                res = manual => res,
            }
        }
        None => manual.await,
    };
    if let Some(stop) = callback_stop {
        stop.send_replace(true);
    }
    result
}

fn oauth_credential(access: &str, refresh: &str, expires: i64) -> Credential {
    Credential {
        kind: b"oauth".to_vec(),
        access: access.as_bytes().to_vec(),
        refresh: refresh.as_bytes().to_vec(),
        expires,
        ..Default::default()
    }
}

async fn finish(
    http: &Http,
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
    kind: &str,
    credential: Credential,
) -> Result<Value, LoginErr> {
    let settings = &http.settings;
    let Some(builtin) = CATALOGUE.builtin(kind) else {
        return Err(LoginErr::Failed);
    };
    if kind == "groq" && credential.is_api_key() {
        let key = String::from_utf8_lossy(&credential.key);
        let resp = discovery_client()
            .get(format!("{}/models", builtin.base_url))
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .map_err(|_| LoginErr::Failed)?;
        match resp.status().as_u16() {
            200..=299 => {}
            401 | 403 => return Err(LoginErr::InvalidKey),
            _ => return Err(LoginErr::Failed),
        }
    }
    let _lock = GUARD.lock().await;
    if *cancel.borrow() {
        return Err(LoginErr::Cancelled);
    }
    let mut list = settings.store.providers();
    let idx = match list.iter().position(|p| p.id == session.provider) {
        Some(i) => i,
        None if session.existing => return Err(LoginErr::Failed),
        None => {
            let order = list.len() as i64;
            list.push(Provider {
                id: session.provider.clone(),
                kind: kind.to_owned(),
                name: builtin.name.clone(),
                base_url: builtin.base_url.clone(),
                enabled: true,
                order,
                models: GoList(Some(Vec::new())),
                ..Default::default()
            });
            list.len() - 1
        }
    };
    if list[idx].kind != kind {
        return Err(LoginErr::Failed);
    }
    let already = list[idx]
        .connections
        .0
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|c| c.id == session.target);
    if !already {
        let name = if credential.is_api_key() {
            next_name(&list[idx], "API key")
        } else if !list[idx]
            .connections
            .0
            .as_deref()
            .unwrap_or_default()
            .is_empty()
        {
            next_name(&list[idx], &builtin.name)
        } else {
            String::new()
        };
        list[idx]
            .connections
            .0
            .get_or_insert_with(Vec::new)
            .push(ProviderConnection {
                id: session.target.clone(),
                name,
                enabled: true,
                status: String::new(),
                key_hint: String::new(),
            });
    }
    let account = format!("{PREFIX}{}", session.target);
    let key_dir = settings.key_dir.clone();
    let auth_kind = if credential.is_oauth() {
        AuthKind::OAuth
    } else if credential.is_api_key() {
        AuthKind::ApiKey
    } else {
        AuthKind::Empty
    };
    let cred_clone = credential.clone();
    let previous = tokio::task::block_in_place(|| {
        let mut store = Credentials::new(Keychain::new(key_dir.clone()));
        let mut prev = None;
        let (_, err) = store.modify(&account, |current| {
            prev = current.cloned();
            Ok(Some(cred_clone))
        });
        err.map_or(Ok(prev), |_| Err(()))
    })
    .map_err(|_| LoginErr::Failed)?;
    let existing_models = list[idx].models.0.as_deref().unwrap_or_default();
    if let Some(updated_models) = catalogue_models(&CATALOGUE, kind, auth_kind, existing_models) {
        list[idx].models = GoList(Some(updated_models));
    }
    let saved_copy = list[idx].clone();
    if save(settings, &mut list).is_err() {
        let _ = tokio::task::block_in_place(|| {
            let mut store = Credentials::new(Keychain::new(key_dir));
            match previous {
                None => {
                    let _ = store.delete(&account);
                }
                Some(prev) => {
                    let _ = store.modify(&account, |_| Ok(Some(prev.clone())));
                }
            }
        });
        return Err(LoginErr::Failed);
    }
    let json = projection(settings, &saved_copy).ok_or(LoginErr::Failed)?;
    serde_json::from_str(&json).map_err(|_| LoginErr::Failed)
}

fn choice(id: &str, label: &str) -> LoginChoice {
    LoginChoice {
        id: id.into(),
        label: label.into(),
        description: String::new(),
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Go's `loginDevice`: the stable sign-in ID saved under the data directory.
fn login_device(dir: &Path) -> Option<String> {
    let path = dir.join("provider-device");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        return Some(existing.trim().to_owned());
    }
    std::fs::create_dir_all(dir).ok()?;
    let mut bytes = [0u8; 16];
    if !random::fill(&mut bytes) {
        return None;
    }
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let id = format!(
        "{}-{}-{}-{}-{}",
        hex(&bytes[..4]),
        hex(&bytes[4..6]),
        hex(&bytes[6..8]),
        hex(&bytes[8..10]),
        hex(&bytes[10..]),
    );
    std::fs::write(&path, &id).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Some(id)
}
