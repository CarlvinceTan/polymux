//! OAuth sign-in refresh: PiG's `ResolveProviderAuth` for a stored sign-in.
//!
//! A sign-in that expires within five minutes is refreshed under one lock, the
//! lock is taken again to check that nobody refreshed it meanwhile, and the
//! rotated credential is stored before the lock is released. The refresh runs on
//! its own task: once a provider has rotated the refresh token, a caller that
//! goes away must not lose the only valid copy.
//!
//! Each provider's token call is ported from PiG's `ai/oauth_*.go`; the
//! hosts live in [`Hosts`] so a test can point them at a loopback server.

use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use polymux_providers::{
    Credential, Credentials, Keychain, SecretStore, codec::Order, codec::text,
};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;

/// PiG refreshes a token this long before it expires.
const MINIMUM_VALIDITY_MS: f64 = 5.0 * 60.0 * 1000.0;
/// PiG bounds one refresh to fifteen seconds.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(15);

const REFRESH_FIRST: [&str; 4] = ["type", "refresh", "access", "expires"];
const ACCESS_FIRST: [&str; 4] = ["type", "access", "refresh", "expires"];

const ANTHROPIC_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub(super) const CHATGPT_RESOURCE: &str = "https://api.openai.com/v1";
const CHATGPT_DIRECT_SCOPE: &str = "chatgpt.tokens.use.direct";
const KIMI_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
const KIMI_RETRIES: u32 = 3;
const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const RADIUS_CLIENT_ID: &str = "pi-gateway";
const META_KEY_LIFE_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
const COPILOT_API_VERSION: &str = "2026-06-01";
const COPILOT_HEADERS: [(&str, &str); 4] = [
    ("User-Agent", "GitHubCopilotChat/0.35.0"),
    ("Editor-Version", "vscode/1.107.0"),
    ("Editor-Plugin-Version", "copilot-chat/0.35.0"),
    ("Copilot-Integration-Id", "vscode-chat"),
];

/// Where each provider's token endpoint is. PiG hardcodes all of them but Kimi
/// Code's, so only a test replaces the others.
#[derive(Clone)]
pub(crate) struct Hosts {
    pub anthropic_token: String,
    pub codex_token: String,
    pub chatgpt_token: String,
    pub xai_token: String,
    pub meta_mint: String,
    pub kimi_host: String,
    pub radius_gateway: String,
    pub copilot: CopilotHosts,
    /// Kimi Code waits 1s, 2s, 4s between its attempts.
    pub kimi_backoff: Duration,
}

#[derive(Clone, Default)]
pub(crate) struct CopilotHosts {
    /// Replaces `https://api.{domain}`, which serves the token exchange.
    pub token_api: Option<String>,
    /// Replaces `https://{domain}`, which serves the device flow.
    pub login: Option<String>,
    /// Replaces the Copilot API base the access token names.
    pub api: Option<String>,
}

impl Hosts {
    pub(crate) fn live() -> Self {
        let host = ["KIMI_CODE_OAUTH_HOST", "KIMI_OAUTH_HOST"]
            .iter()
            .map(|name| std::env::var(name).unwrap_or_default())
            .find(|value| !value.is_empty())
            .unwrap_or_else(|| "https://auth.kimi.com".to_owned());
        Hosts {
            anthropic_token: "https://platform.claude.com/v1/oauth/token".into(),
            codex_token: "https://auth.openai.com/oauth/token".into(),
            chatgpt_token: "https://auth.openai.com/api/accounts/oauth/token".into(),
            xai_token: "https://auth.x.ai/oauth2/token".into(),
            meta_mint: "https://api.meta.ai/muse-code/key".into(),
            kimi_host: host.trim_end_matches('/').to_owned(),
            radius_gateway: "https://radius.pi.dev".into(),
            copilot: CopilotHosts::default(),
            kimi_backoff: Duration::from_secs(1),
        }
    }
}

// ----------------------------------------------------------------- Responses

fn now_millis() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_millis() as f64)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default()
}

/// PiG's `fetchBodyText`: a leading byte order mark is dropped.
fn body_text(raw: &[u8]) -> String {
    let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
    let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
    String::from_utf8_lossy(raw).into_owned()
}

fn parse(raw: &[u8]) -> Option<Value> {
    serde_json::from_str(&body_text(raw)).ok()
}

async fn send(request: reqwest::RequestBuilder) -> Result<(u16, Vec<u8>), String> {
    let response = request.send().await.map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let body = response.bytes().await.map_err(|error| error.to_string())?;
    Ok((status, body.to_vec()))
}

fn ok(status: u16) -> bool {
    (200..300).contains(&status)
}

/// `ToNumber` of a JSON member, as JavaScript reads it.
fn js_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) | Some(Value::Bool(false)) => 0.0,
        Some(Value::Bool(true)) => 1.0,
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => match text.trim() {
            "" => 0.0,
            trimmed => trimmed.parse().unwrap_or(f64::NAN),
        },
        Some(_) => f64::NAN,
    }
}

/// A member that is a number, which is what `typeof value === "number"` accepts.
fn member_number(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(Value::as_f64)
}

/// A string member; a missing or null one reads as empty, any other type is a
/// decoding failure.
fn lenient_string(value: &Value, key: &str) -> Result<String, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err("token response has a field of the wrong type".into()),
    }
}

fn non_empty<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

pub(crate) fn credential(access: &str, refresh: &str, expires: f64, order: &[&str]) -> Credential {
    let mut credential = Credential {
        kind: text("oauth"),
        access: text(access),
        refresh: text(refresh),
        ..Default::default()
    };
    credential.set_expires_millis(expires);
    credential.order = Order::literal(order);
    credential
}

fn form(fields: &[(&str, &str)]) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    for (name, value) in fields {
        query.append_pair(name, value);
    }
    query.finish()
}

fn form_post(
    client: &reqwest::Client,
    url: &str,
    fields: &[(&str, &str)],
) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(form(fields))
}

// ------------------------------------------------------------------- Refresh

/// Refreshes one stored sign-in with its provider, as PiG's registry provider
/// does. The error says nothing a caller shows: PiG's test route answers one
/// fixed message whatever failed.
pub(crate) async fn refresh(
    hosts: &Hosts,
    kind: &str,
    current: &Credential,
    known: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Credential, String> {
    let client = client();
    let refresh_token = String::from_utf8_lossy(&current.refresh).into_owned();
    match kind {
        "anthropic" => anthropic(&client, hosts, &refresh_token).await,
        "openai-codex" => codex(&client, hosts, &refresh_token).await,
        "openai" => chatgpt(&client, hosts, current).await,
        "xai" => xai(&client, hosts, &refresh_token).await,
        "meta" => meta(&client, hosts, &refresh_token).await,
        "kimi-coding" => kimi(&client, hosts, &refresh_token).await,
        "radius" => radius(&client, hosts, &refresh_token).await,
        // An OpenRouter key does not expire and has no refresh token.
        "openrouter" => Ok(current.clone()),
        "github-copilot" => {
            let domain = normalize_domain(&String::from_utf8_lossy(&current.enterprise_url));
            copilot(&client, &hosts.copilot, &refresh_token, &domain, known).await
        }
        _ => Err("no sign-in for this provider".into()),
    }
}

async fn anthropic(
    client: &reqwest::Client,
    hosts: &Hosts,
    refresh: &str,
) -> Result<Credential, String> {
    // Go marshals a map, so the members come out sorted.
    let body = format!(
        r#"{{"client_id":{},"grant_type":"refresh_token","refresh_token":{}}}"#,
        Value::from(ANTHROPIC_CLIENT_ID),
        Value::from(refresh)
    );
    let (status, raw) = send(
        client
            .post(&hosts.anthropic_token)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .body(body),
    )
    .await?;
    if status != 200 {
        return Err(format!("token refresh HTTP {status}"));
    }
    let value: Value = serde_json::from_slice(&raw).map_err(|_| "token refresh invalid JSON")?;
    let (access, refresh) = match &value {
        Value::Null => (String::new(), String::new()),
        Value::Object(_) => (
            lenient_string(&value, "access_token")?,
            lenient_string(&value, "refresh_token")?,
        ),
        _ => return Err("token refresh invalid JSON".into()),
    };
    let expires = now_millis() + js_number(value.get("expires_in")) * 1000.0 - MINIMUM_VALIDITY_MS;
    Ok(credential(&access, &refresh, expires, &REFRESH_FIRST))
}

async fn codex(
    client: &reqwest::Client,
    hosts: &Hosts,
    refresh: &str,
) -> Result<Credential, String> {
    let (status, raw) = send(form_post(
        client,
        &hosts.codex_token,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", CODEX_CLIENT_ID),
        ],
    ))
    .await?;
    if !ok(status) {
        return Err(format!("OpenAI Codex token refresh failed ({status})"));
    }
    let value = parse(&raw).ok_or("OpenAI Codex token response is not JSON")?;
    // Only a JSON object has members.
    let (access, refresh_token) = (
        non_empty(&value, "access_token"),
        non_empty(&value, "refresh_token"),
    );
    let expires_in = member_number(&value, "expires_in");
    let (Some(access), Some(refresh_token), Some(expires_in)) = (access, refresh_token, expires_in)
    else {
        return Err("OpenAI Codex token refresh response missing fields".into());
    };
    let account = codex_account_id(access);
    if account.is_empty() {
        return Err("Failed to extract accountId from token".into());
    }
    let mut refreshed = credential(
        access,
        refresh_token,
        now_millis() + expires_in * 1000.0,
        &["type", "access", "refresh", "expires", "accountId"],
    );
    refreshed.account_id = text(&account);
    Ok(refreshed)
}

/// PiG's `CodexAccountID`: the `chatgpt_account_id` claim of the access token, or "".
pub(crate) fn codex_account_id(token: &str) -> String {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return String::new();
    }
    // atob: whitespace is dropped, up to two trailing "=" with a length divisible
    // by four, and the unpadded standard alphabet only. Each byte is one character.
    let mut payload: String = parts[1]
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' '))
        .collect();
    if payload.len() % 4 == 0 {
        for _ in 0..2 {
            if payload.ends_with('=') {
                payload.pop();
            }
        }
    }
    let Ok(bytes) = STANDARD_NO_PAD.decode(payload.as_bytes()) else {
        return String::new();
    };
    let decoded: String = bytes.iter().map(|byte| *byte as char).collect();
    let Ok(claims) = serde_json::from_str::<Value>(&decoded) else {
        return String::new();
    };
    claims
        .get("https://api.openai.com/auth")
        .filter(|claim| claim.is_object())
        .and_then(|claim| claim.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

async fn chatgpt(
    client: &reqwest::Client,
    hosts: &Hosts,
    current: &Credential,
) -> Result<Credential, String> {
    let issued = current
        .extra
        .get(b"clientId".as_slice())
        .and_then(|raw| serde_json::from_str::<String>(raw).ok())
        .filter(|id| !id.trim().is_empty())
        .ok_or("Stored OpenAI OAuth credential does not contain an issued client ID; reconnect ChatGPT")?;
    let refresh = String::from_utf8_lossy(&current.refresh).into_owned();
    let value = chatgpt_token(
        client,
        &hosts.chatgpt_token,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &issued),
            ("refresh_token", &refresh),
            ("resource", CHATGPT_RESOURCE),
        ],
    )
    .await?;
    chatgpt_credential(&value, &issued)
}

/// One token request to OpenAI's ChatGPT sign-in, answered as a JSON object.
pub(super) async fn chatgpt_token(
    client: &reqwest::Client,
    url: &str,
    fields: &[(&str, &str)],
) -> Result<Value, String> {
    let (status, raw) = send(
        client
            .post(url)
            .header("accept", "application/json")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form(fields)),
    )
    .await?;
    if !ok(status) {
        return Err(format!("OpenAI OAuth token request failed ({status})"));
    }
    let value = parse(&raw).ok_or("OpenAI OAuth token response is not JSON")?;
    if !value.is_object() {
        return Err("OpenAI OAuth token response must be an object".into());
    }
    Ok(value)
}

/// The credential a ChatGPT token response makes, whether from a sign-in or a
/// refresh: it keeps the client ID OpenAI issued and the scopes it granted.
pub(super) fn chatgpt_credential(value: &Value, issued: &str) -> Result<Credential, String> {
    let required = |key: &str| -> Result<String, String> {
        match value.get(key).and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() => Ok(text.to_owned()),
            _ => Err(format!("OpenAI OAuth token response has invalid {key}")),
        }
    };
    let (access, refresh, scope) = (
        required("access_token")?,
        required("refresh_token")?,
        required("scope")?,
    );
    let expires_in = member_number(&value, "expires_in")
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .ok_or("OpenAI OAuth token response has invalid expires_in")?;
    let scopes: Vec<&str> = scope.split_whitespace().collect();
    if !scopes.contains(&CHATGPT_DIRECT_SCOPE) {
        return Err(format!(
            "OpenAI OAuth grant did not include {CHATGPT_DIRECT_SCOPE}"
        ));
    }
    let mut refreshed = credential(
        &access,
        &refresh,
        now_millis() + expires_in * 1000.0 - 3.0 * 60.0 * 1000.0,
        &["type", "access", "refresh", "expires", "clientId", "scopes"],
    );
    refreshed.extra.insert(
        text("clientId"),
        Value::String(issued.to_owned()).to_string(),
    );
    refreshed
        .extra
        .insert(text("scopes"), serde_json::json!(scopes).to_string());
    Ok(refreshed)
}

async fn xai(client: &reqwest::Client, hosts: &Hosts, refresh: &str) -> Result<Credential, String> {
    let (status, raw) = send(form_post(
        client,
        &hosts.xai_token,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", XAI_CLIENT_ID),
            ("refresh_token", refresh),
        ],
    ))
    .await?;
    let value =
        parse(&raw).ok_or_else(|| format!("xAI OAuth returned invalid JSON (HTTP {status})"))?;
    if !ok(status) {
        return Err(format!("xAI OAuth token refresh failed (HTTP {status})"));
    }
    let access = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or("Invalid xAI OAuth response field: access_token")?;
    // A non-rotating refresh omits refresh_token, and the old one stays.
    let rotated = match value.get("refresh_token") {
        None => refresh.to_owned(),
        Some(token) => match token.as_str() {
            Some(token) if !token.is_empty() => token.to_owned(),
            _ => return Err("Invalid xAI OAuth response field: refresh_token".into()),
        },
    };
    let expires_in = match value.get("expires_in") {
        None => 3600.0,
        Some(seconds) => match seconds.as_f64() {
            Some(seconds) if seconds > 0.0 && seconds.is_finite() => seconds,
            _ => return Err("Invalid xAI OAuth response field: expires_in".into()),
        },
    };
    Ok(credential(
        access,
        &rotated,
        now_millis() + expires_in * 1000.0 - 5.0 * 60.0 * 1000.0,
        &ACCESS_FIRST,
    ))
}

/// Meta re-mints its Model API key from the identity token it keeps as the
/// refresh token.
async fn meta(
    client: &reqwest::Client,
    hosts: &Hosts,
    identity: &str,
) -> Result<Credential, String> {
    let (status, raw) = send(
        client
            .post(&hosts.meta_mint)
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {identity}"))
            .header("Content-Type", "application/json")
            .header("x-api-version", "1.0.0")
            .body("{}"),
    )
    .await?;
    if status == 401 || status == 403 {
        return Err(format!("Meta session expired (status {status})"));
    }
    if !ok(status) {
        return Err(format!("Meta API key mint failed with status {status}"));
    }
    let key = parse(&raw)
        .as_ref()
        .and_then(|value| non_empty(value, "api_key").map(str::to_owned))
        .ok_or("Meta did not issue an API key.")?;
    Ok(credential(
        &key,
        identity,
        now_millis() + META_KEY_LIFE_MS,
        &REFRESH_FIRST,
    ))
}

async fn kimi(
    client: &reqwest::Client,
    hosts: &Hosts,
    refresh: &str,
) -> Result<Credential, String> {
    let url = format!("{}/api/oauth/token", hosts.kimi_host);
    let mut last = String::new();
    for attempt in 0..=KIMI_RETRIES {
        if attempt > 0 {
            tokio::time::sleep(hosts.kimi_backoff * (1 << (attempt - 1))).await;
        }
        let (status, raw) = match send(form_post(
            client,
            &url,
            &[
                ("client_id", KIMI_CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
            ],
        ))
        .await
        {
            Ok(reply) => reply,
            Err(error) => {
                last = error;
                continue;
            }
        };
        let body = parse(&raw).filter(Value::is_object).unwrap_or(Value::Null);
        if ok(status) {
            let (Some(access), Some(refresh)) = (
                non_empty(&body, "access_token"),
                non_empty(&body, "refresh_token"),
            ) else {
                return Err("Kimi Code token refresh response missing fields".into());
            };
            let Some(expires_in) = member_number(&body, "expires_in")
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            else {
                return Err("Kimi Code token refresh response missing fields".into());
            };
            return Ok(credential(
                access,
                refresh,
                now_millis() + expires_in * 1000.0,
                &ACCESS_FIRST,
            ));
        }
        let failure = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if status == 401 || status == 403 || failure == "invalid_grant" {
            return Err(format!(
                "Kimi Code token refresh unauthorized (status {status})"
            ));
        }
        if (status == 429 || status >= 500) && attempt < KIMI_RETRIES {
            last = format!("Kimi Code token refresh failed with status {status}");
            continue;
        }
        return Err(format!(
            "Kimi Code token refresh failed with status {status}"
        ));
    }
    Err(if last.is_empty() {
        "Kimi Code token refresh failed".into()
    } else {
        last
    })
}

async fn radius(
    client: &reqwest::Client,
    hosts: &Hosts,
    refresh: &str,
) -> Result<Credential, String> {
    let url = url::Url::parse(&hosts.radius_gateway)
        .and_then(|base| base.join("/v1/oauth/token"))
        .map_err(|error| error.to_string())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Request cannot be constructed from a URL that includes credentials".into());
    }
    let (status, raw) = send(
        client
            .post(url)
            .header("accept", "application/json")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form(&[
                ("grant_type", "refresh_token"),
                ("client_id", RADIUS_CLIENT_ID),
                ("refresh_token", refresh),
            ])),
    )
    .await?;
    if !ok(status) {
        return Err("Radius OAuth token request failed".into());
    }
    let value = parse(&raw).ok_or("Radius OAuth token response is not JSON")?;
    if value.is_null() {
        return Err("Cannot read properties of null (reading 'access_token')".into());
    }
    // An absent or null token is the empty string; another type cannot be stored.
    let (access, refresh) = match (
        lenient_string(&value, "access_token"),
        lenient_string(&value, "refresh_token"),
    ) {
        (Ok(access), Ok(refresh)) => (access, refresh),
        _ => return Err("Radius OAuth token response has a token that is not a string".into()),
    };
    let expires_in = match value.get("expires_in") {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(_) => f64::NAN,
    };
    let mut refreshed = credential(
        &access,
        &refresh,
        now_millis() + expires_in * 1000.0 - 60.0 * 1000.0,
        &["type", "access", "refresh", "expires", "scope"],
    );
    if let Some(scope) = value.get("scope").and_then(Value::as_str) {
        refreshed.scope = text(scope);
    }
    Ok(refreshed)
}

// ------------------------------------------------------------------- Copilot

/// PiG's `normalizeDomain`: the hostname of the URL the input is, or of `https://` plus
/// the input; "" when there is none.
pub(crate) fn normalize_domain(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    url::Url::parse(&candidate)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

/// PiG's `getCopilotBaseURL`: the API URL from the token's `proxy-ep=` claim, else
/// the enterprise domain's, else the individual default.
pub(crate) fn copilot_base(token: &str, domain: &str) -> String {
    if let Some(start) = token.find("proxy-ep=") {
        let claim = &token[start + "proxy-ep=".len()..];
        let host = claim.split(';').next().unwrap_or_default();
        if !host.is_empty() {
            return match host.strip_prefix("proxy.") {
                Some(rest) => format!("https://api.{rest}"),
                None => format!("https://{host}"),
            };
        }
    }
    if !domain.is_empty() {
        return format!("https://copilot-api.{domain}");
    }
    "https://api.individual.githubcopilot.com".to_owned()
}

fn copilot_get(client: &reqwest::Client, url: &str, token: &str) -> reqwest::RequestBuilder {
    let mut request = client
        .get(url)
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {token}"));
    for (name, value) in COPILOT_HEADERS {
        request = request.header(name, value);
    }
    request
}

/// Exchanges a GitHub access token for a short-lived Copilot API token.
pub(crate) async fn copilot_access(
    client: &reqwest::Client,
    hosts: &CopilotHosts,
    github_token: &str,
    domain: &str,
) -> Result<Credential, String> {
    let url = match &hosts.token_api {
        Some(base) => format!("{base}/copilot_internal/v2/token"),
        None => format!(
            "https://api.{}/copilot_internal/v2/token",
            if domain.is_empty() {
                "github.com"
            } else {
                domain
            }
        ),
    };
    let (status, raw) = send(copilot_get(client, &url, github_token)).await?;
    if !ok(status) {
        return Err(format!("{status}: {}", body_text(&raw)));
    }
    let value = parse(&raw).ok_or("Invalid Copilot token response")?;
    if value.is_null() || matches!(value, Value::Bool(false)) {
        return Err("Invalid Copilot token response".into());
    }
    let (Some(token), Some(expires_at)) = (
        value.get("token").and_then(Value::as_str),
        member_number(&value, "expires_at"),
    ) else {
        return Err("Invalid Copilot token response fields".into());
    };
    let mut credential = credential(
        token,
        github_token,
        expires_at * 1000.0 - MINIMUM_VALIDITY_MS,
        &[
            "type",
            "refresh",
            "access",
            "expires",
            "enterpriseUrl",
            "availableModelIds",
        ],
    );
    credential.enterprise_url = text(domain);
    Ok(credential)
}

/// How long to keep retrying a rate-limited request.
#[derive(Clone, Copy, Default)]
pub(crate) struct Retry {
    pub max_retries: u32,
    pub max_elapsed: Duration,
}

/// PiG's `copilotFetchWithRetry`: a 429 is retried with exponential backoff or the
/// server's `Retry-After`, each attempt bounded by five seconds.
pub(crate) async fn copilot_fetch(
    build: impl Fn() -> reqwest::RequestBuilder,
    policy: Retry,
) -> Result<(u16, Vec<u8>), String> {
    let budget = policy.max_retries > 0 && !policy.max_elapsed.is_zero();
    let deadline = tokio::time::Instant::now() + policy.max_elapsed;
    let mut retry = 0u32;
    loop {
        let response = tokio::time::timeout(Duration::from_secs(5), build().send())
            .await
            .map_err(|_| "request timed out".to_owned())?
            .map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let mut delay = 500.0 * 2f64.powi(retry as i32);
        if let Some(after) = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
        {
            delay = match after.trim().parse::<f64>() {
                Ok(seconds) => seconds * 1000.0,
                // A date, or text, is not a delay PiG waits on.
                Err(_) => f64::NAN,
            };
        }
        let mut retryable = delay.is_finite() && status == 429 && retry != policy.max_retries;
        if budget {
            let left = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as f64;
            if delay >= left {
                retryable = false;
            }
        }
        if !retryable {
            let body = response.bytes().await.map_err(|error| error.to_string())?;
            return Ok((status, body.to_vec()));
        }
        drop(response);
        tokio::time::sleep(Duration::from_millis(delay.max(0.0) as u64)).await;
        retry += 1;
    }
}

/// The account's model catalogue, as PiG filters it.
pub(crate) struct Catalogue {
    pub available: Vec<String>,
    pub policy: Vec<String>,
}

pub(crate) async fn copilot_models(
    client: &reqwest::Client,
    hosts: &CopilotHosts,
    token: &str,
    domain: &str,
    policy: Retry,
    known: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Catalogue, String> {
    let base = hosts
        .api
        .clone()
        .unwrap_or_else(|| copilot_base(token, domain));
    // Some Individual accounts report false for every picker flag despite
    // explicit enabled policies; the fallback is limited to that endpoint.
    let fallback = hosts.api.is_none() && base == "https://api.individual.githubcopilot.com";
    let url = format!("{base}/models");
    let (status, raw) = copilot_fetch(
        || copilot_get(client, &url, token).header("X-GitHub-Api-Version", COPILOT_API_VERSION),
        policy,
    )
    .await?;
    if !ok(status) {
        return Err(format!("{status}: {}", body_text(&raw)));
    }
    parse_catalogue(&raw, fallback, known)
}

fn parse_catalogue(
    raw: &[u8],
    fallback: bool,
    known: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Catalogue, String> {
    let value = parse(raw).ok_or("Invalid JSON")?;
    let Some(items) = value.get("data").and_then(Value::as_array) else {
        return Err("Invalid Copilot models response".into());
    };
    struct Model {
        id: String,
        picker: bool,
        state: String,
    }
    let mut models = Vec::new();
    for item in items {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let tools_off = item
            .pointer("/capabilities/supports/tool_calls")
            .and_then(Value::as_bool)
            == Some(false);
        if tools_off {
            continue;
        }
        models.push(Model {
            id: id.to_owned(),
            picker: item
                .get("model_picker_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            state: item
                .pointer("/policy/state")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        });
    }
    let picked: Vec<String> = models
        .iter()
        .filter(|model| model.picker && model.state != "disabled")
        .map(|model| model.id.clone())
        .collect();
    let use_fallback = fallback && picked.is_empty();
    let available = if use_fallback {
        models
            .iter()
            .filter(|model| model.state == "enabled")
            .map(|model| model.id.clone())
            .collect()
    } else {
        picked
    };
    let policy = models
        .iter()
        .filter(|model| {
            model.state == "unconfigured" && known(&model.id) && (model.picker || use_fallback)
        })
        .map(|model| model.id.clone())
        .collect();
    Ok(Catalogue { available, policy })
}

/// Enables the models whose policy is still unconfigured, one request each. A
/// rate limit that outlasts its retries stops the batch.
pub(crate) async fn copilot_enable(
    client: &reqwest::Client,
    hosts: &CopilotHosts,
    token: &str,
    domain: &str,
    ids: &[String],
) -> Vec<String> {
    let base = hosts
        .api
        .clone()
        .unwrap_or_else(|| copilot_base(token, domain));
    let mut enabled = Vec::new();
    for id in ids {
        let url = format!("{base}/models/{id}/policy");
        let reply = copilot_fetch(
            || {
                let mut request = client
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .header("Authorization", format!("Bearer {token}"))
                    .header("openai-intent", "chat-policy")
                    .header("x-interaction-type", "chat-policy")
                    .body(r#"{"state":"enabled"}"#);
                for (name, value) in COPILOT_HEADERS {
                    request = request.header(name, value);
                }
                request
            },
            Retry {
                max_retries: 2,
                max_elapsed: Duration::from_secs(5),
            },
        )
        .await;
        match reply {
            Ok((429, _)) => break,
            Ok((status, _)) if ok(status) => enabled.push(id.clone()),
            _ => {}
        }
    }
    enabled
}

async fn copilot(
    client: &reqwest::Client,
    hosts: &CopilotHosts,
    github_token: &str,
    domain: &str,
    known: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Credential, String> {
    let mut refreshed = copilot_access(client, hosts, github_token, domain).await?;
    let access = String::from_utf8_lossy(&refreshed.access).into_owned();
    let catalogue = copilot_models(client, hosts, &access, domain, Retry::default(), known).await?;
    refreshed.available_model_ids = Some(serde_json::json!(catalogue.available).to_string());
    Ok(refreshed)
}

// ------------------------------------------------------------------- Resolve

/// Where the sign-in lives: a way to open the credential store, so a refresh
/// that outlives its request needs nothing borrowed from it.
#[derive(Clone)]
pub(crate) struct Source(Arc<dyn Fn() -> Credentials<Box<dyn SecretStore + Send>> + Send + Sync>);

impl Source {
    pub(crate) fn keychain(dir: PathBuf) -> Self {
        Source(Arc::new(move || {
            Credentials::new(Box::new(Keychain::new(dir.clone())) as Box<dyn SecretStore + Send>)
        }))
    }

    #[cfg(test)]
    pub(crate) fn custom(
        open: impl Fn() -> Box<dyn SecretStore + Send> + Send + Sync + 'static,
    ) -> Self {
        Source(Arc::new(move || Credentials::new(open())))
    }

    pub(crate) async fn read(&self, account: &str) -> Option<Credential> {
        let source = self.clone();
        let account = account.to_owned();
        tokio::task::spawn_blocking(move || (source.0)().read(&account).ok().flatten())
            .await
            .ok()
            .flatten()
    }
}

/// Go's `refreshStoredOAuth` takes this lock around its network call.
static REFRESH: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn expires_soon(credential: &Credential) -> bool {
    now_millis() + MINIMUM_VALIDITY_MS >= credential.expires_millis()
}

/// The stored sign-in to use, refreshed first when it expires within five
/// minutes; `None` where PiG would not resolve one (the sign-in was removed or
/// replaced meanwhile, or its refresh failed).
pub(crate) async fn resolve(
    source: &Source,
    hosts: &Hosts,
    kind: &str,
    oauth: bool,
    account: &str,
    known: fn(&str) -> bool,
) -> Option<Credential> {
    let stored = source.read(account).await?;
    if stored.is_api_key() {
        return Some(stored).filter(|credential| !credential.key.is_empty());
    }
    // A sign-in the provider has no OAuth for, or a credential of no type, is
    // not one PiG resolves.
    if !oauth || !stored.is_oauth() {
        return None;
    }
    if !expires_soon(&stored) {
        return Some(stored);
    }
    let (source, hosts, account, kind) = (
        source.clone(),
        hosts.clone(),
        account.to_owned(),
        kind.to_owned(),
    );
    // Its own task, so a caller that is dropped does not abandon a rotated token.
    tokio::spawn(async move {
        let _lock = REFRESH.lock().await;
        // Another request or process may have refreshed it while this one waited.
        let current = source.read(&account).await?;
        if !current.is_oauth() {
            return None;
        }
        if !expires_soon(&current) {
            return Some(current);
        }
        let refreshed =
            tokio::time::timeout(REFRESH_TIMEOUT, refresh(&hosts, &kind, &current, &known))
                .await
                .ok()?
                .ok()?;
        let stored = {
            let source = source.clone();
            let account = account.clone();
            tokio::task::spawn_blocking(move || {
                let (stored, error) = (source.0)().modify(&account, |_| Ok(Some(refreshed)));
                error.is_none().then_some(stored).flatten()
            })
            .await
            .ok()
            .flatten()
        };
        stored.filter(Credential::is_oauth)
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use polymux_providers::MemoryStore;
    use std::{collections::HashMap, sync::Mutex as StdMutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[derive(Clone, Debug, Default)]
    struct Seen {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    /// A loopback server that answers each request with the next scripted
    /// reply (the last one repeats) and records what it was asked.
    async fn serve(script: Vec<(u16, &str)>) -> (String, Arc<StdMutex<Vec<Seen>>>) {
        let script: Vec<(u16, String)> = script
            .into_iter()
            .map(|(code, body)| (code, body.to_owned()))
            .collect();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<StdMutex<Vec<Seen>>> = Arc::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (script, log) = (script.clone(), log.clone());
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, mut body) = loop {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break (
                                String::from_utf8_lossy(&raw[..at]).into_owned(),
                                raw[at + 4..].to_vec(),
                            );
                        }
                    };
                    let mut lines = head.lines();
                    let first = lines.next().unwrap_or_default().to_owned();
                    let mut parts = first.split(' ');
                    let (method, path) = (
                        parts.next().unwrap_or_default().to_owned(),
                        parts.next().unwrap_or_default().to_owned(),
                    );
                    let headers: HashMap<String, String> = lines
                        .filter_map(|line| line.split_once(':'))
                        .map(|(name, value)| (name.trim().to_lowercase(), value.trim().to_owned()))
                        .collect();
                    let length: usize = headers
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    while body.len() < length {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&chunk[..n]);
                    }
                    let index = {
                        let mut log = log.lock().unwrap();
                        log.push(Seen {
                            method,
                            path,
                            headers,
                            body: String::from_utf8_lossy(&body).into_owned(),
                        });
                        log.len() - 1
                    };
                    let (code, text) = script[index.min(script.len() - 1)].clone();
                    let reply = format!(
                        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        (base, seen)
    }

    fn hosts(base: &str) -> Hosts {
        let mut hosts = Hosts::live();
        hosts.anthropic_token = format!("{base}/anthropic");
        hosts.codex_token = format!("{base}/codex");
        hosts.chatgpt_token = format!("{base}/chatgpt");
        hosts.xai_token = format!("{base}/xai");
        hosts.meta_mint = format!("{base}/meta");
        hosts.kimi_host = base.to_owned();
        hosts.radius_gateway = base.to_owned();
        hosts.kimi_backoff = Duration::from_millis(1);
        hosts.copilot = CopilotHosts {
            token_api: Some(base.to_owned()),
            login: Some(base.to_owned()),
            api: Some(format!("{base}/api")),
        };
        hosts
    }

    fn stored(access: &str, refresh: &str, expires: f64) -> Credential {
        credential(access, refresh, expires, &REFRESH_FIRST)
    }

    fn jwt(claims: &str) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!("h.{}.s", URL_SAFE_NO_PAD.encode(claims))
    }

    fn standard_jwt(claims: &str) -> String {
        format!(
            "h.{}.s",
            base64::engine::general_purpose::STANDARD.encode(claims)
        )
    }

    fn within(value: i64, around: f64) -> bool {
        (value as f64 - around).abs() < 5000.0
    }

    fn never_known(_: &str) -> bool {
        false
    }

    async fn refreshed(
        kind: &str,
        hosts: &Hosts,
        current: &Credential,
    ) -> Result<Credential, String> {
        refresh(hosts, kind, current, &never_known).await
    }

    #[tokio::test]
    async fn anthropic_posts_json_and_keeps_the_five_minute_margin() {
        let (base, seen) = serve(vec![(
            200,
            r#"{"access_token":"A2","refresh_token":"R2","expires_in":3600}"#,
        )])
        .await;
        let got = refreshed("anthropic", &hosts(&base), &stored("A", "R1", 1.0))
            .await
            .unwrap();
        assert_eq!(got.access, b"A2");
        assert_eq!(got.refresh, b"R2");
        assert!(within(
            got.expires,
            now_millis() + 3600.0 * 1000.0 - 300_000.0
        ));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].method, "POST");
        assert_eq!(seen[0].path, "/anthropic");
        assert_eq!(seen[0].headers["content-type"], "application/json");
        assert_eq!(
            seen[0].body,
            r#"{"client_id":"9d1c250a-e61b-44d9-88ed-5944d1962f5e","grant_type":"refresh_token","refresh_token":"R1"}"#
        );
        let doc = got.encoded().unwrap();
        assert!(
            doc.starts_with(r#"{"type":"oauth","refresh":"R2","access":"A2","expires":"#),
            "{doc}"
        );
    }

    #[tokio::test]
    async fn anthropic_rejects_anything_but_a_200() {
        let (base, _) = serve(vec![(201, "{}")]).await;
        assert!(
            refreshed("anthropic", &hosts(&base), &stored("A", "R", 1.0))
                .await
                .is_err()
        );
        let (base, _) = serve(vec![(400, r#"{"error":"invalid_grant"}"#)]).await;
        assert!(
            refreshed("anthropic", &hosts(&base), &stored("A", "R", 1.0))
                .await
                .is_err()
        );
        let (base, _) = serve(vec![(200, "not json")]).await;
        assert!(
            refreshed("anthropic", &hosts(&base), &stored("A", "R", 1.0))
                .await
                .is_err()
        );
    }

    #[test]
    fn the_codex_account_comes_from_the_access_token() {
        let claims = r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct_1"}}"#;
        assert_eq!(codex_account_id(&standard_jwt(claims)), "acct_1");
        // atob takes the standard alphabet only: a URL-safe body that needs - or _ fails.
        let urlsafe = r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"a>>>?"}}"#;
        assert_eq!(codex_account_id(&standard_jwt(urlsafe)), "a>>>?");
        assert_eq!(codex_account_id(&jwt(urlsafe)), "");
        assert_eq!(codex_account_id("a.b"), "");
        assert_eq!(
            codex_account_id(&standard_jwt(r#"{"https://api.openai.com/auth":"x"}"#)),
            ""
        );
        assert_eq!(codex_account_id(&standard_jwt(r#"{"other":{}}"#)), "");
        assert_eq!(
            codex_account_id(&standard_jwt(
                r#"{"https://api.openai.com/auth":{"chatgpt_account_id":5}}"#
            )),
            ""
        );
    }

    #[tokio::test]
    async fn codex_refresh_needs_an_account_and_adds_no_margin() {
        let token =
            standard_jwt(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct_9"}}"#);
        let body = format!(r#"{{"access_token":"{token}","refresh_token":"R2","expires_in":100}}"#);
        let (base, seen) = serve(vec![(200, body.as_str())]).await;
        let got = refreshed("openai-codex", &hosts(&base), &stored("A", "R1", 1.0))
            .await
            .unwrap();
        assert_eq!(got.account_id, b"acct_9");
        assert!(within(got.expires, now_millis() + 100_000.0));
        assert_eq!(
            seen.lock().unwrap()[0].body,
            "grant_type=refresh_token&refresh_token=R1&client_id=app_EMoamEEZ73f0CkXaXp7hrann"
        );
        assert!(
            got.encoded()
                .unwrap()
                .starts_with(r#"{"type":"oauth","access":""#)
        );

        let (base, _) = serve(vec![(
            200,
            r#"{"access_token":"not-a-jwt","refresh_token":"R","expires_in":1}"#,
        )])
        .await;
        assert!(
            refreshed("openai-codex", &hosts(&base), &stored("A", "R", 1.0))
                .await
                .is_err()
        );
        let (base, _) = serve(vec![(
            200,
            r#"{"access_token":"a","refresh_token":"R","expires_in":"1"}"#,
        )])
        .await;
        assert!(
            refreshed("openai-codex", &hosts(&base), &stored("A", "R", 1.0))
                .await
                .is_err()
        );
    }

    fn chatgpt_credential(client: Option<&str>) -> Credential {
        let mut credential = stored("A", "R1", 1.0);
        if let Some(client) = client {
            credential
                .extra
                .insert(text("clientId"), serde_json::json!(client).to_string());
        }
        credential
    }

    #[tokio::test]
    async fn chatgpt_refresh_uses_the_client_issued_at_sign_in() {
        let (base, seen) = serve(vec![(
            200,
            r#"{"access_token":"A2","refresh_token":"R2","scope":"openid  chatgpt.tokens.use.direct","expires_in":600}"#,
        )])
        .await;
        let got = refreshed(
            "openai",
            &hosts(&base),
            &chatgpt_credential(Some("client_x")),
        )
        .await
        .unwrap();
        assert_eq!(
            seen.lock().unwrap()[0].body,
            "grant_type=refresh_token&client_id=client_x&refresh_token=R1&resource=https%3A%2F%2Fapi.openai.com%2Fv1"
        );
        assert!(within(got.expires, now_millis() + 600_000.0 - 180_000.0));
        assert_eq!(
            got.encoded()
                .unwrap()
                .split(r#""expires":"#)
                .nth(1)
                .unwrap()
                .split_once(',')
                .unwrap()
                .1,
            r#""clientId":"client_x","scopes":["openid","chatgpt.tokens.use.direct"]}"#
        );
        // No issued client, or no direct-token grant, is no sign-in.
        assert!(
            refreshed("openai", &hosts(&base), &chatgpt_credential(None))
                .await
                .is_err()
        );
        assert!(
            refreshed("openai", &hosts(&base), &chatgpt_credential(Some("  ")))
                .await
                .is_err()
        );
        let (base, _) = serve(vec![(
            200,
            r#"{"access_token":"A","refresh_token":"R","scope":"openid","expires_in":6}"#,
        )])
        .await;
        assert!(
            refreshed("openai", &hosts(&base), &chatgpt_credential(Some("c")))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn xai_keeps_the_old_refresh_token_when_the_new_reply_has_none() {
        let (base, seen) = serve(vec![(200, r#"{"access_token":"A2","expires_in":60}"#)]).await;
        let got = refreshed("xai", &hosts(&base), &stored("A", "R1", 1.0))
            .await
            .unwrap();
        assert_eq!(
            (got.access.as_slice(), got.refresh.as_slice()),
            (b"A2".as_slice(), b"R1".as_slice())
        );
        assert!(within(got.expires, now_millis() + 60_000.0 - 300_000.0));
        assert_eq!(
            seen.lock().unwrap()[0].body,
            "grant_type=refresh_token&client_id=b1a00492-073a-47ea-816f-4c329264a828&refresh_token=R1"
        );
        let (base, _) = serve(vec![(200, r#"{"access_token":"A2","refresh_token":"R2"}"#)]).await;
        let got = refreshed("xai", &hosts(&base), &stored("A", "R1", 1.0))
            .await
            .unwrap();
        assert_eq!(got.refresh, b"R2");
        assert!(within(got.expires, now_millis() + 3_600_000.0 - 300_000.0));
        for body in [
            r#"{"access_token":"A","refresh_token":""}"#,
            r#"{"access_token":"A","expires_in":0}"#,
            r#"{"refresh_token":"R"}"#,
            "nope",
        ] {
            let (base, _) = serve(vec![(200, body)]).await;
            assert!(
                refreshed("xai", &hosts(&base), &stored("A", "R1", 1.0))
                    .await
                    .is_err(),
                "{body}"
            );
        }
        let (base, _) = serve(vec![(400, r#"{"error":"invalid_grant"}"#)]).await;
        assert!(
            refreshed("xai", &hosts(&base), &stored("A", "R1", 1.0))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn meta_mints_a_new_key_from_the_identity_token() {
        let (base, seen) = serve(vec![(200, r#"{"api_key":"K2"}"#)]).await;
        let got = refreshed("meta", &hosts(&base), &stored("K1", "identity", 1.0))
            .await
            .unwrap();
        assert_eq!(
            (got.access.as_slice(), got.refresh.as_slice()),
            (b"K2".as_slice(), b"identity".as_slice())
        );
        assert!(within(got.expires, now_millis() + META_KEY_LIFE_MS));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].headers["authorization"], "Bearer identity");
        assert_eq!(seen[0].headers["x-api-version"], "1.0.0");
        assert_eq!(seen[0].body, "{}");
        for (status, body) in [
            (401, "{}"),
            (403, "{}"),
            (500, "{}"),
            (200, "{}"),
            (200, r#"{"api_key":""}"#),
        ] {
            let (base, _) = serve(vec![(status, body)]).await;
            assert!(
                refreshed("meta", &hosts(&base), &stored("K", "i", 1.0))
                    .await
                    .is_err(),
                "{status} {body}"
            );
        }
    }

    #[tokio::test]
    async fn kimi_retries_a_throttled_or_failing_server_but_not_a_refusal() {
        let ok_body = r#"{"access_token":"A2","refresh_token":"R2","expires_in":900}"#;
        let (base, seen) = serve(vec![(500, "oops"), (429, "{}"), (200, ok_body)]).await;
        let got = refreshed("kimi-coding", &hosts(&base), &stored("A", "R1", 1.0))
            .await
            .unwrap();
        assert_eq!(got.access, b"A2");
        assert_eq!(seen.lock().unwrap().len(), 3);
        assert_eq!(seen.lock().unwrap()[0].path, "/api/oauth/token");
        assert_eq!(
            seen.lock().unwrap()[0].body,
            "client_id=17e5f671-d194-4dfb-9706-5516cb48c098&grant_type=refresh_token&refresh_token=R1"
        );
        assert!(
            got.encoded()
                .unwrap()
                .starts_with(r#"{"type":"oauth","access":"A2","refresh":"R2","expires":"#)
        );

        let (base, seen) = serve(vec![(401, "{}"), (200, ok_body)]).await;
        assert!(
            refreshed("kimi-coding", &hosts(&base), &stored("A", "R1", 1.0))
                .await
                .is_err()
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
        let (base, seen) = serve(vec![(400, r#"{"error":"invalid_grant"}"#), (200, ok_body)]).await;
        assert!(
            refreshed("kimi-coding", &hosts(&base), &stored("A", "R1", 1.0))
                .await
                .is_err()
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
        // The fourth attempt is the last.
        let (base, seen) = serve(vec![(503, "{}")]).await;
        assert!(
            refreshed("kimi-coding", &hosts(&base), &stored("A", "R1", 1.0))
                .await
                .is_err()
        );
        assert_eq!(seen.lock().unwrap().len(), 4);
        let (base, _) = serve(vec![(
            200,
            r#"{"access_token":"A","refresh_token":"R","expires_in":0}"#,
        )])
        .await;
        assert!(
            refreshed("kimi-coding", &hosts(&base), &stored("A", "R1", 1.0))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn radius_reads_whatever_members_the_gateway_sends() {
        let (base, seen) = serve(vec![(
            200,
            r#"{"access_token":"A2","refresh_token":"R2","scope":"gateway","expires_in":120}"#,
        )])
        .await;
        let got = refreshed("radius", &hosts(&base), &stored("A", "R1", 1.0))
            .await
            .unwrap();
        assert_eq!(got.scope, b"gateway");
        assert!(within(got.expires, now_millis() + 120_000.0 - 60_000.0));
        assert_eq!(seen.lock().unwrap()[0].path, "/v1/oauth/token");
        assert_eq!(
            seen.lock().unwrap()[0].body,
            "grant_type=refresh_token&client_id=pi-gateway&refresh_token=R1"
        );
        // No expires_in is NaN, which never expires; no tokens are empty ones.
        let (base, _) = serve(vec![(200, "{}")]).await;
        let got = refreshed("radius", &hosts(&base), &stored("A", "R1", 1.0))
            .await
            .unwrap();
        assert!(got.expires_millis().is_nan() && got.access.is_empty() && got.refresh.is_empty());
        for (status, body) in [(200, "null"), (200, r#"{"access_token":5}"#), (500, "{}")] {
            let (base, _) = serve(vec![(status, body)]).await;
            assert!(
                refreshed("radius", &hosts(&base), &stored("A", "R1", 1.0))
                    .await
                    .is_err(),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn an_openrouter_key_comes_back_as_it_was() {
        let current = stored("K", "", 1.0);
        let got = refreshed("openrouter", &Hosts::live(), &current)
            .await
            .unwrap();
        assert_eq!(got, current);
    }

    #[test]
    fn copilot_names_its_api_from_the_token_or_the_domain() {
        assert_eq!(
            copilot_base("tid=1;proxy-ep=proxy.individual.githubcopilot.com;x=2", ""),
            "https://api.individual.githubcopilot.com"
        );
        assert_eq!(
            copilot_base("proxy-ep=copilot.example.com", "ghe.example.com"),
            "https://copilot.example.com"
        );
        assert_eq!(
            copilot_base("plain", "ghe.example.com"),
            "https://copilot-api.ghe.example.com"
        );
        assert_eq!(
            copilot_base("", ""),
            "https://api.individual.githubcopilot.com"
        );
        assert_eq!(normalize_domain("  Company.GHE.com "), "company.ghe.com");
        assert_eq!(
            normalize_domain("https://ghe.example.com/path"),
            "ghe.example.com"
        );
        assert_eq!(normalize_domain("   "), "");
        assert_eq!(normalize_domain("http://"), "");
    }

    #[tokio::test]
    async fn copilot_refresh_exchanges_the_token_and_lists_the_account_models() {
        let catalogue = r#"{"data":[
            {"id":"a","model_picker_enabled":true,"policy":{"state":"enabled"}},
            {"id":"b","model_picker_enabled":true,"policy":{"state":"disabled"}},
            {"id":"c","model_picker_enabled":false},
            {"id":"d","model_picker_enabled":true,"capabilities":{"supports":{"tool_calls":false}}},
            {"id":"e","model_picker_enabled":true,"policy":{"state":"unconfigured"}},
            "junk"]}"#;
        let (base, seen) = serve(vec![
            (
                200,
                r#"{"token":"tid=1;proxy-ep=proxy.x.com","expires_at":2000000000}"#,
            ),
            (200, catalogue),
        ])
        .await;
        let mut current = stored("old", "gh-token", 1.0);
        current.enterprise_url = text("Corp.GHE.com");
        let got = refreshed("github-copilot", &hosts(&base), &current)
            .await
            .unwrap();
        assert_eq!(got.access, b"tid=1;proxy-ep=proxy.x.com");
        assert_eq!(got.refresh, b"gh-token");
        assert_eq!(got.enterprise_url, b"corp.ghe.com");
        assert_eq!(got.expires, 2_000_000_000_000 - 300_000);
        assert_eq!(got.available_model_ids.as_deref(), Some(r#"["a","e"]"#));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].path, "/copilot_internal/v2/token");
        assert_eq!(seen[0].headers["authorization"], "Bearer gh-token");
        assert_eq!(seen[0].headers["editor-version"], "vscode/1.107.0");
        assert_eq!(seen[1].path, "/api/models");
        assert_eq!(seen[1].headers["x-github-api-version"], "2026-06-01");
        assert_eq!(
            seen[1].headers["authorization"],
            "Bearer tid=1;proxy-ep=proxy.x.com"
        );
    }

    #[tokio::test]
    async fn a_copilot_catalogue_that_fails_fails_the_refresh() {
        let (base, _) = serve(vec![
            (200, r#"{"token":"t","expires_at":1}"#),
            (500, "down"),
        ])
        .await;
        assert!(
            refreshed("github-copilot", &hosts(&base), &stored("o", "g", 1.0))
                .await
                .is_err()
        );
        let (base, _) = serve(vec![
            (200, r#"{"token":"t","expires_at":1}"#),
            (200, r#"{"nodata":1}"#),
        ])
        .await;
        assert!(
            refreshed("github-copilot", &hosts(&base), &stored("o", "g", 1.0))
                .await
                .is_err()
        );
        let (base, _) = serve(vec![(200, r#"{"token":"t"}"#)]).await;
        assert!(
            refreshed("github-copilot", &hosts(&base), &stored("o", "g", 1.0))
                .await
                .is_err()
        );
    }

    #[test]
    fn the_individual_endpoint_falls_back_to_enabled_policies() {
        let raw = br#"{"data":[
            {"id":"a","model_picker_enabled":false,"policy":{"state":"enabled"}},
            {"id":"b","model_picker_enabled":false,"policy":{"state":"unconfigured"}},
            {"id":"c","model_picker_enabled":false,"policy":{"state":"unconfigured"}}]}"#;
        let known = |id: &str| id != "c";
        let strict = parse_catalogue(raw, false, &known).unwrap();
        assert!(strict.available.is_empty() && strict.policy.is_empty());
        let lax = parse_catalogue(raw, true, &known).unwrap();
        assert_eq!(lax.available, ["a"]);
        assert_eq!(lax.policy, ["b"]);
    }

    #[tokio::test]
    async fn a_rate_limited_copilot_request_waits_the_servers_time() {
        let (base, seen) = serve(vec![(429, "slow"), (200, "{}")]).await;
        let client = client();
        let url = format!("{base}/x");
        let policy = Retry {
            max_retries: 2,
            max_elapsed: Duration::from_secs(5),
        };
        let (status, _) = copilot_fetch(|| client.get(&url), policy).await.unwrap();
        // No Retry-After: 500ms, then the retry succeeds.
        assert_eq!(status, 200);
        assert_eq!(seen.lock().unwrap().len(), 2);
        // Without a budget a 429 is the answer.
        let (base, seen) = serve(vec![(429, "slow"), (200, "{}")]).await;
        let url = format!("{base}/x");
        let (status, _) = copilot_fetch(|| client.get(&url), Retry::default())
            .await
            .unwrap();
        assert_eq!(status, 429);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    // ----- resolve

    #[derive(Clone, Default)]
    struct Shared(Arc<StdMutex<MemoryStore>>);

    impl SecretStore for Shared {
        fn set(&mut self, id: &str, value: &[u8]) -> Result<(), String> {
            self.0.lock().unwrap().set(id, value)
        }
        fn get(&mut self, id: &str) -> Result<Vec<u8>, String> {
            self.0.lock().unwrap().get(id)
        }
        fn delete(&mut self, id: &str) -> Result<(), String> {
            self.0.lock().unwrap().delete(id)
        }
    }

    fn source(store: &Shared) -> Source {
        let store = store.clone();
        Source::custom(move || Box::new(store.clone()))
    }

    fn put(store: &Shared, credential: Credential) {
        Credentials::new(store.clone())
            .modify("settings:acct", |_| Ok(Some(credential)))
            .1
            .map_or(Ok(()), Err)
            .unwrap();
    }

    fn get(store: &Shared) -> Credential {
        Credentials::new(store.clone())
            .read("acct")
            .unwrap()
            .unwrap()
    }

    const KIMI_OK: &str = r#"{"access_token":"A2","refresh_token":"R2","expires_in":900}"#;

    async fn resolved(store: &Shared, hosts: &Hosts, oauth: bool) -> Option<Credential> {
        resolve(
            &source(store),
            hosts,
            "kimi-coding",
            oauth,
            "acct",
            never_known,
        )
        .await
    }

    #[tokio::test]
    async fn a_sign_in_with_time_left_is_used_without_a_request() {
        let (base, seen) = serve(vec![(200, KIMI_OK)]).await;
        let store = Shared::default();
        put(&store, stored("A", "R", now_millis() + 3_600_000.0));
        let got = resolved(&store, &hosts(&base), true).await.unwrap();
        assert_eq!(got.access, b"A");
        assert!(seen.lock().unwrap().is_empty());
        // An expiry PiG cannot read (absent, so NaN) never triggers a refresh.
        let mut forever = stored("A", "R", 1.0);
        forever.expiry = Credential::decoded(r#"{"type":"oauth","access":"A","refresh":"R"}"#)
            .unwrap()
            .expiry;
        forever.expires = 0;
        put(&store, forever);
        assert_eq!(
            resolved(&store, &hosts(&base), true).await.unwrap().access,
            b"A"
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_sign_in_inside_the_margin_is_refreshed_and_stored() {
        let (base, seen) = serve(vec![(200, KIMI_OK)]).await;
        let store = Shared::default();
        put(&store, stored("A", "R1", now_millis() + 60_000.0));
        let got = resolved(&store, &hosts(&base), true).await.unwrap();
        assert_eq!(got.access, b"A2");
        assert_eq!(
            get(&store).refresh,
            b"R2",
            "the rotated token is what is stored"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
        // Fresh now: the next resolve asks nothing.
        assert_eq!(
            resolved(&store, &hosts(&base), true).await.unwrap().access,
            b"A2"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_refresh_leaves_the_old_sign_in_readable() {
        let (base, _) = serve(vec![(401, "{}")]).await;
        let store = Shared::default();
        let before = stored("A", "R1", 1.0);
        put(&store, before.clone());
        assert!(resolved(&store, &hosts(&base), true).await.is_none());
        assert_eq!(get(&store).refresh, b"R1");
        assert_eq!(get(&store).access, b"A");
    }

    #[tokio::test]
    async fn concurrent_requests_refresh_once() {
        let (base, seen) = serve(vec![(200, KIMI_OK)]).await;
        let store = Shared::default();
        put(&store, stored("A", "R1", 1.0));
        let hosts = hosts(&base);
        let (one, two, three) = tokio::join!(
            resolved(&store, &hosts, true),
            resolved(&store, &hosts, true),
            resolved(&store, &hosts, true),
        );
        assert!(
            [one, two, three]
                .iter()
                .all(|got| got.as_ref().is_some_and(|c| c.access == b"A2"))
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "a rotating refresh token must be spent once"
        );
    }

    #[tokio::test]
    async fn a_dropped_request_does_not_lose_the_rotated_token() {
        let (base, seen) = serve(vec![(200, KIMI_OK)]).await;
        let store = Shared::default();
        put(&store, stored("A", "R1", 1.0));
        let hosts = hosts(&base);
        let request = tokio::spawn({
            let (store, hosts) = (store.clone(), hosts.clone());
            async move { resolved(&store, &hosts, true).await }
        });
        // Abandon the caller as soon as the provider has been asked.
        while seen.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        request.abort();
        for _ in 0..200 {
            if get(&store).refresh == b"R2" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the refresh was abandoned with the request");
    }

    #[tokio::test]
    async fn only_a_usable_credential_resolves() {
        let (base, _) = serve(vec![(200, KIMI_OK)]).await;
        let store = Shared::default();
        // Nothing stored.
        assert!(resolved(&store, &hosts(&base), true).await.is_none());
        // An API key resolves where it has a key; a provider with no OAuth refuses a sign-in.
        put(&store, Credential::api_key("sk-1"));
        assert!(resolved(&store, &hosts(&base), false).await.is_some());
        put(&store, stored("A", "R", now_millis() + 3_600_000.0));
        assert!(resolved(&store, &hosts(&base), false).await.is_none());
        assert!(resolved(&store, &hosts(&base), true).await.is_some());
        // A credential of no type resolves to nothing.
        put(
            &store,
            Credential {
                kind: text("other"),
                ..Default::default()
            },
        );
        assert!(resolved(&store, &hosts(&base), true).await.is_none());
    }

    // ----- the provider test route

    async fn route(
        kind: &str,
        store: &Shared,
        hosts: &Hosts,
    ) -> (u16, Value, polymux_settings::Provider) {
        use http_body_util::BodyExt;
        // Tests of one provider run side by side, so each gets its own directory.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "polymux-oauth-route-{}-{}-{}",
            std::process::id(),
            kind,
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = crate::serve::settings::Settings::open(&dir, dir.join("keys")).unwrap();
        settings
            .store
            .set_providers(&[polymux_settings::Provider {
                id: "p".into(),
                kind: kind.into(),
                name: "P".into(),
                enabled: true,
                connections: polymux_settings::GoList(Some(vec![
                    polymux_settings::ProviderConnection {
                        id: "acct".into(),
                        ..Default::default()
                    },
                ])),
                ..Default::default()
            }])
            .unwrap();
        let reply =
            super::super::scope::test_with(&settings, "p", None, &source(store), hosts).await;
        let status = reply.status().as_u16();
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        let saved = settings.store.providers().remove(0);
        std::fs::remove_dir_all(&dir).ok();
        (
            status,
            serde_json::from_slice(&body).unwrap_or(Value::Null),
            saved,
        )
    }

    fn model_ids(provider: &polymux_settings::Provider) -> Vec<String> {
        provider
            .models
            .0
            .iter()
            .flatten()
            .map(|model| model.id.clone())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_test_route_refreshes_an_expiring_sign_in_and_lists_its_models() {
        let (base, seen) = serve(vec![(200, KIMI_OK)]).await;
        let store = Shared::default();
        put(&store, stored("A", "R1", now_millis() + 60_000.0));
        let (status, _, saved) = route("kimi-coding", &store, &hosts(&base)).await;
        assert_eq!(status, 200);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(
            get(&store).access,
            b"A2",
            "the refreshed sign-in was stored"
        );
        assert!(
            !model_ids(&saved).is_empty(),
            "the catalogue's models were saved"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_test_route_answers_one_502_when_the_sign_in_cannot_be_used() {
        let (base, _) = serve(vec![(401, r#"{"error":"invalid_grant"}"#)]).await;
        let store = Shared::default();
        put(&store, stored("A", "R1", now_millis() + 60_000.0));
        let (status, body, saved) = route("kimi-coding", &store, &hosts(&base)).await;
        assert_eq!(status, 502);
        assert_eq!(body["code"], "provider_test");
        assert_eq!(
            get(&store).access,
            b"A",
            "a failed refresh keeps the old sign-in"
        );
        assert!(model_ids(&saved).is_empty(), "nothing was saved");
        // No stored sign-in at all answers the same.
        let (status, _, _) = route("kimi-coding", &Shared::default(), &hosts(&base)).await;
        assert_eq!(status, 502);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_test_route_lists_only_the_models_a_copilot_account_can_use() {
        let store = Shared::default();
        let mut account = credential(
            "tid",
            "gho",
            now_millis() + 3_600_000.0,
            &[
                "type",
                "refresh",
                "access",
                "expires",
                "enterpriseUrl",
                "availableModelIds",
            ],
        );
        account.available_model_ids = Some(r#"["claude-sonnet-4.6"]"#.to_owned());
        put(&store, account);
        let (status, _, saved) =
            route("github-copilot", &store, &hosts("http://127.0.0.1:1")).await;
        assert_eq!(status, 200);
        assert_eq!(model_ids(&saved), ["claude-sonnet-4.6"]);
    }
}
