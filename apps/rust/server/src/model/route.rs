//! Chat-time use of a signed-in provider.
//!
//! Go streams a turn through PiG's own provider: the stored sign-in is resolved
//! (and refreshed) at each request, and PiG shapes that request for the provider
//! (endpoint, headers, the account a ChatGPT token names, Copilot's headers).
//! This module resolves the sign-in the same way and hands the worker what it
//! needs: the endpoint, the credential, the provider's own headers and the wire
//! protocol. The worker speaks the protocol; Copilot's per-request headers are
//! derived there from the request body, since they depend on the transcript.
//!
//! The recorded PiG requests in tests/oauth-requests.json pin the result.

use crate::serve::provider::oauth::{self, Hosts, Source};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, sync::LazyLock};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// PiG's providers that sign in with OAuth and that chat can use. Radius streams over
/// PiG's pi-messages wire to its gateway, which the worker speaks through Octet's
/// native pi-messages codec; its sign-in ends at once in both servers and a key
/// saves the same (`TestRustServeRadius`).
pub(crate) const KINDS: [&str; 9] = [
    "anthropic",
    "openai-codex",
    "openai",
    "github-copilot",
    "xai",
    "meta",
    "kimi-coding",
    "openrouter",
    "radius",
];

/// PiG's wire API, endpoint, headers and capabilities for every model of every
/// signed-in provider, recorded from the pinned catalogue: a row is the API,
/// the base URL, the model's own headers (or null) and what the model can do.
type Models = BTreeMap<String, BTreeMap<String, Vec<Value>>>;

static MODELS: LazyLock<Models> = LazyLock::new(|| {
    let mut models: Models = serde_json::from_str(include_str!("../../tests/oauth-models.json"))
        .expect("invalid embedded provider models");
    let additions: Models = serde_json::from_str(include_str!("routes.json"))
        .expect("invalid PiG v0.9.5 provider models");
    for (kind, rows) in additions {
        models.get_mut(&kind).expect("known provider").extend(rows);
    }
    models
});

/// PiG's User-Agent for requests that are its own.
const PIG_VERSION: &str = "pig/0.7.0+1.5.0";
/// The identity PiG gives an Anthropic subscription.
const CLAUDE_CODE: &str = "claude-cli/2.1.280";
/// PiG's cap on a session identifier it sends as a header.
const SESSION_LIMIT: usize = 64;

/// What the worker is told about the wire.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Shape {
    pub api: &'static str,
    pub auth: &'static str,
    /// The catalogue's provider the route belongs to (the worker keys PiG's per-provider wire rules on it).
    pub provider: String,
    /// What the model can do and how its catalogue entry shapes a request.
    pub facts: Value,
}

/// Where and how to send one turn's requests.
pub(crate) struct Resolved {
    pub api_key: Zeroizing<String>,
    pub base_url: String,
    pub headers: BTreeMap<String, String>,
    pub shape: Shape,
    /// The model's own output cap, as PiG's fallback layer asks for it.
    pub max_output_tokens: u64,
    pub window: u64,
    /// The reasoning level the request carries: the agent's, held to what the model offers; none for off.
    pub thinking: Option<String>,
}

/// A signed-in provider a bot is pinned to.
#[derive(Clone)]
pub(crate) struct Route {
    kind: String,
    model: String,
    /// The connection whose sign-in this is.
    account: String,
    api: String,
    base: String,
    model_headers: BTreeMap<String, String>,
    facts: Value,
    source: Source,
    hosts: Hosts,
    /// A loopback server standing in for the provider (debug builds only).
    base_override: Option<String>,
    /// The thinking level the agent asked for.
    reasoning: String,
}

impl Route {
    /// The route for one model of a signed-in provider, or why there is none.
    pub(crate) fn new(
        kind: &str,
        model: &str,
        account: &str,
        key_dir: &std::path::Path,
    ) -> Result<Self> {
        if !KINDS.contains(&kind) {
            return Err("serve model does not support this provider's sign-in".into());
        }
        let row = MODELS
            .get(kind)
            .and_then(|models| models.get(model))
            .ok_or("serve model requires a model the provider offers")?;
        let text = |index: usize| row.get(index).and_then(Value::as_str).unwrap_or_default();
        let model_headers = row
            .get(2)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
            .collect();
        Ok(Self {
            kind: kind.to_owned(),
            model: model.to_owned(),
            account: account.to_owned(),
            api: text(0).to_owned(),
            base: text(1).trim_end_matches('/').to_owned(),
            model_headers,
            facts: row.get(3).cloned().unwrap_or(Value::Null),
            source: Source::keychain(key_dir.to_owned()),
            hosts: Hosts::live(),
            base_override: test_url(),
            reasoning: String::new(),
        })
    }

    /// The agent's reasoning level, which every request carries once held to the model's.
    pub(crate) fn with_reasoning(mut self, level: &str) -> Self {
        self.reasoning = level.to_owned();
        self
    }

    /// Reads the sign-in, refreshing it when it expires within five minutes,
    /// and shapes the request PiG would send for it.
    pub(crate) async fn resolve(&self, session: &str) -> Result<Resolved> {
        let credential = oauth::resolve(
            &self.source,
            &self.hosts,
            &self.kind,
            true,
            &self.account,
            crate::serve::provider::scope::copilot_model_known,
        )
        .await
        .ok_or("the provider sign-in could not be resolved")?;
        if credential.is_oauth() {
            let access = String::from_utf8_lossy(&credential.access).into_owned();
            let domain =
                oauth::normalize_domain(&String::from_utf8_lossy(&credential.enterprise_url));
            return self.shape(&access, &domain, session, true);
        }
        // A stored API key is PiG's own credential for a built-in provider too.
        let key = String::from_utf8_lossy(&credential.key).into_owned();
        self.shape(&key, "", session, false)
    }

    /// The request PiG shapes for a token: pure, so tests can pin it.
    pub(crate) fn shape(
        &self,
        access: &str,
        domain: &str,
        session: &str,
        oauth: bool,
    ) -> Result<Resolved> {
        let kind = self.kind.as_str();
        // ChatGPT's Codex backend has only a sign-in: a stored key leaves it unconfigured.
        if kind == "openai-codex" && !oauth {
            return Err("Provider is not configured".into());
        }
        let mut headers = BTreeMap::new();
        headers.insert("accept".to_owned(), "application/json".to_owned());
        let mut base = if kind == "github-copilot" {
            oauth::copilot_base(access, domain)
        } else {
            self.base.clone()
        };
        let session = session.chars().take(SESSION_LIMIT).collect::<String>();
        let (api, auth) = match self.api.as_str() {
            "anthropic-messages" => {
                headers.insert(
                    "anthropic-dangerous-direct-browser-access".to_owned(),
                    "true".to_owned(),
                );
                // The worker adds PiG's `?beta=true` to the messages path.
                base = format!("{base}/v1");
                match kind {
                    "anthropic" if oauth => {
                        headers.insert("user-agent".to_owned(), CLAUDE_CODE.to_owned());
                        headers.insert("x-app".to_owned(), "cli".to_owned());
                        ("anthropic-messages", "anthropic-oauth")
                    }
                    "anthropic" => ("anthropic-messages", "x-api-key"),
                    "openrouter" => ("anthropic-messages", "x-api-key"),
                    _ => ("anthropic-messages", "copilot"),
                }
            }
            "openai-codex-responses" => {
                let account = oauth::codex_account_id(access);
                if account.is_empty() {
                    return Err("the ChatGPT sign-in names no account".into());
                }
                headers.insert("accept".to_owned(), "text/event-stream".to_owned());
                headers.insert("chatgpt-account-id".to_owned(), account);
                headers.insert(
                    "openai-beta".to_owned(),
                    "responses=experimental".to_owned(),
                );
                headers.insert("originator".to_owned(), "pig".to_owned());
                if !session.is_empty() {
                    headers.insert("session-id".to_owned(), session.clone());
                    headers.insert("x-client-request-id".to_owned(), session.clone());
                }
                base = format!("{base}/codex");
                ("codex-responses", "bearer")
            }
            "openai-responses" => {
                if !session.is_empty() {
                    headers.insert("session_id".to_owned(), session.clone());
                    headers.insert("x-client-request-id".to_owned(), session.clone());
                }
                (
                    "openai-responses",
                    if kind == "github-copilot" {
                        "copilot"
                    } else {
                        "bearer"
                    },
                )
            }
            "pi-messages" => ("pi-messages", "bearer"),
            "openai-completions" => {
                if kind == "openrouter" && !session.is_empty() {
                    headers.insert("x-session-id".to_owned(), session.clone());
                }
                (
                    "openai-chat",
                    if kind == "github-copilot" {
                        "copilot"
                    } else {
                        "bearer"
                    },
                )
            }
            _ => return Err("serve model does not support this provider's API".into()),
        };
        if kind == "openrouter" && api == "anthropic-messages" && !session.is_empty() {
            headers.insert("x-session-id".to_owned(), session);
        }
        if api == "pi-messages" {
            headers.insert("accept".to_owned(), "text/event-stream".to_owned());
        }
        if !headers.contains_key("user-agent") {
            headers.insert("user-agent".to_owned(), pig_agent());
        }
        // The model's own headers (Copilot's identity) win over PiG's defaults.
        for (name, value) in &self.model_headers {
            headers.insert(name.to_ascii_lowercase(), value.clone());
        }
        if let Some(url) = &self.base_override {
            base = url.clone();
            // A stand-in server has no path; the worker still adds the API's own.
            if api == "anthropic-messages" || api == "pi-messages" {
                base = format!("{base}/v1");
            } else if api == "codex-responses" {
                base = format!("{base}/codex");
            }
        }
        Ok(Resolved {
            api_key: Zeroizing::new(access.to_owned()),
            base_url: base,
            headers,
            shape: Shape {
                api,
                auth,
                provider: kind.to_owned(),
                facts: self.facts.clone(),
            },
            max_output_tokens: self.facts["max"].as_u64().unwrap_or_default(),
            window: self.facts["window"].as_u64().unwrap_or_default(),
            thinking: clamp_thinking(&self.reasoning, &self.facts["levels"]),
        })
    }
}

/// PiG's thinking levels, lowest first.
const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// PiG's `ClampThinkingLevel` as the fallback layer sends it: the nearest level the model offers (the next one up
/// first, then down), where "off" sends no level at all.
fn clamp_thinking(level: &str, offered: &Value) -> Option<String> {
    let available: Vec<&str> = offered
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    // The harness asks for no level when the bot's is off, and no provider turns that into one.
    if level.is_empty() || level == "off" {
        return None;
    }
    let chosen = if available.contains(&level) {
        level
    } else if let Some(at) = LEVELS.iter().position(|candidate| *candidate == level) {
        LEVELS[at..]
            .iter()
            .chain(LEVELS[..at].iter().rev())
            .find(|candidate| available.contains(candidate))
            .copied()
            .or_else(|| available.first().copied())
            .unwrap_or("off")
    } else {
        available.first().copied().unwrap_or("off")
    };
    (chosen != "off").then(|| chosen.to_owned())
}

/// PiG's detailed User-Agent: its version, the kernel release and the CPU.
fn pig_agent() -> String {
    let mut name: libc::utsname = unsafe { std::mem::zeroed() };
    let (os, release, arch) = if unsafe { libc::uname(&mut name) } == 0 {
        let text = |field: &[libc::c_char]| {
            let bytes: Vec<u8> = field
                .iter()
                .take_while(|c| **c != 0)
                .map(|c| *c as u8)
                .collect();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        (
            text(&name.sysname).to_ascii_lowercase(),
            text(&name.release),
            text(&name.machine),
        )
    } else {
        (String::new(), String::new(), String::new())
    };
    // Node's vocabulary for the CPU, as PiG reports it.
    let arch = match arch.as_str() {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "i386" | "i686" => "ia32",
        other => other,
    };
    format!("{PIG_VERSION} ({os} {release}; {arch})")
}

/// A stand-in provider for tests: only a literal loopback HTTP address, and
/// only in debug builds, so a token can never be sent to one by environment.
fn test_url() -> Option<String> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let url = std::env::var("POLYMUX_TEST_PROVIDER_URL").ok()?;
    let parsed = url::Url::parse(&url).ok()?;
    (parsed.scheme() == "http"
        && parsed.host_str() == Some("127.0.0.1")
        && parsed.port().is_some()
        && parsed.path() == "/"
        && parsed.query().is_none())
    .then(|| url.trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests;
