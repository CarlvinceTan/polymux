//! The provider routes Go mounts outside the first-bot window: editing
//! providers and their connections, testing one, and the sign-in routes a
//! provider login runs through.
//!
//! Go's `loginRoutes` runs its sign-ins with PiG's auth engine, which this
//! serve does not port. Every refusal a request meets before a sign-in would
//! start is answered exactly; a sign-in that would start reports
//! `login_runtime`, and testing a builtin whose credential this serve cannot
//! resolve shows the same 502 Go prints when its sign-in cannot be resolved.

use super::{CATALOGUE, Http, describe, json_reply, native_denial, no_store, scalar, valid_url};
use crate::serve::settings::{
    INVALID_JSON, ONE_OBJECT, Settings, StructList, field, json_text, object,
};
use crate::{Body, fail, full};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use polymux_providers::{
    AuthKind, Credentials, Keychain, catalogue, hex, key_id, new_connection_id, next_name, options,
    random, set_key as store_key_on,
};
use polymux_settings::{
    GoList, GoMap, Provider, ProviderConnection, ProviderModel, SettingsPatch, to_json,
};
use serde_json::value::RawValue;
use std::path::Path;
use std::sync::LazyLock;
use tokio::sync::Mutex;

// Go serializes the provider routes with one mutex, held across the network
// a provider test makes.
static GUARD: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

const URL_ISSUE: &str = "Enter an HTTP or HTTPS provider URL without credentials.";
const ID_ISSUE: &str = "Enter a provider ID, name and supported type.";
const SAVE_ISSUE: &str =
    "Could not save provider: use unique IDs and keep credentials out of headers.";
const ORDER_ISSUE: &str = "Providers changed. Couldn\u{2019}t save their order.";
const TEST_SIGNIN: &str = "Couldn\u{2019}t sign in to this provider. Sign in again.";
const TEST_REACH: &str = "Could not reach provider. Check the endpoint and retry.";
const TEST_REJECTED: &str = "Provider rejected model discovery. Check the key and endpoint.";
const TEST_ID: &str = "Provider returned a model without an ID.";
const INVALID_LOGIN: &str = "This provider can\u{2019}t be signed in to.";
const LOGIN_ENDED: &str = "This sign-in has ended. Start again.";

/// A provider write or sign-in route, carrying the segments Go's mux matched.
pub enum Scope {
    Create,
    Order,
    Update(String),
    Remove(String),
    Test(String),
    AddConnection(String),
    SetKey {
        provider: String,
        connection: String,
    },
    PatchConnection {
        provider: String,
        connection: String,
    },
    DeleteConnection {
        provider: String,
        connection: String,
    },
    StartLogin,
    // Go finds a running sign-in by ID. This serve starts none, so every
    // route for one answers as ended and the ID is never read.
    GetLogin,
    AnswerLogin,
    CancelLogin,
}

impl Scope {
    /// Matches the route Go's mux would run, segment for segment. Go's
    /// wildcards match one non-empty segment, statics outrank them, and each
    /// segment is percent-decoded as it is matched.
    pub fn parse(method: &Method, path: &str) -> Option<Self> {
        let raw = path.strip_prefix('/')?.split('/').collect::<Vec<_>>();
        if raw.iter().any(|part| part.is_empty()) {
            return None;
        }
        let decoded = |part: &str| {
            percent_encoding::percent_decode_str(part)
                .decode_utf8()
                .map(|part| part.into_owned())
                .unwrap_or_else(|_| part.to_owned())
        };
        let method = method.clone();
        let is = |name: &str, part: &str| name == decoded(part);
        match raw.as_slice() {
            ["providers"] => (method == Method::POST).then_some(Self::Create),
            ["providers", first] if is("order", first) => {
                (method == Method::PUT).then_some(Self::Order)
            }
            ["providers", first] if is("logins", first) => {
                (method == Method::POST).then_some(Self::StartLogin)
            }
            ["providers", first] => match method {
                Method::PATCH => Some(Self::Update(decoded(first))),
                Method::DELETE => Some(Self::Remove(decoded(first))),
                _ => None,
            },
            ["providers", id, sub] if is("test", sub) && method == Method::POST => {
                Some(Self::Test(decoded(id)))
            }
            ["providers", first, _login] if is("logins", first) => match method {
                Method::GET | Method::HEAD => Some(Self::GetLogin),
                Method::DELETE => Some(Self::CancelLogin),
                _ => None,
            },
            ["providers", id, sub] if is("connections", sub) => {
                (method == Method::POST).then(|| Self::AddConnection(decoded(id)))
            }
            ["providers", first, _login, answer]
                if is("logins", first) && is("answer", answer) && method == Method::POST =>
            {
                Some(Self::AnswerLogin)
            }
            ["providers", id, sub, connection] if is("connections", sub) => match method {
                Method::PATCH => Some(Self::PatchConnection {
                    provider: decoded(id),
                    connection: decoded(connection),
                }),
                Method::DELETE => Some(Self::DeleteConnection {
                    provider: decoded(id),
                    connection: decoded(connection),
                }),
                _ => None,
            },
            ["providers", id, sub, connection, key]
                if is("connections", sub) && is("key", key) && method == Method::PUT =>
            {
                Some(Self::SetKey {
                    provider: decoded(id),
                    connection: decoded(connection),
                })
            }
            _ => None,
        }
    }

    /// Whether Go serves this route regardless of serve mode: reading a
    /// sign-in is mounted like any other GET.
    pub fn reads(&self) -> bool {
        matches!(self, Self::GetLogin)
    }

    pub async fn reply(self, http: &Http, request: Request<Incoming>) -> Response<Body> {
        // Go's guarded routes and the sign-in start and read set the header
        // before anything else; the answer and cancel routes do not.
        let keep = !matches!(self, Self::AnswerLogin | Self::CancelLogin);
        let mut reply = self.handle(http, request).await;
        if keep {
            no_store(&mut reply);
        }
        reply
    }

    async fn handle(self, http: &Http, request: Request<Incoming>) -> Response<Body> {
        if let Some(denied) = native_denial(&request) {
            return denied;
        }
        let settings = &http.settings;
        // Go's guarded wrapper answers an unknown provider before any handler
        // reads a body.
        let named = match &self {
            Scope::Update(id) | Scope::Remove(id) | Scope::Test(id) | Scope::AddConnection(id) => {
                Some(id.as_str())
            }
            Scope::SetKey { provider, .. }
            | Scope::PatchConnection { provider, .. }
            | Scope::DeleteConnection { provider, .. } => Some(provider.as_str()),
            _ => None,
        };
        if let Some(id) = named
            && !settings
                .store
                .providers()
                .iter()
                .any(|provider| provider.id == id)
        {
            return unknown_provider();
        }
        match self {
            Scope::Create => create(settings, request).await,
            Scope::Order => order(settings, request).await,
            Scope::Update(id) => update(settings, &id, request).await,
            Scope::Remove(id) => remove(settings, &id).await,
            Scope::Test(id) => test(settings, &id, request.uri().query()).await,
            Scope::AddConnection(id) => add_connection(settings, &id, request).await,
            Scope::SetKey {
                provider,
                connection,
            } => set_connection_key(settings, &provider, &connection, request).await,
            Scope::PatchConnection {
                provider,
                connection,
            } => patch_connection(settings, &provider, &connection, request).await,
            Scope::DeleteConnection {
                provider,
                connection,
            } => delete_connection(settings, &provider, &connection).await,
            Scope::StartLogin => start_login(settings, &http.data, request).await,
            // This serve starts no sign-ins, so none is still known: the read
            // and the answer and cancel routes all report one that has ended.
            Scope::GetLogin | Scope::AnswerLogin | Scope::CancelLogin => ended_signin(),
        }
    }
}

fn unknown_provider() -> Response<Body> {
    fail(
        StatusCode::NOT_FOUND,
        "unknown_provider",
        "Provider not found.",
    )
}

fn ended_signin() -> Response<Body> {
    fail(StatusCode::NOT_FOUND, "unknown_login", LOGIN_ENDED)
}

fn connection_missing() -> Response<Body> {
    fail(
        StatusCode::NOT_FOUND,
        "unknown_connection",
        "Connection not found.",
    )
}

fn key_store() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "key_store",
        "Could not store API key. Retry.",
    )
}

/// Go's `save`: every entry takes its list position, and the registry refuses
/// duplicate IDs and credential headers before Settings writes the file.
fn save(settings: &Settings, list: &mut [Provider]) -> Result<(), Response<Body>> {
    for (order, provider) in list.iter_mut().enumerate() {
        provider.order = order as i64;
    }
    settings
        .save_providers(list)
        .map_err(|_| fail(StatusCode::BAD_REQUEST, "provider_save", SAVE_ISSUE))
}

fn index_of(list: &[Provider], id: &str) -> usize {
    list.iter()
        .position(|provider| provider.id == id)
        .unwrap_or_default()
}

/// Go's `reply`: the submitted copy with its sign-in state and reasoning
/// levels added, keeping the order the copy itself carries.
fn projection(settings: &Settings, provider: &Provider) -> Option<String> {
    let provider = provider.clone();
    let described = tokio::task::block_in_place(|| {
        let keys = Keychain::new(settings.key_dir.clone());
        describe(keys, std::slice::from_ref(&provider))
    });
    to_json(&described[0])
}

fn list_projection(settings: &Settings, list: &[Provider]) -> Option<String> {
    let list = list.to_vec();
    tokio::task::block_in_place(|| {
        let keys = Keychain::new(settings.key_dir.clone());
        to_json(&describe(keys, &list))
    })
}

/// The store a write runs on: Go's routes use the normal credential store,
/// which may migrate a legacy Keychain item as it reads.
fn credentials(settings: &Settings) -> Credentials<Keychain> {
    Credentials::new(Keychain::new(settings.key_dir.clone()))
}

/// Go's `checkProvider`: PiG providers keep PiG's endpoint.
fn check(provider: &mut Provider) -> Option<&'static str> {
    if let Some(builtin) = CATALOGUE.builtin(&provider.kind) {
        provider.base_url = builtin.base_url.clone();
    } else if !valid_url(&provider.base_url) {
        return Some(URL_ISSUE);
    }
    if !CATALOGUE.valid(&provider.kind)
        || provider.name.trim().is_empty()
        || provider.id.is_empty()
        || provider.id.contains(['/', '\\', '"', '\r', '\n', '~'])
    {
        return Some(ID_ISSUE);
    }
    None
}

async fn create(settings: &Settings, request: Request<Incoming>) -> Response<Body> {
    let mut provider = match super::decode(request.into_body()).await {
        Ok(provider) => provider,
        Err(message) => return fail(StatusCode::BAD_REQUEST, "invalid_request", message),
    };
    if let Some(issue) = check(&mut provider) {
        return fail(StatusCode::BAD_REQUEST, "invalid_provider", issue);
    }
    let _lock = GUARD.lock().await;
    let mut list = settings.store.providers();
    if list.iter().any(|stored| stored.id == provider.id) {
        return fail(
            StatusCode::CONFLICT,
            "provider_exists",
            "This provider already exists.",
        );
    }
    provider.connections = GoList(Some(vec![ProviderConnection {
        id: provider.id.clone(),
        enabled: true,
        ..ProviderConnection::default()
    }]));
    // Go echoes the submitted provider, whose order is the one it arrived with.
    let submitted = provider.clone();
    list.push(provider);
    if let Err(reply) = save(settings, &mut list) {
        return reply;
    }
    json_reply(projection(settings, &submitted))
}

async fn order(settings: &Settings, request: Request<Incoming>) -> Response<Body> {
    let ids = match decode_ids(request.into_body()).await {
        Ok(ids) => ids,
        Err(message) => return fail(StatusCode::BAD_REQUEST, "invalid_request", message),
    };
    let _lock = GUARD.lock().await;
    let mut rest = settings.store.providers();
    let mut ordered: Vec<Provider> = Vec::new();
    for id in &ids {
        let Some(index) = rest.iter().position(|provider| provider.id == *id) else {
            return fail(StatusCode::CONFLICT, "provider_order", ORDER_ISSUE);
        };
        ordered.push(rest.remove(index));
    }
    if !rest.is_empty() {
        return fail(StatusCode::CONFLICT, "provider_order", ORDER_ISSUE);
    }
    if let Err(reply) = save(settings, &mut ordered) {
        return reply;
    }
    json_reply(list_projection(settings, &ordered))
}

async fn update(settings: &Settings, id: &str, request: Request<Incoming>) -> Response<Body> {
    let _lock = GUARD.lock().await;
    let stored = {
        let list = settings.store.providers();
        let Some(stored) = list.into_iter().find(|provider| provider.id == id) else {
            return unknown_provider();
        };
        stored
    };
    // Go decodes onto the saved provider, so missing fields keep their values.
    let mut provider = match decode_into(request.into_body(), stored.clone()).await {
        Ok(provider) => provider,
        Err(message) => return fail(StatusCode::BAD_REQUEST, "invalid_request", message),
    };
    if provider.id != stored.id {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            "Provider ID cannot change.",
        );
    }
    // Go decodes a submitted list onto the stored connections and then
    // restores the stored list's length: the first stored elements keep the
    // merged fields, and anything past the stored count is discarded.
    provider.connections = match (stored.connections.0.clone(), provider.connections.0) {
        (Some(stored_list), Some(merged)) => {
            let list = stored_list
                .into_iter()
                .enumerate()
                .map(|(index, item)| merged.get(index).cloned().unwrap_or(item))
                .collect();
            GoList(Some(list))
        }
        (Some(stored_list), None) => GoList(Some(stored_list)),
        (None, _) => GoList(None),
    };
    if let Some(issue) = check(&mut provider) {
        return fail(StatusCode::BAD_REQUEST, "invalid_provider", issue);
    }
    let mut list = settings.store.providers();
    let index = index_of(&list, id);
    let submitted = provider.clone();
    list[index] = provider;
    if let Err(reply) = save(settings, &mut list) {
        return reply;
    }
    json_reply(projection(settings, &submitted))
}

async fn remove(settings: &Settings, id: &str) -> Response<Body> {
    let _lock = GUARD.lock().await;
    let mut list = settings.store.providers();
    let index = index_of(&list, id);
    let gone = list.remove(index);
    if let Err(reply) = save(settings, &mut list) {
        return reply;
    }
    // Go then retires the connections' credentials, logging a failure, and
    // clears a default that named the provider it just removed.
    let mut credentials = credentials(settings);
    for connection in gone.connections.0.as_deref().unwrap_or_default() {
        let account = connection.id.clone();
        let _ = tokio::task::block_in_place(|| credentials.delete(&account));
    }
    if settings.store.snapshot().default_provider == gone.id {
        let empty = String::new();
        let patch = SettingsPatch {
            default_provider: Some(empty.clone()),
            default_model: Some(empty),
            ..SettingsPatch::default()
        };
        if tokio::task::block_in_place(|| settings.store.update(&patch)).is_err() {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "provider_save",
                "Removed the provider, but couldn't reset the default model. Choose one in Settings.",
            );
        }
    }
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(full(""))
        .expect("static reply")
}

async fn test(settings: &Settings, id: &str, query: Option<&str>) -> Response<Body> {
    let _lock = GUARD.lock().await;
    let list = settings.store.providers();
    let Some(mut provider) = list.into_iter().find(|provider| provider.id == id) else {
        return unknown_provider();
    };
    let account = match query_connection(query) {
        Some(account) if !account.is_empty() => account,
        _ => key_id(&provider),
    };
    if !provider
        .connections
        .0
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|connection| connection.id == account)
    {
        return connection_missing();
    }
    if CATALOGUE.builtin(&provider.kind).is_some() {
        // Go resolves the stored sign-in, refreshing it where that needs the
        // network. This serve carries only the stored API key and reports the
        // same 502 Go answers once resolution fails.
        let mut credentials = credentials(settings);
        let credential = tokio::task::block_in_place(|| {
            let _ = &mut credentials;
            credentials.read(&account).ok().flatten()
        });
        let Some(credential) = credential else {
            return fail(StatusCode::BAD_GATEWAY, "provider_test", TEST_SIGNIN);
        };
        if !credential.is_api_key() || credential.key.is_empty() {
            return fail(StatusCode::BAD_GATEWAY, "provider_test", TEST_SIGNIN);
        }
        let previous = provider.models.0.clone().unwrap_or_default();
        let kind = provider.kind.clone();
        provider.models = GoList(Some(
            polymux_providers::models(&CATALOGUE, &kind, AuthKind::ApiKey, &previous)
                .unwrap_or_default(),
        ));
    } else {
        let key = {
            let account = account.clone();
            let mut keys = Keychain::new(settings.key_dir.clone());
            tokio::task::block_in_place(|| {
                use polymux_providers::SecretStore;
                keys.get(&account).unwrap_or_default()
            })
        };
        let key = String::from_utf8_lossy(&key).into_owned();
        let models = match discover(&provider, &key).await {
            Ok(Ok(models)) => models,
            Ok(Err(message)) => {
                return fail(StatusCode::BAD_GATEWAY, "provider_test", message);
            }
            Err(reply) => return reply,
        };
        provider.models = GoList(Some(models));
    }
    let mut list = settings.store.providers();
    let index = index_of(&list, id);
    let submitted = provider.clone();
    list[index] = provider;
    if let Err(reply) = save(settings, &mut list) {
        return reply;
    }
    json_reply(projection(settings, &submitted))
}

/// Go's `discovery`: the model list an OpenAI-compatible endpoint lists.
async fn discover(
    provider: &Provider,
    key: &str,
) -> Result<Result<Vec<ProviderModel>, &'static str>, Response<Body>> {
    if !valid_url(&provider.base_url) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "invalid_url",
            "Enter a valid provider URL.",
        ));
    }
    let url = format!("{}/models", provider.base_url.trim_end_matches('/'));
    let mut request = discovery_client().get(&url);
    if let Some(headers) = provider.headers.0.as_ref() {
        for (name, value) in headers {
            // Go sets each header and lets the transport refuse a bad one.
            request = request.header(name.as_str(), value.as_str());
        }
    }
    if !key.is_empty() {
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(_) => {
            return Err(fail(StatusCode::BAD_GATEWAY, "provider_test", TEST_REACH));
        }
    };
    if response.status() != StatusCode::OK {
        return Ok(Err(TEST_REJECTED));
    }
    // Go decodes through a 1 MiB limit, so a longer body fails the read.
    let mut body = Vec::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await.unwrap_or_default() {
        if body.len() + chunk.len() > (1 << 20) {
            return Ok(Err(TEST_REJECTED));
        }
        body.extend_from_slice(&chunk);
    }
    let mut items = serde_json::Deserializer::from_slice(&body).into_iter::<Discovered>();
    let parsed = match items.next() {
        Some(Ok(parsed)) => parsed,
        _ => return Ok(Err(TEST_REJECTED)),
    };
    let mut models = Vec::new();
    for model in parsed.data.unwrap_or_default() {
        let model = model.unwrap_or_default();
        let id = model.id.unwrap_or_default();
        if id.is_empty() {
            return Ok(Err(TEST_ID));
        }
        let tags = match model.tags {
            Some(tags) if !tags.is_empty() => Some(tags),
            _ => catalogue(&provider.kind)
                .map(|tags| tags.iter().map(|tag| (*tag).to_owned()).collect()),
        };
        models.push(ProviderModel {
            id,
            tags: GoList(tags),
            enabled: true,
            context_window: model.length.unwrap_or(0),
            reasoning: GoList(None),
        });
    }
    Ok(Ok(models))
}

#[derive(serde::Deserialize)]
struct Discovered {
    data: Option<Vec<Option<DiscoveredModel>>>,
}

#[derive(Default, serde::Deserialize)]
struct DiscoveredModel {
    #[serde(default)]
    id: Option<String>,
    tags: Option<Vec<String>>,
    #[serde(rename = "context_length", default)]
    length: Option<i64>,
}

fn discovery_client() -> reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default()
    });
    CLIENT.clone()
}

async fn add_connection(
    settings: &Settings,
    id: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    let _lock = GUARD.lock().await;
    let list = settings.store.providers();
    let Some(provider) = list.into_iter().find(|provider| provider.id == id) else {
        return unknown_provider();
    };
    let mut key = String::new();
    let mut name = String::new();
    if let Err(message) = decode_fields(request.into_body(), |field, value| match field {
        "key" => scalar(&mut key, value),
        "name" => scalar(&mut name, value),
        _ => Err(INVALID_JSON),
    })
    .await
    {
        return fail(StatusCode::BAD_REQUEST, "invalid_request", message);
    }
    let key = key.trim().to_owned();
    if key.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "invalid_key", "Enter an API key.");
    }
    if provider.kind == "groq" {
        // Go checks Groq's authenticated model list before it stores the key.
        let base = CATALOGUE
            .builtin("groq")
            .map(|builtin| builtin.base_url.clone())
            .unwrap_or_default();
        if !verify_key(&base, &key).await {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_key",
                "This API key was rejected. Check it and try again.",
            );
        }
    }
    let given = name.trim().to_owned();
    let name = if given.is_empty() {
        next_name(&provider, "API key")
    } else {
        given
    };
    let connection = ProviderConnection {
        id: new_connection_id(&provider.id),
        name,
        enabled: true,
        ..ProviderConnection::default()
    };
    // Go stores the key before the list, and removes it again when saving fails.
    let mut credentials = credentials(settings);
    let account = connection.id.clone();
    if tokio::task::block_in_place(|| credentials.store_key(&account, &key)).is_err() {
        return key_store();
    }
    let mut list = settings.store.providers();
    let index = index_of(&list, id);
    let submitted = {
        list[index]
            .connections
            .0
            .get_or_insert_default()
            .push(connection.clone());
        list[index].clone()
    };
    if let Err(reply) = save(settings, &mut list) {
        let _ = tokio::task::block_in_place(|| {
            let _ = &mut credentials;
            credentials.delete(&account)
        });
        return reply;
    }
    json_reply(projection(settings, &submitted))
}

/// Go's `VerifyKey`: Groq's model list answers 200, and every refusal fails.
async fn verify_key(base_url: &str, key: &str) -> bool {
    let request = discovery_client()
        .get(format!("{base_url}/models"))
        .header("Authorization", format!("Bearer {key}"));
    matches!(
        request
            .send()
            .await
            .map(|response| response.status().as_u16()),
        Ok(200)
    )
}

async fn set_connection_key(
    settings: &Settings,
    provider: &str,
    connection: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    let _lock = GUARD.lock().await;
    let mut key = String::new();
    if let Err(message) = decode_fields(request.into_body(), |field, value| match field {
        "key" => scalar(&mut key, value),
        _ => Err(INVALID_JSON),
    })
    .await
    {
        return fail(StatusCode::BAD_REQUEST, "invalid_request", message);
    }
    let list = settings.store.providers();
    let Some(index) = list.iter().position(|item| item.id == provider) else {
        return unknown_provider();
    };
    let Some(target) = list[index]
        .connections
        .0
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|candidate| candidate.id == connection)
    else {
        return connection_missing();
    };
    let account = target.id.clone();
    let saved = list[index].clone();
    let key = key.trim().to_owned();
    if key.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "invalid_key", "Enter an API key.");
    }
    // Go's registry checks the connection belongs to a saved provider as it stores.
    let mut credentials = credentials(settings);
    if tokio::task::block_in_place(|| {
        store_key_on(&settings.store, &mut credentials, &account, &key)
    })
    .is_err()
    {
        return key_store();
    }
    // Go re-synchronises the registry after a key change, without a settings write.
    settings.providers_changed();
    json_reply(projection(settings, &saved))
}

async fn patch_connection(
    settings: &Settings,
    provider: &str,
    connection: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    let _lock = GUARD.lock().await;
    let mut name: Option<String> = None;
    let mut enabled: Option<bool> = None;
    if let Err(message) = decode_fields(request.into_body(), |field_, value| match field_ {
        "name" => {
            name = field::<Option<String>>(value)?;
            Ok(())
        }
        "enabled" => {
            enabled = field::<Option<bool>>(value)?;
            Ok(())
        }
        _ => Err(INVALID_JSON),
    })
    .await
    {
        return fail(StatusCode::BAD_REQUEST, "invalid_request", message);
    }
    let mut list = settings.store.providers();
    let index = index_of(&list, provider);
    let mut provider = list[index].clone();
    let Some(target) = provider
        .connections
        .0
        .as_deref()
        .unwrap_or_default()
        .iter()
        .position(|candidate| candidate.id == connection)
    else {
        return connection_missing();
    };
    let connections = provider.connections.0.get_or_insert_default();
    if let Some(name) = &name {
        connections[target].name = name.trim().to_owned();
    }
    if let Some(enabled) = enabled {
        connections[target].enabled = enabled;
    }
    let submitted = provider.clone();
    list[index] = provider;
    if let Err(reply) = save(settings, &mut list) {
        return reply;
    }
    json_reply(projection(settings, &submitted))
}

async fn delete_connection(
    settings: &Settings,
    provider: &str,
    connection: &str,
) -> Response<Body> {
    let _lock = GUARD.lock().await;
    let mut list = settings.store.providers();
    let index = index_of(&list, provider);
    let mut provider = list[index].clone();
    let connections = provider.connections.0.clone().unwrap_or_default();
    let Some(gone_index) = connections
        .iter()
        .position(|candidate| candidate.id == connection)
    else {
        return connection_missing();
    };
    if connections.len() == 1 {
        return fail(
            StatusCode::CONFLICT,
            "last_connection",
            "A provider needs a connection. Remove the provider instead.",
        );
    }
    let gone = connections[gone_index].clone();
    let mut rest = connections;
    rest.remove(gone_index);
    let mut credentials = credentials(settings);
    // Bots pinned to the provider run on the connection that shares its ID, so
    // the next one takes it over: its credential is copied into place before
    // anything is deleted, and the old one put back if saving fails.
    let mut promoted = String::new();
    let mut previous = None;
    let owner = provider.id.clone();
    if gone.id == owner {
        let next = rest[0].id.clone();
        previous = tokio::task::block_in_place(|| {
            let _ = &mut credentials;
            credentials.read(&owner).ok().flatten()
        });
        let next_credential = tokio::task::block_in_place(|| {
            let _ = &mut credentials;
            credentials.read(&next).ok().flatten()
        });
        if let Some(credential) = next_credential {
            let moved = tokio::task::block_in_place(|| {
                let _ = &mut credentials;
                credentials
                    .modify(&owner, |_| Ok(Some(credential.clone())))
                    .1
            });
            if moved.is_some() {
                return fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "key_store",
                    "Couldn\u{2019}t move the next connection into place.",
                );
            }
            promoted = next;
        } else {
            let removed = tokio::task::block_in_place(|| {
                let _ = &mut credentials;
                credentials.delete(&owner)
            });
            if removed.is_err() {
                return fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "key_store",
                    "Couldn\u{2019}t remove this connection\u{2019}s credentials.",
                );
            }
        }
        rest[0].id = owner.clone();
    }
    provider.connections = GoList(Some(rest));
    let submitted = provider.clone();
    list[index] = provider;
    if let Err(reply) = save(settings, &mut list) {
        if gone.id == owner
            && let Some(previous) = previous
        {
            let _ = tokio::task::block_in_place(|| {
                let _ = &mut credentials;
                credentials.modify(&owner, |_| Ok(Some(previous.clone())))
            });
        }
        return reply;
    }
    let retired = match promoted.is_empty() {
        true => gone.id.clone(),
        false => promoted.clone(),
    };
    if gone.id != owner || !promoted.is_empty() {
        let _ = tokio::task::block_in_place(|| {
            let _ = &mut credentials;
            credentials.delete(&retired)
        });
    }
    json_reply(projection(settings, &submitted))
}

/// Go's `loginRoutes` start: every refusal it answers before PiG's auth
/// engine would run, then the sign-in itself, which this serve does not start.
async fn start_login(
    settings: &Settings,
    data: &Path,
    request: Request<Incoming>,
) -> Response<Body> {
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
    if !provider.is_empty() {
        // Another account for a provider, or signing in again, keeps its models.
        kind.clear();
        for stored in settings.store.providers() {
            if stored.id != provider {
                continue;
            }
            kind = stored.kind.clone();
            if !connection.is_empty()
                && !stored
                    .connections
                    .0
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(|candidate| candidate.id == connection)
            {
                return connection_missing();
            }
        }
    }
    if CATALOGUE.builtin(&kind).is_none()
        || !options(&CATALOGUE)
            .iter()
            .any(|option| option.kind == kind && option.auth == auth)
    {
        return fail(StatusCode::BAD_REQUEST, "invalid_login", INVALID_LOGIN);
    }
    if auth == "oauth" && login_device(data).is_none() {
        // Go prepares the stable device ID before it starts, and fails with
        // 500 when the file cannot be written.
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "login_device",
            "Couldn\u{2019}t prepare sign-in on this server.",
        );
    }
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "login_runtime",
        "Rust serve does not run provider sign-ins yet.",
    )
}

/// Go's `loginDevice`: the stable sign-in ID saved under the data directory.
fn login_device(dir: &Path) -> Option<()> {
    let path = dir.join("provider-device");
    if std::fs::read(&path).is_ok() {
        return Some(());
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
    std::fs::write(&path, id).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Some(())
}

/// Go's `?connection=` parameter, naming the connection a test runs on.
fn query_connection(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        // Go's query parser reads "+" as a space and percent-decodes the rest.
        (name == "connection").then(|| {
            percent_encoding::percent_decode_str(&value.replace('+', " "))
                .decode_utf8()
                .map(|value| value.into_owned())
                .unwrap_or_default()
        })
    })
}

/// Go's decode of the order list onto `[]string`: a top-level null reads as no
/// IDs, a null item as an empty one, and any second value is refused.
async fn decode_ids(body: Incoming) -> Result<Vec<String>, &'static str> {
    let (data, truncated) = read_body(body).await;
    let data = json_text(&data);
    let start = data
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        .ok_or(INVALID_JSON)?;
    let data = &data[start..];
    let (ids, end) = if data.starts_with(b"null") && !(truncated && data.len() == 4) {
        (Vec::new(), 4)
    } else {
        let mut items =
            serde_json::Deserializer::from_slice(data).into_iter::<Vec<serde_json::Value>>();
        let list = items
            .next()
            .ok_or(INVALID_JSON)?
            .map_err(|_| INVALID_JSON)?;
        let ids = list
            .into_iter()
            .map(|item| match item {
                serde_json::Value::String(id) => Ok(id),
                serde_json::Value::Null => Ok(String::new()),
                _ => Err(INVALID_JSON),
            })
            .collect::<Result<Vec<_>, _>>()?;
        (ids, items.byte_offset())
    };
    if truncated
        || data[end..]
            .iter()
            .any(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return Err(ONE_OBJECT);
    }
    Ok(ids)
}

/// Reads a body as one strict JSON object and hands each field to `set`, the
/// way Go's decoder refuses unknown fields and trailing text.
async fn decode_fields(
    body: Incoming,
    mut set: impl FnMut(&str, &RawValue) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let (fields, trailing) = object(body).await?;
    for (name, value) in fields.0 {
        set(&name, &value)?;
    }
    if trailing {
        return Err(ONE_OBJECT);
    }
    Ok(())
}

/// The bytes of a body, capped at Go's 1 MiB read limit, with the overflow
/// flagged the way `MaxBytesReader` makes the decoder fail.
async fn read_body(mut body: Incoming) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    while let Some(frame) = http_body_util::BodyExt::frame(&mut body).await {
        let Ok(frame) = frame else {
            return (data, true);
        };
        let Ok(chunk) = frame.into_data() else {
            continue;
        };
        let remaining = (1 << 20) - data.len();
        data.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if chunk.len() > remaining {
            return (data, true);
        }
    }
    (data, false)
}

/// Go's decode of an update onto the saved provider: present fields replace,
/// nulls keep scalars and clear lists and maps, lists merge into the elements
/// already stored, and unknown fields are refused.
async fn decode_into(body: Incoming, mut provider: Provider) -> Result<Provider, &'static str> {
    let (fields, trailing) = object(body).await?;
    let mut models = StructList::seeded(std::mem::take(&mut provider.models));
    let mut connections = StructList::seeded(std::mem::take(&mut provider.connections));
    for (name, value) in fields.0 {
        match name.as_str() {
            "id" => scalar(&mut provider.id, &value)?,
            "type" => scalar(&mut provider.kind, &value)?,
            "name" => scalar(&mut provider.name, &value)?,
            "baseurl" => scalar(&mut provider.base_url, &value)?,
            "sessionheader" => scalar(&mut provider.session_header, &value)?,
            "enabled" => scalar(&mut provider.enabled, &value)?,
            "order" => scalar(&mut provider.order, &value)?,
            "headers" => match field::<GoMap<String, String>>(&value)?.0 {
                Some(headers) => provider.headers.0.get_or_insert_default().extend(headers),
                None => provider.headers.0 = None,
            },
            "models" => models.merge(&value, |model, name, value| match name {
                "id" => scalar(&mut model.id, value),
                "enabled" => scalar(&mut model.enabled, value),
                "contextwindow" => scalar(&mut model.context_window, value),
                "tags" => field(value).map(|tags| model.tags = tags),
                "reasoning" => field(value).map(|levels| model.reasoning = levels),
                _ => Err(INVALID_JSON),
            })?,
            // Go validates the input shape, then supplies its own connections.
            "connections" => connections.merge(&value, |connection, name, value| match name {
                "id" => scalar(&mut connection.id, value),
                "name" => scalar(&mut connection.name, value),
                "enabled" => scalar(&mut connection.enabled, value),
                "status" => scalar(&mut connection.status, value),
                "keyhint" => scalar(&mut connection.key_hint, value),
                _ => Err(INVALID_JSON),
            })?,
            _ => return Err(INVALID_JSON),
        }
    }
    if trailing {
        return Err(ONE_OBJECT);
    }
    provider.models = models.finish();
    provider.connections = connections.finish();
    Ok(provider)
}
