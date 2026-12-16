//! Live provider sign-in sessions (`POST /providers/logins`, `GET`, `/answer`, `DELETE`).
//! Ports Go's `provider_login.go`, PiG's API-key login flows, and core OAuth PKCE/device flows.

use super::scope::{
    GUARD, INVALID_LOGIN, LOGIN_ENDED, connection_missing, decode_fields, discovery_client,
    projection, save,
};
use super::{CATALOGUE, Http, json_reply, oauth_page, scalar};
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

#[derive(Debug)]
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
    device_id: &str,
) -> Result<Value, LoginErr> {
    let credential = if auth == "oauth" {
        run_oauth(session, cancel.clone(), kind, device_id).await
    } else {
        run_api_key(session, cancel.clone(), kind, api_key_label).await
    };
    // PiG reports a cancelled sign-in's cause whatever error the flow raised.
    if *cancel.borrow() {
        return Err(LoginErr::Cancelled);
    }
    let credential = credential?;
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
    device_id: &str,
) -> Result<Credential, LoginErr> {
    match kind {
        "anthropic" => oauth_anthropic(session, cancel).await,
        "openrouter" => oauth_openrouter(session, cancel).await,
        "openai" => oauth_chatgpt(session, cancel, device_id).await,
        "openai-codex" => oauth_openai(session, cancel).await,
        "github-copilot" => oauth_copilot(session, cancel).await,
        "kimi-coding" => kimi_login(session, cancel).await,
        "meta" => meta_login(session, cancel).await,
        "xai" => xai_login(session, cancel).await,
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

/// Finishes a sign-in with the code a browser callback carried, before the page is sent.
type Complete = std::sync::Arc<
    dyn Fn(
            String,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

/// How a browser callback ended: the code (or, with a `Complete`, its result) and whether it was completed.
type Delivered = Result<(String, bool), String>;

/// What PiG's loopback server takes: where it listens and what it expects.
struct CallbackSpec {
    provider: &'static str,
    port: u16,
    /// Anthropic's sign-in takes any loopback port when its own is busy; the others fail without one.
    free_port_fallback: bool,
    path: String,
    expected_state: Option<String>,
    /// The host the redirect URI names (the server itself listens on the IPv4 loopback).
    redirect_host: &'static str,
    complete: Option<Complete>,
}

/// One response of PiG's callback server: its page, with the headers it sets.
fn page_reply(status: &str, html: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{html}",
        html.len()
    )
    .into_bytes()
}

/// A request's method, pathname and query, read as Node's `new URL(request.url, base)` does.
fn request_target(request: &str, base: &str) -> Option<(String, String, Vec<(String, String)>)> {
    let line = request.lines().next()?;
    let mut words = line.split_whitespace();
    let method = words.next()?.to_owned();
    let target = words.next()?;
    let Some(resolved) = url::Url::parse(base)
        .ok()
        .and_then(|base| base.join(target).ok())
    else {
        return Some((method, String::new(), Vec::new()));
    };
    let query = resolved
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    Some((method, resolved.path().to_owned(), query))
}

fn first<'a>(query: &'a [(String, String)], name: &str) -> &'a str {
    query
        .iter()
        .find(|(key, _)| key == name)
        .map_or("", |(_, value)| value.as_str())
}

async fn bind_callback(
    spec: CallbackSpec,
) -> Option<(String, oneshot::Receiver<Delivered>, watch::Sender<bool>)> {
    let listener = match TcpListener::bind(("127.0.0.1", spec.port)).await {
        Ok(l) => l,
        Err(_) if spec.free_port_fallback => TcpListener::bind(("127.0.0.1", 0)).await.ok()?,
        Err(_) => return None,
    };
    let port = listener.local_addr().ok()?.port();
    let redirect = format!("http://{}:{port}{}", spec.redirect_host, spec.path);
    let (done_tx, done_rx) = oneshot::channel();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut done = Some(done_tx);
        let mut claimed = false;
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
            let request = String::from_utf8_lossy(&buf[..n]);
            let Some((method, pathname, query)) = request_target(&request, "http://localhost")
            else {
                continue;
            };
            let settled = done.is_none();
            let reply = if method != "GET" || pathname != spec.path {
                page_reply(
                    "404 Not Found",
                    &oauth_page::failure("Callback route not found.", ""),
                )
            } else if spec
                .expected_state
                .as_deref()
                .is_some_and(|expected| first(&query, "state") != expected)
            {
                page_reply(
                    "400 Bad Request",
                    &oauth_page::failure("State mismatch.", ""),
                )
            } else if claimed || settled {
                page_reply(
                    "409 Conflict",
                    &oauth_page::failure("This sign-in has already been handled.", ""),
                )
            } else if !first(&query, "error").is_empty() {
                let failure = first(&query, "error");
                let description = query
                    .iter()
                    .find(|(key, _)| key == "error_description")
                    .map_or(failure, |(_, value)| value.as_str());
                if let Some(tx) = done.take() {
                    let _ = tx.send(Err(format!(
                        "{} authorization failed: {description}",
                        spec.provider
                    )));
                }
                page_reply(
                    "400 Bad Request",
                    &oauth_page::failure(
                        &format!("{} authorization failed.", spec.provider),
                        description,
                    ),
                )
            } else if first(&query, "code").is_empty() {
                page_reply(
                    "400 Bad Request",
                    &oauth_page::failure("Missing authorization code.", ""),
                )
            } else {
                claimed = true;
                let code = first(&query, "code").to_owned();
                let outcome = match &spec.complete {
                    Some(complete) => complete(code).await.map(|value| (value, true)),
                    None => Ok((code, false)),
                };
                match outcome {
                    Err(error) => {
                        let reply = page_reply(
                            "502 Bad Gateway",
                            &oauth_page::failure(
                                &format!("{} sign-in failed.", spec.provider),
                                &error,
                            ),
                        );
                        if let Some(tx) = done.take() {
                            let _ = tx.send(Err(error));
                        }
                        reply
                    }
                    Ok(value) => {
                        if let Some(tx) = done.take() {
                            let _ = tx.send(Ok(value));
                        }
                        page_reply(
                            "200 OK",
                            &oauth_page::success(&format!(
                                "Signed in to {}. You may now close this page.",
                                spec.provider
                            )),
                        )
                    }
                }
            };
            let _ = socket.write_all(&reply).await;
        }
    });
    Some((redirect, done_rx, stop_tx))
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
    } else if let Some((uri, rx, stop)) = bind_callback(CallbackSpec {
        provider: "Anthropic",
        port: 53692,
        free_port_fallback: true,
        path: "/callback".into(),
        expected_state: Some(verifier.clone()),
        redirect_host: "localhost",
        complete: None,
    })
    .await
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
    .await?
    .0;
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

/// PiG's `exchangeOpenRouterCode`: the code for the API key a sign-in stores.
async fn openrouter_exchange(code: &str, verifier: &str) -> Result<String, ()> {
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
        .map_err(|_| ())?;
    if !resp.status().is_success() {
        return Err(());
    }
    let doc: Value = resp
        .bytes()
        .await
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or(())?;
    let key = doc.get("key").and_then(Value::as_str).unwrap_or("");
    if key.is_empty() {
        return Err(());
    }
    Ok(key.to_owned())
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
    // The browser's page waits for the exchange, so a failure shows on it, as in PiG.
    let exchange_verifier = verifier.clone();
    let complete: Complete = std::sync::Arc::new(move |code| {
        let verifier = exchange_verifier.clone();
        Box::pin(async move {
            openrouter_exchange(&code, &verifier)
                .await
                .map_err(|()| "OpenRouter code exchange failed".to_owned())
        })
    });
    let (redirect_uri, callback_rx, callback_stop) = bind_callback(CallbackSpec {
        provider: "OpenRouter",
        port: 0,
        free_port_fallback: false,
        path,
        expected_state: None,
        redirect_host: "127.0.0.1",
        complete: Some(complete),
    })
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
    let (value, completed) = race_callback_or_manual(
        session,
        cancel,
        callback_rx,
        callback_stop,
        "Complete sign-in in your browser, or paste the authorization code / redirect URL here:",
        &redirect_uri,
    )
    .await?;
    let key = if completed {
        value
    } else {
        let (code, _) = parse_code_and_state(&value);
        openrouter_exchange(&code, &verifier)
            .await
            .map_err(|()| LoginErr::Failed)?
    };
    Ok(oauth_credential(&key, "", (1i64 << 53) - 1))
}

async fn oauth_openai(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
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
        return openai_device(session, cancel).await;
    }
    let (verifier, challenge) = generate_pkce()?;
    let mut state_bytes = [0u8; 16];
    if !random::fill(&mut state_bytes) {
        return Err(LoginErr::Failed);
    }
    let state = hex(&state_bytes);
    let (redirect_uri, callback_rx, callback_stop) = match bind_callback(CallbackSpec {
        provider: "OpenAI",
        port: 1455,
        free_port_fallback: false,
        path: "/auth/callback".into(),
        expected_state: Some(state.clone()),
        redirect_host: "localhost",
        complete: None,
    })
    .await
    {
        Some((u, r, s)) => (u, Some(r), Some(s)),
        None => ("http://localhost:1455/auth/callback".to_owned(), None, None),
    };
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("response_type", "code")
        .append_pair("client_id", OPENAI_CLIENT_ID)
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
    .await?
    .0;
    let (code, _) = parse_code_and_state(&raw_input);
    let form = form_fields(&[
        ("grant_type", "authorization_code"),
        ("client_id", OPENAI_CLIENT_ID),
        ("code", &code),
        ("code_verifier", &verifier),
        ("redirect_uri", &redirect_uri),
    ]);
    openai_token(form).await
}

const CHATGPT_AUTHORIZE: &str = "https://auth.openai.com/api/accounts/authorize";
const CHATGPT_SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const CHATGPT_PORT: u16 = 1455;

async fn oauth_chatgpt(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
    device_id: &str,
) -> Result<Credential, LoginErr> {
    let hosts = super::oauth::Hosts::live();
    chatgpt_flow(
        session,
        cancel,
        device_id,
        &hosts.chatgpt_token,
        CHATGPT_PORT,
    )
    .await
}

/// The URN OpenAI knows an installation by, from its UUID.
fn chatgpt_host_id(device_id: &str) -> Option<String> {
    let groups: Vec<&str> = device_id.split('-').collect();
    let sizes = [8, 4, 4, 4, 12];
    let valid = groups.len() == sizes.len()
        && groups.iter().zip(sizes).all(|(group, size)| {
            group.len() == size && group.bytes().all(|b| b.is_ascii_hexdigit())
        });
    valid.then(|| format!("urn:uuid:{}", device_id.to_ascii_lowercase()))
}

/// What a ChatGPT callback must carry: the code, the state this sign-in issued
/// and the client ID OpenAI registered for it.
fn chatgpt_callback(
    query: &[(String, String)],
    state: &str,
) -> Result<(String, String), &'static str> {
    let code = first(query, "code");
    if code.is_empty() {
        return Err("Missing authorization code");
    }
    let given = first(query, "state");
    if given.is_empty() {
        return Err("Missing OAuth state");
    }
    if given != state {
        return Err("OAuth state mismatch");
    }
    let client =
        first(query, "client_id").trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if client.is_empty() {
        return Err("OpenAI OAuth registration callback did not contain an issued client ID");
    }
    Ok((code.to_owned(), client.to_owned()))
}

/// PiG's ChatGPT callback server: one loopback listener that answers every request until a valid callback or the
/// provider's error settles the sign-in, and sends what it found down `found`.
fn chatgpt_callback_server(
    listener: TcpListener,
    expected: String,
    redirect_base: String,
    mut stop_rx: watch::Receiver<bool>,
    found_tx: oneshot::Sender<Result<(String, String), ()>>,
) {
    tokio::spawn(async move {
        let mut found = Some(found_tx);
        loop {
            let accepted = tokio::select! {
                _ = stop_rx.wait_for(|stop| *stop) => break,
                accepted = listener.accept() => accepted,
            };
            let Ok((mut socket, _)) = accepted else { break };
            let mut buffer = [0u8; 4096];
            let Ok(read) = socket.read(&mut buffer).await else {
                continue;
            };
            let request = String::from_utf8_lossy(&buffer[..read]);
            // PiG's ChatGPT server reads the target against its own redirect URI and sets no
            // cache header; any method reaches the route.
            let Some((_, route, query)) = request_target(&request, &redirect_base) else {
                continue;
            };
            let reply = |status: &str, html: &str| {
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                )
            };
            if route != "/auth/callback" {
                let page = oauth_page::failure("Callback route not found.", "");
                let _ = socket
                    .write_all(reply("404 Not Found", &page).as_bytes())
                    .await;
                continue;
            }
            let failure = first(&query, "error");
            if !failure.is_empty() {
                let page =
                    oauth_page::failure("ChatGPT was not connected.", &format!("Error: {failure}"));
                let _ = socket
                    .write_all(reply("400 Bad Request", &page).as_bytes())
                    .await;
                if let Some(tx) = found.take() {
                    let _ = tx.send(Err(()));
                }
                break;
            }
            match chatgpt_callback(&query, &expected) {
                Ok(result) => {
                    let page = oauth_page::success(
                        "ChatGPT authentication completed. You can close this window.",
                    );
                    let _ = socket.write_all(reply("200 OK", &page).as_bytes()).await;
                    if let Some(tx) = found.take() {
                        let _ = tx.send(Ok(result));
                    }
                    break;
                }
                Err(message) => {
                    let page = oauth_page::failure(message, "");
                    let _ = socket
                        .write_all(reply("400 Bad Request", &page).as_bytes())
                        .await;
                }
            }
        }
    });
}

/// PiG's `LoginOpenAIChatGPT`: Sign in with ChatGPT registers a client per
/// sign-in, so the callback names the client ID the token exchange and every
/// later refresh must use.
async fn chatgpt_flow(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
    device_id: &str,
    token_url: &str,
    port: u16,
) -> Result<Credential, LoginErr> {
    let host = chatgpt_host_id(device_id).ok_or(LoginErr::Failed)?;
    let (verifier, challenge) = generate_pkce()?;
    let mut bytes = [0u8; 64];
    if !random::fill(&mut bytes) {
        return Err(LoginErr::Failed);
    }
    let state = URL_SAFE_NO_PAD.encode(&bytes[..32]);
    let nonce = URL_SAFE_NO_PAD.encode(&bytes[32..]);
    // A port someone else holds fails the sign-in: the callback would reach them.
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|_| LoginErr::Failed)?;
    let port = listener.local_addr().map_err(|_| LoginErr::Failed)?.port();
    let redirect = format!("http://127.0.0.1:{port}/auth/callback");
    let (found_tx, found_rx) = oneshot::channel::<Result<(String, String), ()>>();
    let (stop_tx, stop_rx) = watch::channel(false);
    chatgpt_callback_server(listener, state.clone(), redirect.clone(), stop_rx, found_tx);
    let authorize = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", "dynamic_agent_client")
        .append_pair("agent_name_hint", "Polymux")
        .append_pair("ext_agent_host_id", &host)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect)
        .append_pair("resource", super::oauth::CHATGPT_RESOURCE)
        .append_pair("scope", CHATGPT_SCOPE)
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("nonce", &nonce)
        .finish();
    session.notify(LoginEvent {
        kind: "auth_url".into(),
        url: format!("{CHATGPT_AUTHORIZE}?{authorize}"),
        instructions: "Complete sign-in in your browser. If the callback does not complete, paste the final redirect URL here.".into(),
        ..Default::default()
    });
    let manual = session.ask(
        cancel,
        "manual_code",
        "Complete login in your browser, or paste the final redirect URL here:",
        redirect.as_str(),
        Vec::new(),
    );
    let outcome = tokio::select! {
        Ok(found) = found_rx => found.map_err(|()| LoginErr::Failed),
        pasted = manual => pasted.and_then(|input| chatgpt_pasted(&input, &redirect, &state)),
    };
    stop_tx.send_replace(true);
    let (code, issued) = outcome?;
    session.notify(LoginEvent {
        kind: "progress".into(),
        message: "Exchanging authorization code for tokens...".into(),
        ..Default::default()
    });
    let value = super::oauth::chatgpt_token(
        &discovery_client(),
        token_url,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &issued),
            ("code", &code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect),
            ("resource", super::oauth::CHATGPT_RESOURCE),
        ],
    )
    .await
    .map_err(|_| LoginErr::Failed)?;
    if value
        .get("id_token")
        .and_then(Value::as_str)
        .is_none_or(|token| token.trim().is_empty())
    {
        return Err(LoginErr::Failed);
    }
    super::oauth::chatgpt_credential(&value, &issued).map_err(|_| LoginErr::Failed)
}

/// A pasted redirect URL: it must be this sign-in's callback, with no error. A refusal ends the sign-in like any
/// other failure, so the person sees one message; the reason is PiG's own text for a log.
fn chatgpt_pasted(input: &str, redirect: &str, state: &str) -> Result<(String, String), LoginErr> {
    chatgpt_paste(input, redirect, state).map_err(|_| LoginErr::Failed)
}

/// JavaScript's String.prototype.trim: white space and line terminators, with the byte order mark.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// PiG's `chatgptResultFromManualInput`: the code and issued client of a pasted callback, or why it is refused.
fn chatgpt_paste(input: &str, redirect: &str, state: &str) -> Result<(String, String), String> {
    let pasted = url::Url::parse(js_trim(input))
        .map_err(|_| "Paste the full callback URL from the browser".to_owned())?;
    let expected = url::Url::parse(redirect).map_err(|error| error.to_string())?;
    if pasted.origin() != expected.origin() || pasted.path() != expected.path() {
        return Err(format!(
            "The pasted callback URL must start with {redirect}"
        ));
    }
    let query: Vec<(String, String)> = pasted
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let failure = first(&query, "error");
    if !failure.is_empty() {
        return Err(format!("ChatGPT authorization failed: {failure}"));
    }
    chatgpt_callback(&query, state).map_err(str::to_owned)
}

/// Exchanges an OpenAI authorization code for the credential a sign-in stores.
async fn openai_token(form: String) -> Result<Credential, LoginErr> {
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
    // Codex's sign-in is for one ChatGPT account, which the access token names.
    let account = super::oauth::codex_account_id(access);
    if account.is_empty() {
        return Err(LoginErr::Failed);
    }
    let mut credential = super::oauth::credential(
        access,
        refresh,
        (now_millis() + expires_in * 1000) as f64,
        &["type", "access", "refresh", "expires", "accountId"],
    );
    credential.account_id = account.into_bytes();
    Ok(credential)
}

async fn oauth_copilot(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    let domain = session
        .ask(
            cancel.clone(),
            "text",
            "GitHub Enterprise URL/domain",
            "company.ghe.com",
            Vec::new(),
        )
        .await?;
    let hosts = super::oauth::Hosts::live();
    copilot_flow(session, cancel, &hosts.copilot, domain.trim()).await
}

/// GitHub's OAuth client for Copilot, as PiG decodes it.
const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";

/// PiG's `LoginGitHubCopilot`: the device flow against github.com or an enterprise
/// domain, the Copilot token exchange, and the account's model list, enabling
/// the models whose policy is still unconfigured.
async fn copilot_flow(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
    hosts: &super::oauth::CopilotHosts,
    entered: &str,
) -> Result<Credential, LoginErr> {
    use super::oauth;
    let mut domain = "github.com".to_owned();
    let mut enterprise = String::new();
    if !entered.is_empty() {
        let normalized = oauth::normalize_domain(entered);
        if normalized.is_empty() {
            return Err(LoginErr::Failed);
        }
        domain = normalized.clone();
        enterprise = normalized;
    }
    let base = hosts
        .login
        .clone()
        .unwrap_or_else(|| format!("https://{domain}"));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("GitHubCopilotChat/0.35.0")
        .build()
        .unwrap_or_default();
    let (status, value) = post_device(
        &client,
        &DeviceRequest {
            url: &format!("{base}/login/device/code"),
            body: form_fields(&[("client_id", COPILOT_CLIENT_ID), ("scope", "read:user")]),
            json: false,
        },
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(LoginErr::Failed);
    }
    let (Some(device), Some(code), Some(uri), Some(expires)) = (
        member(&value, "device_code"),
        member(&value, "user_code"),
        member(&value, "verification_uri"),
        number(&value, "expires_in"),
    ) else {
        return Err(LoginErr::Failed);
    };
    // An interval that is present has to be a number.
    let interval = match value.get("interval") {
        None => None,
        Some(_) => Some(number(&value, "interval").ok_or(LoginErr::Failed)?),
    };
    let verification = trusted_url(uri, false);
    if verification.is_empty() {
        return Err(LoginErr::Failed);
    }
    session.notify(LoginEvent {
        kind: "device_code".into(),
        user_code: code.into(),
        verification_uri: verification,
        ..Default::default()
    });
    let request = DeviceRequest {
        url: &format!("{base}/login/oauth/access_token"),
        body: form_fields(&[
            ("client_id", COPILOT_CLIENT_ID),
            ("device_code", device),
            ("grant_type", DEVICE_GRANT),
        ]),
        json: false,
    };
    let github_token = poll_device(
        &cancel,
        &client,
        interval.unwrap_or(DEVICE_WAIT),
        Some(expires),
        true,
        &request,
        copilot_step,
    )
    .await?;
    let mut credential = oauth::copilot_access(&client, hosts, &github_token, &enterprise)
        .await
        .map_err(|_| LoginErr::Failed)?;
    let access = String::from_utf8_lossy(&credential.access).into_owned();
    // The catalogue is not best effort: a failure fails the sign-in.
    let catalogue = oauth::copilot_models(
        &client,
        hosts,
        &access,
        &enterprise,
        oauth::Retry {
            max_retries: 2,
            max_elapsed: Duration::from_secs(5),
        },
        &super::scope::copilot_model_known,
    )
    .await
    .map_err(|_| LoginErr::Failed)?;
    let mut available: Vec<String> = Vec::new();
    for id in catalogue.available {
        if !available.contains(&id) {
            available.push(id);
        }
    }
    if !catalogue.policy.is_empty() {
        session.notify(LoginEvent {
            kind: "progress".into(),
            message: "Enabling models...".into(),
            ..Default::default()
        });
        for id in
            oauth::copilot_enable(&client, hosts, &access, &enterprise, &catalogue.policy).await
        {
            if !available.contains(&id) {
                available.push(id);
            }
        }
    }
    credential.available_model_ids = Some(serde_json::json!(available).to_string());
    Ok(credential)
}

/// One poll of GitHub's access-token endpoint.
fn copilot_step(status: u16, value: &Value) -> DeviceStep<String> {
    if !(200..300).contains(&status) {
        return DeviceStep::Failed;
    }
    if let Some(token) = member(value, "access_token") {
        return DeviceStep::Complete(token.to_owned());
    }
    match member(value, "error") {
        Some("authorization_pending") => DeviceStep::Pending,
        Some("slow_down") => DeviceStep::SlowDown(number(value, "interval")),
        _ => DeviceStep::Failed,
    }
}

async fn race_callback_or_manual(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
    callback_rx: Option<oneshot::Receiver<Delivered>>,
    callback_stop: Option<watch::Sender<bool>>,
    message: &str,
    placeholder: &str,
) -> Result<(String, bool), LoginErr> {
    let manual = session.ask(cancel, "manual_code", message, placeholder, Vec::new());
    let result = match callback_rx {
        Some(rx) => {
            tokio::select! {
                Ok(delivered) = rx => delivered.map_err(|_| LoginErr::Failed),
                res = manual => res.map(|input| (input, false)),
            }
        }
        None => manual.await.map(|input| (input, false)),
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

// ---------------------------------------------------------------- Device code
//
// Ports PiG's RFC 8628 device logins: kimi-coding, meta and xai, plus OpenAI's
// headless method. `poll_device` is `PollOAuthDeviceCodeFlow`: it sleeps the
// server's interval, keeps polling on `authorization_pending`, widens the
// interval on `slow_down` (or takes the one the server reports) and stops at the
// deadline.
//
// Radius is not among them: its PiG provider advertises OAuth but carries no
// login, so `type: radius, auth: oauth` ends at once in both runtimes.

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// RFC 8628 §3.2: five seconds when the server omits `interval`.
const DEVICE_WAIT: f64 = 5.0;
/// RFC 8628 §3.5: `slow_down` adds five seconds.
const SLOW_DOWN_MS: f64 = 5000.0;
const MIN_INTERVAL_MS: f64 = 1000.0;

/// One poll attempt's outcome, as PiG's `DeviceCodePollResult` carries it.
enum DeviceStep<T> {
    Pending,
    /// The server's own interval, when it reported one.
    SlowDown(Option<f64>),
    Failed,
    Complete(T),
}

/// What one poll attempt posts.
struct DeviceRequest<'a> {
    url: &'a str,
    body: String,
    json: bool,
}

/// A sign-in request's own client: PiG bounds each one to 30 seconds.
fn login_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

/// POSTs one device request and reads its body as a JSON object, as PiG's
/// `readJson` does: a body that is not an object has no members.
async fn post_device(
    client: &reqwest::Client,
    request: &DeviceRequest<'_>,
) -> Result<(u16, Value), LoginErr> {
    let kind = if request.json {
        "application/json"
    } else {
        "application/x-www-form-urlencoded"
    };
    let response = client
        .post(request.url)
        .header("Content-Type", kind)
        .header("Accept", "application/json")
        .body(request.body.clone())
        .send()
        .await
        .map_err(|_| LoginErr::Failed)?;
    let status = response.status().as_u16();
    let body = response.bytes().await.map_err(|_| LoginErr::Failed)?;
    Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
}

/// Polls a device token endpoint until it completes, fails, or the deadline or
/// cancellation ends the sign-in.
async fn poll_device<T>(
    cancel: &watch::Receiver<bool>,
    client: &reqwest::Client,
    interval: f64,
    expires: Option<f64>,
    wait_first: bool,
    request: &DeviceRequest<'_>,
    decode: impl Fn(u16, &Value) -> DeviceStep<T>,
) -> Result<T, LoginErr> {
    let deadline = expires
        .map(|seconds| tokio::time::Instant::now() + Duration::from_secs_f64(seconds.max(0.0)));
    let mut wait = (interval * 1000.0).floor().max(MIN_INTERVAL_MS);
    if wait_first {
        match remaining(deadline) {
            Some(left) if left.is_zero() => return Err(LoginErr::Failed),
            Some(left) => device_wait(cancel, left.min(span(wait))).await?,
            None => device_wait(cancel, span(wait)).await?,
        }
    }
    loop {
        if remaining(deadline).is_some_and(|left| left.is_zero()) {
            return Err(LoginErr::Failed);
        }
        if *cancel.borrow() {
            return Err(LoginErr::Failed);
        }
        let (status, value) = post_device(client, request).await?;
        match decode(status, &value) {
            DeviceStep::Complete(value) => return Ok(value),
            DeviceStep::Failed => return Err(LoginErr::Failed),
            DeviceStep::Pending => {}
            DeviceStep::SlowDown(server) => wait = slow_down(wait, server),
        }
        let pause = match remaining(deadline) {
            Some(left) if left.is_zero() => return Err(LoginErr::Failed),
            Some(left) => left.min(span(wait)),
            None => span(wait),
        };
        device_wait(cancel, pause).await?;
    }
}

/// What is left of a poll's deadline; `None` while it has none.
fn remaining(deadline: Option<tokio::time::Instant>) -> Option<Duration> {
    deadline.map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()))
}

fn span(millis: f64) -> Duration {
    Duration::from_secs_f64(millis / 1000.0)
}

/// PiG's `slowDownDeviceInterval`: the interval the server reports, else RFC
/// 8628's five-second widening.
fn slow_down(wait: f64, server: Option<f64>) -> f64 {
    match server {
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => {
            (seconds * 1000.0).floor().max(MIN_INTERVAL_MS)
        }
        _ => (wait + SLOW_DOWN_MS).max(MIN_INTERVAL_MS),
    }
}

/// Sleeps one poll interval. A cancelled sign-in ends the flow here; `run_flow`
/// reports it as the cancellation, as PiG's cancelled operations do.
async fn device_wait(cancel: &watch::Receiver<bool>, wait: Duration) -> Result<(), LoginErr> {
    let mut cancel = cancel.clone();
    tokio::select! {
        _ = tokio::time::sleep(wait) => Ok(()),
        _ = cancel.wait_for(|stopped| *stopped) => Err(LoginErr::Failed),
    }
}

/// PiG's `trustedHTTPURL`: the normalized href of an http(s) URL, or "".
fn trusted_url(raw: &str, https_only: bool) -> String {
    let Ok(parsed) = url::Url::parse(raw) else {
        return String::new();
    };
    let allowed = match parsed.scheme() {
        "http" => !https_only,
        "https" => true,
        _ => false,
    };
    if allowed {
        parsed.to_string()
    } else {
        String::new()
    }
}

/// A JSON member's trusted href; "" when it is not a string.
fn member_url(value: &Value, key: &str, https_only: bool) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .map_or(String::new(), |raw| trusted_url(raw, https_only))
}

/// A JSON member's string, or `None` when it is absent or another type.
fn member<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(Value::as_f64)
}

/// PiG's `positiveNumber`: a finite number greater than zero, or nothing.
fn positive(value: &Value, key: &str) -> Option<f64> {
    number(value, key).filter(|number| number.is_finite() && *number > 0.0)
}

fn form_fields(fields: &[(&str, &str)]) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    for (name, value) in fields {
        query.append_pair(name, value);
    }
    query.finish()
}

/// The first non-empty host variable, as PiG reads them.
fn env_host(names: &[&str]) -> Option<String> {
    names
        .iter()
        .map(|name| std::env::var(name).unwrap_or_default())
        .find(|value| !value.is_empty())
}

const KIMI_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
const KIMI_HOST: &str = "https://auth.kimi.com";
const KIMI_LIFE: f64 = 15.0 * 60.0;

async fn kimi_login(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    if *cancel.borrow() {
        return Err(LoginErr::Cancelled);
    }
    let host = env_host(&["KIMI_CODE_OAUTH_HOST", "KIMI_OAUTH_HOST"])
        .unwrap_or_else(|| KIMI_HOST.to_owned());
    let host = host.trim_end_matches('/');
    let client = login_client();
    let (status, value) = post_device(
        &client,
        &DeviceRequest {
            url: &format!("{host}/api/oauth/device_authorization"),
            body: form_fields(&[("client_id", KIMI_CLIENT_ID)]),
            json: false,
        },
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(LoginErr::Failed);
    }
    let (Some(device), Some(code)) = (member(&value, "device_code"), member(&value, "user_code"))
    else {
        return Err(LoginErr::Failed);
    };
    // Kimi Code needs both URIs, and the browser opens the complete one.
    let open = member_url(&value, "verification_uri_complete", false);
    if open.is_empty() || member_url(&value, "verification_uri", false).is_empty() {
        return Err(LoginErr::Failed);
    }
    let interval = positive(&value, "interval").unwrap_or(DEVICE_WAIT);
    let expires = positive(&value, "expires_in").unwrap_or(KIMI_LIFE);
    session.notify(LoginEvent {
        kind: "device_code".into(),
        user_code: code.into(),
        verification_uri: open,
        ..Default::default()
    });
    let request = DeviceRequest {
        url: &format!("{host}/api/oauth/token"),
        body: form_fields(&[
            ("client_id", KIMI_CLIENT_ID),
            ("device_code", device),
            ("grant_type", DEVICE_GRANT),
        ]),
        json: false,
    };
    poll_device(
        &cancel,
        &client,
        interval,
        Some(expires),
        true,
        &request,
        kimi_step,
    )
    .await
}

fn kimi_step(status: u16, value: &Value) -> DeviceStep<Credential> {
    if status >= 500 {
        return DeviceStep::Failed;
    }
    if (200..300).contains(&status) && member(value, "access_token").is_some() {
        return match kimi_credential(value) {
            Some(credential) => DeviceStep::Complete(credential),
            None => DeviceStep::Failed,
        };
    }
    match member(value, "error") {
        Some("authorization_pending") => DeviceStep::Pending,
        Some("slow_down") => DeviceStep::SlowDown(positive(value, "interval")),
        _ => DeviceStep::Failed,
    }
}

/// PiG's `parseKimiToken`: every field must be present and valid.
fn kimi_credential(value: &Value) -> Option<Credential> {
    let access = member(value, "access_token").filter(|token| !token.is_empty())?;
    let refresh = member(value, "refresh_token").filter(|token| !token.is_empty())?;
    let expires = positive(value, "expires_in")?;
    Some(oauth_credential(
        access,
        refresh,
        (now_millis() as f64 + expires * 1000.0) as i64,
    ))
}

const META_CLIENT_ID: &str = "1031625952748946";
const META_DEVICE_URL: &str = "https://auth.meta.com/oidc/device/authorization/";
const META_TOKEN_URL: &str = "https://auth.meta.com/oidc/device/token/";
const META_MINT_URL: &str = "https://api.meta.ai/muse-code/key";
/// A minted Meta key lives about a day.
const META_KEY_LIFE: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

/// Meta's device login: the identity token is exchanged for a Model API key,
/// which the sign-in stores as the access token.
async fn meta_login(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    let client = login_client();
    let (status, value) = post_device(
        &client,
        &DeviceRequest {
            url: META_DEVICE_URL,
            body: form_fields(&[("client_id", META_CLIENT_ID)]),
            json: false,
        },
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(LoginErr::Failed);
    }
    let (Some(device), Some(code)) = (member(&value, "device_code"), member(&value, "user_code"))
    else {
        return Err(LoginErr::Failed);
    };
    let complete = member_url(&value, "verification_uri_complete", false);
    let open = if complete.is_empty() {
        member_url(&value, "verification_uri", false)
    } else {
        complete
    };
    if open.is_empty() {
        return Err(LoginErr::Failed);
    }
    session.notify(LoginEvent {
        kind: "device_code".into(),
        user_code: code.into(),
        verification_uri: open,
        ..Default::default()
    });
    let request = DeviceRequest {
        url: META_TOKEN_URL,
        body: form_fields(&[
            ("grant_type", DEVICE_GRANT),
            ("device_code", device),
            ("client_id", META_CLIENT_ID),
        ]),
        json: false,
    };
    let identity = poll_device(
        &cancel,
        &client,
        positive(&value, "interval").unwrap_or(DEVICE_WAIT),
        positive(&value, "expires_in"),
        true,
        &request,
        meta_step,
    )
    .await?;
    session.notify(LoginEvent {
        kind: "progress".into(),
        message: "Enabling Meta Model API access...".into(),
        ..Default::default()
    });
    meta_mint(&client, &identity).await
}

fn meta_step(status: u16, value: &Value) -> DeviceStep<String> {
    if (200..300).contains(&status) {
        if let Some(token) = member(value, "access_token").filter(|token| !token.is_empty()) {
            return DeviceStep::Complete(token.to_owned());
        }
    }
    match member(value, "error") {
        Some("authorization_pending") => DeviceStep::Pending,
        Some("slow_down") => DeviceStep::SlowDown(positive(value, "interval")),
        _ => DeviceStep::Failed,
    }
}

/// Exchanges a Meta identity token for the Model API key a sign-in stores, kept
/// as the refresh token so a later refresh re-mints it.
async fn meta_mint(client: &reqwest::Client, identity: &str) -> Result<Credential, LoginErr> {
    let response = client
        .post(META_MINT_URL)
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {identity}"))
        .header("Content-Type", "application/json")
        .header("x-api-version", "1.0.0")
        .body("{}")
        .send()
        .await
        .map_err(|_| LoginErr::Failed)?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(LoginErr::Failed);
    }
    let body = response.bytes().await.map_err(|_| LoginErr::Failed)?;
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let key = member(&value, "api_key")
        .filter(|key| !key.is_empty())
        .ok_or(LoginErr::Failed)?;
    Ok(oauth_credential(
        key,
        identity,
        (now_millis() as f64 + META_KEY_LIFE) as i64,
    ))
}

const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const XAI_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
/// PiG names itself as the device-code referrer.
const XAI_REFERRER: &str = "pig";
const XAI_DEVICE_URL: &str = "https://auth.x.ai/oauth2/device/code";
const XAI_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
const XAI_SKEW_MS: f64 = 5.0 * 60.0 * 1000.0;

async fn xai_login(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    let client = login_client();
    let (status, value) = post_device(
        &client,
        &DeviceRequest {
            url: XAI_DEVICE_URL,
            body: form_fields(&[
                ("client_id", XAI_CLIENT_ID),
                ("scope", XAI_SCOPE),
                ("referrer", XAI_REFERRER),
            ]),
            json: false,
        },
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(LoginErr::Failed);
    }
    let (Some(device), Some(code)) = (member(&value, "device_code"), member(&value, "user_code"))
    else {
        return Err(LoginErr::Failed);
    };
    // xAI opens the complete URI when it sends one; both must be https.
    let complete = value
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .filter(|raw| !raw.is_empty());
    let complete = match complete {
        Some(raw) => {
            let url = trusted_url(raw, true);
            if url.is_empty() {
                return Err(LoginErr::Failed);
            }
            url
        }
        None => String::new(),
    };
    let verification = member_url(&value, "verification_uri", true);
    if verification.is_empty() {
        return Err(LoginErr::Failed);
    }
    let expires = positive(&value, "expires_in").ok_or(LoginErr::Failed)?;
    let open = if complete.is_empty() {
        verification
    } else {
        complete
    };
    session.notify(LoginEvent {
        kind: "device_code".into(),
        user_code: code.into(),
        verification_uri: open,
        ..Default::default()
    });
    let request = DeviceRequest {
        url: XAI_TOKEN_URL,
        body: form_fields(&[
            ("grant_type", DEVICE_GRANT),
            ("client_id", XAI_CLIENT_ID),
            ("device_code", device),
        ]),
        json: false,
    };
    poll_device(
        &cancel,
        &client,
        positive(&value, "interval").unwrap_or(DEVICE_WAIT),
        Some(expires),
        true,
        &request,
        xai_step,
    )
    .await
}

fn xai_step(status: u16, value: &Value) -> DeviceStep<Credential> {
    if (200..300).contains(&status) {
        return match xai_credential(value) {
            Some(credential) => DeviceStep::Complete(credential),
            None => DeviceStep::Failed,
        };
    }
    match member(value, "error") {
        Some("authorization_pending") => DeviceStep::Pending,
        Some("slow_down") => DeviceStep::SlowDown(positive(value, "interval")),
        _ => DeviceStep::Failed,
    }
}

fn xai_credential(value: &Value) -> Option<Credential> {
    let access = member(value, "access_token").filter(|token| !token.is_empty())?;
    // xAI omits `refresh_token` only on a non-rotating refresh; a login needs one.
    let refresh = member(value, "refresh_token").filter(|token| !token.is_empty())?;
    let expires = match value.get("expires_in") {
        None => 3600.0,
        Some(_) => positive(value, "expires_in")?,
    };
    Some(oauth_credential(
        access,
        refresh,
        (now_millis() as f64 + expires * 1000.0 - XAI_SKEW_MS) as i64,
    ))
}

const OPENAI_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const OPENAI_DEVICE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
const OPENAI_DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
const OPENAI_VERIFY_URL: &str = "https://auth.openai.com/codex/device";
const OPENAI_DEVICE_REDIRECT: &str = "https://auth.openai.com/deviceauth/callback";
const OPENAI_DEVICE_LIFE: f64 = 15.0 * 60.0;

/// OpenAI's headless method: a user code, then the authorization code the poll
/// reports, exchanged as the browser flow's code is.
async fn openai_device(
    session: &LoginSession,
    cancel: watch::Receiver<bool>,
) -> Result<Credential, LoginErr> {
    let client = login_client();
    let (status, value) = post_device(
        &client,
        &DeviceRequest {
            url: OPENAI_DEVICE_URL,
            body: serde_json::json!({ "client_id": OPENAI_CLIENT_ID }).to_string(),
            json: true,
        },
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(LoginErr::Failed);
    }
    let (Some(device), Some(code)) = (
        member(&value, "device_auth_id"),
        member(&value, "user_code"),
    ) else {
        return Err(LoginErr::Failed);
    };
    let interval = codex_interval(value.get("interval")).ok_or(LoginErr::Failed)?;
    if interval < 0.0 {
        return Err(LoginErr::Failed);
    }
    session.notify(LoginEvent {
        kind: "device_code".into(),
        user_code: code.into(),
        verification_uri: OPENAI_VERIFY_URL.into(),
        ..Default::default()
    });
    let request = DeviceRequest {
        url: OPENAI_DEVICE_TOKEN_URL,
        body: serde_json::json!({ "device_auth_id": device, "user_code": code }).to_string(),
        json: true,
    };
    let (authorization, verifier) = poll_device(
        &cancel,
        &client,
        interval,
        Some(OPENAI_DEVICE_LIFE),
        false,
        &request,
        openai_step,
    )
    .await?;
    let form = form_fields(&[
        ("grant_type", "authorization_code"),
        ("client_id", OPENAI_CLIENT_ID),
        ("code", &authorization),
        ("code_verifier", &verifier),
        ("redirect_uri", OPENAI_DEVICE_REDIRECT),
    ]);
    openai_token(form).await
}

fn openai_step(status: u16, value: &Value) -> DeviceStep<(String, String)> {
    if (200..300).contains(&status) {
        let (Some(code), Some(verifier)) = (
            member(value, "authorization_code"),
            member(value, "code_verifier"),
        ) else {
            return DeviceStep::Failed;
        };
        if code.is_empty() || verifier.is_empty() {
            return DeviceStep::Failed;
        }
        return DeviceStep::Complete((code.to_owned(), verifier.to_owned()));
    }
    // An unapproved request answers with both while it waits.
    if status == 403 || status == 404 {
        return DeviceStep::Pending;
    }
    match openai_failure(value) {
        Some("deviceauth_authorization_pending") => DeviceStep::Pending,
        Some("slow_down") => DeviceStep::SlowDown(None),
        _ => DeviceStep::Failed,
    }
}

/// A Codex device error body's `error`: a string, or an object's `code`.
fn openai_failure(value: &Value) -> Option<&str> {
    match value.get("error")? {
        Value::String(code) => Some(code),
        object => object.get("code").and_then(Value::as_str),
    }
}

/// PiG's `codexParseInterval`: a number, or a numeric string.
fn codex_interval(value: Option<&Value>) -> Option<f64> {
    let interval = match value? {
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        value => value.as_f64()?,
    };
    interval.is_finite().then_some(interval)
}

#[cfg(test)]
mod tests {
    /// PiG's verdict on each pasted redirect, recorded from its `chatgptResultFromManualInput`.
    #[test]
    fn a_pasted_chatgpt_redirect_is_judged_as_pig_does() {
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../../tests/chatgpt-pastes.json")).unwrap();
        assert!(rows.len() > 40);
        for row in rows {
            let input = row["input"].as_str().unwrap();
            let got = super::chatgpt_paste(input, "http://127.0.0.1:1455/auth/callback", "S");
            match row["error"].as_str() {
                Some(error) => assert_eq!(
                    got.as_ref().err().map(String::as_str),
                    Some(error),
                    "{input:?}"
                ),
                None => assert_eq!(
                    got,
                    Ok((
                        row["code"].as_str().unwrap().to_owned(),
                        row["client_id"].as_str().unwrap().to_owned()
                    )),
                    "{input:?}"
                ),
            }
        }
    }

    use super::*;
    use tokio::net::TcpListener;

    /// A loopback device server answering each request with the next reply.
    async fn serve(replies: Vec<(u16, String)>) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for (status, body) in replies {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buffer = [0u8; 8192];
                let _ = socket.read(&mut buffer).await;
                let reply = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        url
    }

    /// What PiG's callback server answers a browser, replayed request by request: each recorded
    /// conversation against a fresh server, comparing status, headers, page and how the wait ended.
    #[tokio::test]
    async fn the_callback_server_answers_a_browser_as_pigs_does() {
        let recorded: Vec<Value> =
            serde_json::from_str(include_str!("../../../tests/oauth-callbacks.json")).unwrap();
        assert!(recorded.len() >= 20);
        for case in recorded
            .into_iter()
            .filter(|case| case["provider"] != "ChatGPT")
        {
            let name = case["name"].as_str().unwrap();
            let provider: &'static str = match case["provider"].as_str().unwrap() {
                "Anthropic" => "Anthropic",
                "OpenAI" => "OpenAI",
                _ => "OpenRouter",
            };
            let complete: Option<Complete> = (case["complete"] == "exchange").then(|| {
                std::sync::Arc::new(|code: String| {
                    Box::pin(async move {
                        if code == "bad" {
                            Err("exchange refused".to_owned())
                        } else {
                            Ok(format!("key-{code}"))
                        }
                    })
                        as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
                }) as Complete
            });
            let (redirect, rx, stop) = bind_callback(CallbackSpec {
                provider,
                port: 0,
                free_port_fallback: false,
                path: "/callback".into(),
                expected_state: case["state"].as_str().map(str::to_owned),
                redirect_host: "localhost",
                complete,
            })
            .await
            .unwrap();
            let port = url::Url::parse(&redirect).unwrap().port().unwrap();
            for (request, want) in case["requests"]
                .as_array()
                .unwrap()
                .iter()
                .zip(case["replies"].as_array().unwrap())
            {
                let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                socket
                    .write_all(
                        format!(
                            "{} {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                            request["method"].as_str().unwrap(),
                            request["target"].as_str().unwrap()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                let mut raw = Vec::new();
                socket.read_to_end(&mut raw).await.unwrap();
                let raw = String::from_utf8(raw).unwrap();
                let (head, body) = raw.split_once("\r\n\r\n").unwrap();
                let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
                let header = |wanted: &str| {
                    head.lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case(wanted))
                        .map(|(_, value)| value.trim().to_owned())
                        .unwrap_or_default()
                };
                assert_eq!(status, want["status"], "{name}: status");
                assert_eq!(
                    header("content-type"),
                    want["contentType"].as_str().unwrap(),
                    "{name}"
                );
                assert_eq!(
                    header("cache-control"),
                    want["cacheControl"].as_str().unwrap(),
                    "{name}"
                );
                assert_eq!(header("content-length"), body.len().to_string(), "{name}");
                assert_eq!(body, want["body"].as_str().unwrap(), "{name}: page");
            }
            let outcome =
                match tokio::time::timeout(std::time::Duration::from_millis(100), rx).await {
                    Ok(Ok(Ok((value, _)))) => format!("code:{value}"),
                    Ok(Ok(Err(error))) => format!("error:{error}"),
                    _ => "pending".to_owned(),
                };
            assert_eq!(
                outcome,
                case["outcome"].as_str().unwrap(),
                "{name}: outcome"
            );
            stop.send_replace(true);
        }
    }

    /// What PiG's Sign in with ChatGPT callback server answers, replayed the same way: its own routes, pages and
    /// outcomes (the code and the client OpenAI issued, or the provider's refusal).
    #[tokio::test]
    async fn the_chatgpt_callback_server_answers_a_browser_as_pigs_does() {
        let recorded: Vec<Value> =
            serde_json::from_str(include_str!("../../../tests/oauth-callbacks.json")).unwrap();
        let cases: Vec<&Value> = recorded
            .iter()
            .filter(|case| case["provider"] == "ChatGPT")
            .collect();
        assert!(cases.len() >= 20);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (found_tx, found_rx) = oneshot::channel();
            let (stop, stop_rx) = watch::channel(false);
            chatgpt_callback_server(
                listener,
                case["state"].as_str().unwrap().to_owned(),
                format!("http://127.0.0.1:{port}/auth/callback"),
                stop_rx,
                found_tx,
            );
            for (request, want) in case["requests"]
                .as_array()
                .unwrap()
                .iter()
                .zip(case["replies"].as_array().unwrap())
            {
                let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                let target = request["target"]
                    .as_str()
                    .unwrap()
                    .replace("127.0.0.1:1455", &format!("127.0.0.1:{port}"));
                socket
                    .write_all(
                        format!(
                            "{} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n",
                            request["method"].as_str().unwrap()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                let mut raw = Vec::new();
                socket.read_to_end(&mut raw).await.unwrap();
                let raw = String::from_utf8(raw).unwrap();
                let (head, body) = raw.split_once("\r\n\r\n").unwrap();
                let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
                let header = |wanted: &str| {
                    head.lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case(wanted))
                        .map(|(_, value)| value.trim().to_owned())
                        .unwrap_or_default()
                };
                assert_eq!(status, want["status"], "{name}: status");
                assert_eq!(
                    header("content-type"),
                    want["contentType"].as_str().unwrap(),
                    "{name}"
                );
                assert_eq!(
                    header("cache-control"),
                    want["cacheControl"].as_str().unwrap(),
                    "{name}"
                );
                // A HEAD answer carries the length but no page.
                if request["method"] != "HEAD" {
                    assert_eq!(header("content-length"), body.len().to_string(), "{name}");
                    assert_eq!(body, want["body"].as_str().unwrap(), "{name}: page");
                }
            }
            let outcome =
                match tokio::time::timeout(std::time::Duration::from_millis(100), found_rx).await {
                    Ok(Ok(Ok((code, client)))) => format!("code:{code}|{client}"),
                    // The refusal's words stay in the log, not in the result.
                    Ok(Ok(Err(()))) => "error".to_owned(),
                    _ => "pending".to_owned(),
                };
            let want = case["outcome"].as_str().unwrap();
            assert_eq!(
                outcome,
                if want.starts_with("error:") {
                    "error"
                } else {
                    want
                },
                "{name}: outcome"
            );
            stop.send_replace(true);
        }
    }

    /// A cancellation channel nobody fires; the sender stays alive so the wait
    /// keeps running, as a sign-in's session keeps its own.
    fn quiet() -> (watch::Sender<bool>, watch::Receiver<bool>) {
        watch::channel(false)
    }

    #[tokio::test]
    async fn a_poll_waits_out_pending_and_slow_down() {
        let url = serve(vec![
            (400, r#"{"error":"authorization_pending"}"#.into()),
            (400, r#"{"error":"slow_down"}"#.into()),
            (
                200,
                r#"{"access_token":"a","refresh_token":"r","expires_in":3600}"#.into(),
            ),
        ])
        .await;
        let (_quiet, cancel) = quiet();
        let client = login_client();
        let request = DeviceRequest {
            url: &format!("{url}/token"),
            body: String::new(),
            json: false,
        };
        let credential = poll_device(
            &cancel,
            &client,
            0.0,
            Some(30.0),
            false,
            &request,
            kimi_step,
        )
        .await
        .unwrap();
        assert_eq!(credential.access, b"a");
        assert_eq!(credential.refresh, b"r");
    }

    #[tokio::test]
    async fn a_poll_stops_at_its_deadline() {
        let url = serve(vec![(400, r#"{"error":"authorization_pending"}"#.into())]).await;
        let (_quiet, cancel) = quiet();
        let client = login_client();
        let request = DeviceRequest {
            url: &format!("{url}/token"),
            body: String::new(),
            json: false,
        };
        let result =
            poll_device(&cancel, &client, 0.0, Some(0.5), false, &request, kimi_step).await;
        assert!(matches!(result, Err(LoginErr::Failed)));
    }

    #[tokio::test]
    async fn a_cancelled_poll_ends_the_sign_in() {
        let url = serve(vec![(400, r#"{"error":"authorization_pending"}"#.into())]).await;
        let (cancel, rx) = watch::channel(false);
        let client = login_client();
        let request = DeviceRequest {
            url: &format!("{url}/token"),
            body: String::new(),
            json: false,
        };
        let poll = poll_device(&rx, &client, 0.0, Some(30.0), false, &request, kimi_step);
        tokio::task::yield_now().await;
        cancel.send_replace(true);
        assert!(matches!(poll.await, Err(LoginErr::Failed)));
    }

    #[test]
    fn only_http_urls_are_trusted() {
        assert_eq!(
            trusted_url("http://127.0.0.1:9/device", false),
            "http://127.0.0.1:9/device"
        );
        assert_eq!(trusted_url("file:///etc/passwd", false), "");
        assert_eq!(trusted_url("http://example.test/device", true), "");
    }

    #[test]
    fn a_slow_down_widens_the_interval() {
        assert_eq!(slow_down(1000.0, None), 6000.0);
        assert_eq!(slow_down(1000.0, Some(0.1)), 1000.0);
        assert_eq!(slow_down(1000.0, Some(30.0)), 30_000.0);
    }

    #[test]
    fn device_replies_name_their_own_failure() {
        let pending = serde_json::json!({"error": "authorization_pending"});
        assert!(matches!(meta_step(400, &pending), DeviceStep::Pending));
        assert!(matches!(xai_step(400, &pending), DeviceStep::Pending));
        let expired = serde_json::json!({"error": "expired_token"});
        assert!(matches!(meta_step(400, &expired), DeviceStep::Failed));
        assert!(matches!(xai_step(400, &expired), DeviceStep::Failed));
        let approved = serde_json::json!({"authorization_code": "c", "code_verifier": "v"});
        assert!(matches!(
            openai_step(200, &approved),
            DeviceStep::Complete(_)
        ));
        assert!(matches!(
            openai_step(403, &Value::Null),
            DeviceStep::Pending
        ));
        assert_eq!(codex_interval(Some(&serde_json::json!(" 2 "))), Some(2.0));
        assert_eq!(codex_interval(Some(&Value::Null)), None);
    }

    #[test]
    fn a_copilot_poll_names_its_own_outcome() {
        let pending = serde_json::json!({"error": "authorization_pending"});
        assert!(matches!(copilot_step(200, &pending), DeviceStep::Pending));
        let slow = serde_json::json!({"error": "slow_down", "interval": 9});
        assert!(
            matches!(copilot_step(200, &slow), DeviceStep::SlowDown(Some(wait)) if wait == 9.0)
        );
        let denied = serde_json::json!({"error": "access_denied"});
        assert!(matches!(copilot_step(200, &denied), DeviceStep::Failed));
        let granted = serde_json::json!({"access_token": "gho_x"});
        assert!(
            matches!(copilot_step(200, &granted), DeviceStep::Complete(token) if token == "gho_x")
        );
        // PiG fails the poll on any status that is not a success.
        assert!(matches!(copilot_step(500, &granted), DeviceStep::Failed));
        assert!(matches!(
            copilot_step(200, &Value::Null),
            DeviceStep::Failed
        ));
    }

    #[tokio::test]
    async fn a_copilot_sign_in_polls_exchanges_and_enables_what_needs_it() {
        let catalogue = r#"{"data":[
            {"id":"gpt-4o","model_picker_enabled":true,"policy":{"state":"enabled"}},
            {"id":"claude-sonnet-4.6","model_picker_enabled":true,"policy":{"state":"unconfigured"}}]}"#;
        let device = r#"{"device_code":"dev","user_code":"WDJB-MJHT","verification_uri":"https://github.com/login/device","expires_in":60,"interval":1}"#;
        let base = serve(vec![
            (200, device.to_owned()),
            (200, r#"{"error":"authorization_pending"}"#.to_owned()),
            (200, r#"{"access_token":"gho_abc"}"#.to_owned()),
            (
                200,
                r#"{"token":"tid=1","expires_at":2000000000}"#.to_owned(),
            ),
            (200, catalogue.to_owned()),
            (200, "{}".to_owned()),
        ])
        .await;
        let hosts = super::super::oauth::CopilotHosts {
            token_api: Some(base.clone()),
            login: Some(base.clone()),
            api: Some(base),
        };
        let (session, cancel) = LoginSession::new("l".into(), "t".into(), "p".into(), false);
        let credential = copilot_flow(&session, cancel, &hosts, "").await.unwrap();
        assert_eq!(credential.access, b"tid=1");
        assert_eq!(credential.refresh, b"gho_abc");
        assert_eq!(
            credential.available_model_ids.as_deref(),
            Some(r#"["gpt-4o","claude-sonnet-4.6"]"#),
            "the unconfigured model PiG lists is enabled, then listed"
        );
        let events = session.state.lock().unwrap().login.events.clone();
        assert_eq!(events[0].kind, "device_code");
        assert_eq!(events[0].user_code, "WDJB-MJHT");
        assert_eq!(
            events[0].verification_uri,
            "https://github.com/login/device"
        );
        assert_eq!(events[1].kind, "progress");
        assert_eq!(events[1].message, "Enabling models...");
    }

    #[tokio::test]
    async fn a_copilot_sign_in_refuses_a_domain_that_names_no_host() {
        let (session, cancel) = LoginSession::new("l".into(), "t".into(), "p".into(), false);
        let hosts = super::super::oauth::CopilotHosts::default();
        assert!(
            copilot_flow(&session, cancel, &hosts, "http://")
                .await
                .is_err()
        );
    }

    const CHATGPT_REPLY: &str = r#"{"access_token":"A","refresh_token":"R","id_token":"I","scope":"openid chatgpt.tokens.use.direct","expires_in":3600}"#;
    const DEVICE: &str = "0A1B2C3D-0000-4000-8000-1234567890AB";

    /// The auth_url event's value of one query member, once the flow has shown it.
    async fn shown(session: &LoginSession, name: &str) -> String {
        for _ in 0..200 {
            let url = session
                .state
                .lock()
                .unwrap()
                .login
                .events
                .iter()
                .find(|event| event.kind == "auth_url")
                .map(|event| event.url.clone());
            if let Some(url) = url {
                let parsed = url::Url::parse(&url).unwrap();
                return parsed
                    .query_pairs()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.into_owned())
                    .unwrap_or_default();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no sign-in link was shown");
    }

    #[tokio::test]
    async fn a_chatgpt_sign_in_keeps_the_client_openai_issued_and_refreshes_with_it() {
        let token = serve(vec![(200, CHATGPT_REPLY.to_owned())]).await;
        let session = Arc::new(LoginSession::new("l".into(), "t".into(), "p".into(), false).0);
        let (_quiet, cancel) = quiet();
        let flow = {
            let session = session.clone();
            let token = token.clone();
            tokio::spawn(async move { chatgpt_flow(&session, cancel, DEVICE, &token, 0).await })
        };
        let redirect = shown(&session, "redirect_uri").await;
        let state = shown(&session, "state").await;
        assert_eq!(shown(&session, "client_id").await, "dynamic_agent_client");
        assert_eq!(shown(&session, "agent_name_hint").await, "Polymux");
        assert_eq!(
            shown(&session, "ext_agent_host_id").await,
            "urn:uuid:0a1b2c3d-0000-4000-8000-1234567890ab"
        );
        // A callback without the issued client ID is refused and the flow keeps waiting.
        let bad = format!("{redirect}?code=c&state={state}");
        let reply = reqwest::get(&bad).await.unwrap();
        assert_eq!(reply.status(), 400);
        let good = format!("{redirect}?code=c&state={state}&client_id=client_issued");
        assert_eq!(reqwest::get(&good).await.unwrap().status(), 200);
        let credential = flow.await.unwrap().unwrap();
        assert_eq!(credential.access, b"A");
        assert_eq!(
            credential
                .extra
                .get(b"clientId".as_slice())
                .map(String::as_str),
            Some(r#""client_issued""#)
        );
        assert_eq!(
            credential
                .extra
                .get(b"scopes".as_slice())
                .map(String::as_str),
            Some(r#"["openid","chatgpt.tokens.use.direct"]"#)
        );
        // The sign-in this server just made refreshes.
        let refreshed_to = serve(vec![(200, CHATGPT_REPLY.to_owned())]).await;
        let hosts = super::super::oauth::Hosts {
            chatgpt_token: refreshed_to,
            ..super::super::oauth::Hosts::live()
        };
        let again = super::super::oauth::refresh(&hosts, "openai", &credential, &|_| true)
            .await
            .unwrap();
        assert_eq!(again.access, b"A");
    }

    #[tokio::test]
    async fn a_chatgpt_sign_in_accepts_a_pasted_redirect_and_refuses_a_foreign_one() {
        let token = serve(vec![(200, CHATGPT_REPLY.to_owned())]).await;
        let session = Arc::new(LoginSession::new("l".into(), "t".into(), "p".into(), false).0);
        let (_quiet, cancel) = quiet();
        let flow = {
            let session = session.clone();
            let token = token.clone();
            tokio::spawn(async move { chatgpt_flow(&session, cancel, DEVICE, &token, 0).await })
        };
        let redirect = shown(&session, "redirect_uri").await;
        let state = shown(&session, "state").await;
        let (prompt, answer) = loop {
            let found = {
                let mut inner = session.state.lock().unwrap();
                let id = inner.login.prompt.as_ref().map(|prompt| prompt.id);
                id.and_then(|id| inner.answers.remove(&id).map(|tx| (id, tx)))
            };
            if let Some(found) = found {
                break found;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let _ = prompt;
        answer
            .send(format!(
                "{redirect}?code=c&state={state}&client_id=client_pasted"
            ))
            .unwrap();
        let credential = flow.await.unwrap().unwrap();
        assert_eq!(
            credential
                .extra
                .get(b"clientId".as_slice())
                .map(String::as_str),
            Some(r#""client_pasted""#)
        );
        assert!(
            chatgpt_pasted(
                "http://evil.example/auth/callback?code=c&state=s&client_id=x",
                "http://127.0.0.1:1455/auth/callback",
                "s"
            )
            .is_err()
        );
        assert!(
            chatgpt_pasted(
                "http://127.0.0.1:1455/auth/callback?error=denied&state=s",
                "http://127.0.0.1:1455/auth/callback",
                "s"
            )
            .is_err()
        );
        assert!(
            chatgpt_pasted(
                "http://127.0.0.1:1455/auth/callback?code=c&state=other&client_id=x",
                "http://127.0.0.1:1455/auth/callback",
                "s"
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn a_chatgpt_sign_in_needs_an_installation_id_and_a_token_that_may_be_used_directly() {
        assert_eq!(chatgpt_host_id("not-a-uuid"), None);
        let (session, cancel) = LoginSession::new("l".into(), "t".into(), "p".into(), false);
        assert!(
            chatgpt_flow(&session, cancel, "", "http://127.0.0.1:1", 0)
                .await
                .is_err()
        );
        let value: Value = serde_json::from_str(
            r#"{"access_token":"A","refresh_token":"R","scope":"openid","expires_in":60}"#,
        )
        .unwrap();
        assert!(super::super::oauth::chatgpt_credential(&value, "c").is_err());
    }
}
