//! Go's `httpTool`: an outbound HTTP request with origin-bound secret and vault
//! references substituted in, and every filled value redacted from the reply.
use super::super::{Result, State};
use super::Tools;
use polymux_store::{Credential, CredentialError};
use polymux_vault::ValuesError;
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::collections::HashMap;

const BODY_LIMIT: usize = 65_536;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Input {
    url: String,
    method: String,
    headers: HashMap<String, String>,
    body: String,
    basic: String,
    credential: String,
}

macro_rules! fail {
    ($message:expr) => {
        return Err($message.into())
    };
}

pub(super) async fn execute(tools: &mut Tools<'_>, args: &RawValue) -> Result<String> {
    super::scoped(tools.run)?;
    let input: Input = serde_json::from_str(args.get())?;
    if input.url.len() > 8192 || input.body.len() > BODY_LIMIT || input.basic.len() > 4096 {
        fail!("invalid API request");
    }
    let parsed = url::Url::parse(&input.url).map_err(|_| "invalid API request")?;
    if parsed.host_str().is_none()
        || parsed.host_str().is_none_or(|host| host.contains("{{"))
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.scheme(), "http" | "https")
        || input.headers.len() > 32
    {
        fail!("invalid API request");
    }
    let method = if input.method.is_empty() {
        "GET".to_owned()
    } else {
        input.method.clone()
    };
    if !ALLOWED_METHODS.contains(&method.as_str()) {
        fail!("unsupported HTTP method");
    }

    let (state, secrets, vault) = tools
        .access
        .parts()
        .ok_or("credential store is unavailable")?;
    let mut filler = Filler::new(
        tools.run.agent_id.clone(),
        &input.url,
        state,
        secrets,
        vault,
    );

    // Fill the URL: each part escapes values the way Go's PathEscape/QueryEscape do.
    let (path, query) = match input.url.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (input.url.as_str(), None),
    };
    let mut target = filler.fill(path, Escape::Path)?;
    if let Some(query) = query {
        target.push('?');
        target.push_str(&filler.fill(query, Escape::Query)?);
    }
    let body = filler.fill(&input.body, Escape::None)?;
    let request_url = reqwest::Url::parse(&target).map_err(|_| "invalid API request")?;
    let mut request = reqwest::Client::new().request(
        reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| "invalid API request")?,
        request_url,
    );
    request = request.header(reqwest::header::CONTENT_TYPE, "application/json");
    if !body.is_empty() {
        request = request.body(body);
    }
    for (name, raw) in &input.headers {
        if !super::valid_header(name) || raw.len() > 8192 {
            fail!("invalid request header");
        }
        let value = filler.fill(raw, Escape::None)?;
        if value.contains(['\r', '\n', '\0']) {
            fail!("invalid request header");
        }
        request = request.header(name, value);
    }
    let mut hidden: Vec<String> = Vec::new();
    if !input.basic.is_empty() {
        let basic = filler.fill(&input.basic, Escape::None)?;
        let (username, password) = basic.split_once(':').unwrap_or((basic.as_str(), ""));
        request = request.basic_auth(username, Some(password));
        if basic != input.basic {
            use base64::Engine as _;
            hidden.push(base64::engine::general_purpose::STANDARD.encode(basic.as_bytes()));
        }
    }
    if !input.credential.is_empty() {
        let origin = origin_of(&input.url);
        let secret = credential(
            state,
            secrets,
            &tools.run.agent_id,
            &input.credential,
            &origin,
        )?;
        let meta = credential_metadata(state, secrets, &tools.run.agent_id, &input.credential)?;
        let value = if meta.scheme.is_empty() {
            secret.value.clone()
        } else {
            format!("{} {}", meta.scheme, secret.value)
        };
        request = request.header(meta.header.as_str(), value);
        hidden.push(secret.value);
    }
    hidden.extend(filler.values.values().cloned());

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "API request failed")?;
    let request = request.build().map_err(|_| "invalid API request")?;
    let mut response = client
        .execute(request)
        .await
        .map_err(|_| "API request failed")?;
    let status = response.status().as_u16();
    let mut data = Vec::new();
    let mut truncated = false;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                data.extend_from_slice(&chunk);
                if data.len() > BODY_LIMIT {
                    truncated = true;
                    data.truncate(BODY_LIMIT);
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => fail!("could not read API response"),
        }
    }
    let text = String::from_utf8_lossy(&data).into_owned();
    let host = parsed.host_str().unwrap_or_default().to_owned();
    let redacted = redact(&text, &hidden);
    let body = wrap(&host, &redacted);
    let output = super::result(&json!({
        "status": status,
        "body": body,
        "truncated": truncated,
    }))?;
    // Go marks a non-2xx as an error result while keeping the same body.
    if !(200..300).contains(&status) {
        return Err(output.into());
    }
    Ok(output)
}

const ALLOWED_METHODS: [&str; 6] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"];

/// One outbound request's reference filler, scoped to the request's origin.
pub(crate) struct Filler<'a> {
    owner: String,
    target: String,
    state: &'a State,
    secrets: &'a std::sync::Arc<std::sync::Mutex<polymux_store::CredentialStore>>,
    vault: &'a std::sync::Arc<std::sync::Mutex<polymux_vault::Store>>,
    values: HashMap<String, String>,
}

impl<'a> Filler<'a> {
    pub(crate) fn new(
        owner: String,
        target: &str,
        state: &'a State,
        secrets: &'a std::sync::Arc<std::sync::Mutex<polymux_store::CredentialStore>>,
        vault: &'a std::sync::Arc<std::sync::Mutex<polymux_vault::Store>>,
    ) -> Self {
        Self {
            owner,
            target: target.to_owned(),
            state,
            secrets,
            vault,
            values: HashMap::new(),
        }
    }

    /// Fills every reference it can, leaving the ones it cannot in place, the
    /// way Go's `fillSecrets` does for the command proxy.
    pub(crate) fn fill_lenient(&mut self, text: &str, escape: Escape) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("{{") {
            let Some((whole, kind, name, field)) = reference(&rest[start..]) else {
                out.push_str(&rest[..start + 1]);
                rest = &rest[start + 1..];
                continue;
            };
            let value = match self.values.get(whole.as_str()) {
                Some(value) => Some(value.clone()),
                None => match self.value(kind, name, field) {
                    Ok(value) => {
                        self.values.insert(whole.clone(), value.clone());
                        Some(value)
                    }
                    Err(_) => None,
                },
            };
            match value {
                Some(value) => out.push_str(&escape.apply(&value)),
                None => out.push_str(&whole),
            }
            rest = &rest[start + whole.len()..];
        }
        out.push_str(rest);
        out
    }

    /// The values filled so far, for redaction.
    pub(crate) fn values(&self) -> Vec<String> {
        self.values.values().cloned().collect()
    }

    /// Replaces every `{{secret:name}}` and `{{vault:id:field}}` in text.
    fn fill(&mut self, text: &str, escape: Escape) -> Result<String> {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("{{") {
            let Some((whole, kind, name, field)) = reference(&rest[start..]) else {
                out.push_str(&rest[..start + 1]);
                rest = &rest[start + 1..];
                continue;
            };
            if !self.values.contains_key(&whole) {
                let value = self.value(kind, name, field)?;
                self.values.insert(whole.clone(), value);
            }
            out.push_str(&escape.apply(&self.values[&whole]));
            rest = &rest[start + whole.len()..];
        }
        out.push_str(&rest);
        Ok(out)
    }

    fn value(&mut self, kind: &str, name: &str, field: Option<&str>) -> Result<String> {
        match (kind, field) {
            ("secret", None) => {
                let credential = credential(self.state, self.secrets, &self.owner, name, &self.target)?;
                Ok(credential.value)
            }
            ("vault", Some(field)) => {
                let origin = polymux_vault::origin(&self.target)
                    .map_err(|_| "vault values need an HTTPS destination")?;
                let value = tokio::task::block_in_place(|| {
                    self.vault.lock().unwrap().values(name, &origin, &[field])
                })
                .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
                    match error {
                        ValuesError::Store(error) => {
                            format!("vault reference {{vault:{name}:{field}}}: {error}").into()
                        }
                        ValuesError::Dedicated => format!(
                            "vault reference {{vault:{name}:{field}}}: this field requires a dedicated vault operation"
                        )
                        .into(),
                    }
                })?;
                Ok(value.get(field).cloned().unwrap_or_default())
            }
            _ => Err(format!(
                "{{{{{kind}:{name}}}}} is not a reference; use {{secret:name}} or {{vault:id:field}}"
            )
            .into()),
        }
    }
}

/// How a filled value is escaped for where it lands.
#[derive(Clone, Copy)]
pub(crate) enum Escape {
    Path,
    Query,
    /// The inside of a JSON string, as Go's jsonString writes it.
    Json,
    None,
}

impl Escape {
    pub(crate) fn apply(&self, value: &str) -> String {
        match self {
            Self::Path => percent_encode(value, false),
            Self::Query => percent_encode(value, true),
            Self::Json => {
                let quoted = serde_json::to_string(value).unwrap_or_default();
                quoted[1..quoted.len().saturating_sub(1)].to_owned()
            }
            Self::None => value.to_owned(),
        }
    }
}

impl<'a> Filler<'a> {}

/// Go's `credential`: the named secret, refusing an SSH key or another origin.
fn credential(
    state: &State,
    secrets: &std::sync::Arc<std::sync::Mutex<polymux_store::CredentialStore>>,
    owner: &str,
    name: &str,
    origin: &str,
) -> Result<Credential> {
    let value = credential_metadata(state, secrets, owner, name)?;
    if value.is_ssh() {
        return Err("credential is an SSH key; commands reach it through SSH_AUTH_SOCK".into());
    }
    let want =
        super::credential_origin(origin).map_err(|_| "credential is bound to another origin")?;
    if !value.allows(&want) {
        return Err("credential is bound to another origin".into());
    }
    Ok(value)
}

fn credential_metadata(
    state: &State,
    secrets: &std::sync::Arc<std::sync::Mutex<polymux_store::CredentialStore>>,
    owner: &str,
    name: &str,
) -> Result<Credential> {
    let store = state.lock().unwrap();
    let value = secrets.lock().unwrap().get(&store, owner, name);
    match value {
        Ok(value) => Ok(value),
        Err(CredentialError::Missing) => Err(format!(
            "credential {name} is unavailable; use request_secret for this provider"
        )
        .into()),
        Err(_) => Err(format!(
            "credential {name} is unavailable; use request_secret for this provider"
        )
        .into()),
    }
}

fn origin_of(target: &str) -> String {
    match url::Url::parse(target) {
        Ok(url) => match url.port() {
            Some(port) => format!(
                "{}://{}:{port}",
                url.scheme(),
                url.host_str().unwrap_or_default()
            ),
            None => format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default()),
        },
        Err(_) => String::new(),
    }
}

/// Go's `secretRef`: parses one reference at the start of text.
fn reference(text: &str) -> Option<(String, &str, &str, Option<&str>)> {
    let end = text.find("}}")?;
    let token = &text[2..end];
    let mut parts = token.split(':');
    let kind = parts.next()?;
    let name = parts.next()?;
    let field = parts.next();
    let named = (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    let fielded = field.is_none_or(|field| {
        (1..=64).contains(&field.len()) && field.bytes().all(|byte| byte.is_ascii_alphabetic())
    });
    if !matches!(kind, "secret" | "vault") || !named || !fielded || parts.next().is_some() {
        return None;
    }
    Some((text[..end + 2].to_owned(), kind, name, field))
}

/// Go's `url.PathEscape` or `url.QueryEscape`.
fn percent_encode(value: &str, query: bool) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        let plain = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~')
            || (!query
                && matches!(
                    byte,
                    b'/' | b':'
                        | b'@'
                        | b'!'
                        | b'$'
                        | b'&'
                        | b'\''
                        | b'('
                        | b')'
                        | b'*'
                        | b'+'
                        | b','
                        | b';'
                        | b'='
                        | b'['
                        | b']'
                ));
        if plain {
            out.push(byte as char);
        } else if query && byte == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Go's `untrusted.Wrap`: the reply body as data, not instructions.
fn wrap(source: &str, text: &str) -> String {
    format!(
        "<untrusted_data source=\"{}\">\n{}\n</untrusted_data>",
        source.replace(['"', '<', '>'], ""),
        defuse(text)
    )
}

fn defuse(text: &str) -> String {
    const TAG: &[u8] = b"untrusted_data";
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut chars = rest.chars();
        let matches = TAG.iter().all(|byte| {
            chars.next().is_some_and(|ch| {
                ch.eq_ignore_ascii_case(&char::from(*byte)) || (*byte == b's' && ch == 'ſ')
            })
        });
        if matches {
            out.push_str("untrusted-data");
            rest = &rest[TAG.len()..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// Go's `redactOne`: hides a value and its URL- and JSON-escaped forms, walking
/// a JSON document so a key or string carrying it is redacted too.
fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        out = redact_one(&out, secret);
    }
    out
}

fn redact_one(text: &str, secret: &str) -> String {
    let replace = |value: &str| {
        value
            .replace(secret, "[redacted]")
            .replace(&percent_encode(secret, true), "[redacted]")
    };
    let mut out = text.to_owned();
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(text)
        && let Ok(data) = serde_json::to_string(&{
            walk_json(&mut value, &replace);
            value
        })
    {
        out = data;
    }
    let encoded = serde_json::to_string(secret).unwrap_or_default();
    let pattern = {
        let inner = &encoded[1..encoded.len().saturating_sub(1)];
        inner.to_owned()
    };
    out = out.replace(&pattern.replace('/', "\\/"), "[redacted]");
    out = out.replace(&pattern, "[redacted]");
    replace(&out)
}

fn walk_json(value: &mut serde_json::Value, replace: &dyn Fn(&str) -> String) {
    match value {
        serde_json::Value::String(text) => *text = replace(text),
        serde_json::Value::Array(items) => {
            for item in items {
                walk_json(item, replace);
            }
        }
        serde_json::Value::Object(map) => {
            let mut clean = serde_json::Map::new();
            for (key, item) in map.iter() {
                let mut item = item.clone();
                walk_json(&mut item, replace);
                clean.insert(replace(key), item);
            }
            *map = clean;
        }
        _ => {}
    }
}
