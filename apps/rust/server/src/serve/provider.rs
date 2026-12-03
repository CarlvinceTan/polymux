use super::{
    Http,
    settings::{INVALID_JSON, ONE_OBJECT, Settings, StructList, field, object},
};
use crate::{Body, fail, full, response};
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    Request, Response, StatusCode,
    body::{Frame, Incoming},
    header,
};
use polymux_providers::{Credentials, Keychain, Meta, SecretStore, options, with_levels};
use polymux_settings::{GoList, GoMap, Provider, ProviderConnection, ProviderModel, to_json};
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use std::sync::LazyLock;

// Recorded from the same pinned PiG catalogue as the provider parity corpus.
static CATALOGUE: LazyLock<Meta> = LazyLock::new(|| {
    Meta::load(include_str!("../../../providers/tests/meta.json"))
        .expect("invalid embedded provider catalogue")
});

pub(super) enum Read {
    Providers,
    Options,
}

impl Read {
    pub(super) fn parse(path: &str) -> Option<Self> {
        let mut segments = path.strip_prefix('/')?.split('/');
        let decoded = |segment| percent_encoding::percent_decode_str(segment);
        if !decoded(segments.next()?).eq(b"providers".iter().copied()) {
            return None;
        }
        match segments.next() {
            None => Some(Self::Providers),
            Some(segment)
                if decoded(segment).eq(b"options".iter().copied()) && segments.next().is_none() =>
            {
                Some(Self::Options)
            }
            _ => None,
        }
    }

    pub(super) async fn reply(
        self,
        settings: &Settings,
        request: &Request<Incoming>,
    ) -> Response<Body> {
        if let Some(mut denied) = native_denial(request) {
            if matches!(self, Self::Providers) {
                no_store(&mut denied);
            }
            return denied;
        }

        let body = match self {
            Self::Options => to_json(&options(&CATALOGUE)),
            Self::Providers => {
                let list = settings.store.providers();
                project(settings, list)
                    .await
                    .and_then(|list| to_json(&list))
            }
        };
        let mut reply = json_reply(body);
        no_store(&mut reply);
        reply
    }
}

pub(super) async fn create(http: &Http, request: Request<Incoming>) -> Response<Body> {
    let mut reply = create_reply(http, request).await;
    no_store(&mut reply);
    reply
}

async fn create_reply(http: &Http, request: Request<Incoming>) -> Response<Body> {
    if let Some(denied) = native_denial(&request) {
        return denied;
    }
    let first = http
        .first
        .as_ref()
        .expect("provider creation requires first-bot mode");
    if first.agent().is_some() {
        return occupied();
    }
    let mut provider = match decode(request.into_body()).await {
        Ok(provider) => provider,
        Err(message) => return fail(StatusCode::BAD_REQUEST, "invalid_request", message),
    };
    if !valid_url(&provider.base_url) {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_provider",
            "Enter an HTTP or HTTPS provider URL without credentials.",
        );
    }
    if provider.kind != "custom"
        || provider.name.trim().is_empty()
        || provider.id.is_empty()
        || provider.id.contains(['/', '\\', '"', '\r', '\n', '~'])
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_provider",
            "Enter a provider ID, name and supported type.",
        );
    }
    provider.connections = GoList(Some(vec![ProviderConnection {
        id: provider.id.clone(),
        enabled: true,
        ..ProviderConnection::default()
    }]));
    let settings = &http.settings;
    let result = tokio::task::block_in_place(|| {
        // First-bot publication reads providers under the same write lock.
        let _write = settings.writes.lock().unwrap();
        if first.agent().is_some() {
            return Err(occupied());
        }
        let closing = http.admission.borrow();
        if *closing {
            return Err(fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "closing",
                "The server is restarting. Try again shortly.",
            ));
        }
        persist(settings, &provider)
    });
    if let Err(reply) = result {
        return reply;
    }
    let projected = project(settings, vec![provider]).await;
    json_reply(projected.and_then(|list| to_json(&list[0])))
}

fn persist(settings: &Settings, provider: &Provider) -> Result<(), Response<Body>> {
    let mut list = settings.store.providers();
    if list.iter().any(|stored| stored.id == provider.id) {
        return Err(fail(
            StatusCode::CONFLICT,
            "provider_exists",
            "This provider already exists.",
        ));
    }
    list.push(provider.clone());
    for (order, item) in list.iter_mut().enumerate() {
        item.order = order as i64;
    }
    // Go echoes the submitted order, but assigns list positions to persisted entries.
    settings.save_providers(&list).map_err(|_| {
        fail(
            StatusCode::BAD_REQUEST,
            "provider_save",
            "Could not save provider: use unique IDs and keep credentials out of headers.",
        )
    })
}

fn occupied() -> Response<Body> {
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "provider_runtime_active",
        "Rust serve can only add providers before its first bot is created.",
    )
}

fn valid_url(input: &str) -> bool {
    let Some((scheme, rest)) = input.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && !authority.is_empty()
        && !authority.contains(['@', '\\'])
        && !authority.contains(' ')
        && !input.bytes().any(|byte| byte.is_ascii_control())
        && {
            let (path_query, fragment) = rest.split_once('#').unwrap_or((rest, ""));
            let path = path_query.split('?').next().unwrap_or_default();
            [path, fragment].into_iter().all(|part| {
                part.split('%').skip(1).all(|escape| {
                    escape
                        .as_bytes()
                        .get(..2)
                        .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
                })
            })
        }
        && url::Url::parse(input).is_ok_and(|url| url.has_host())
}

async fn decode(body: Incoming) -> Result<Provider, &'static str> {
    let (fields, trailing) = object(body).await?;
    let mut p = Provider::default();
    let mut models = StructList::<ProviderModel>::default();
    let mut connections = StructList::<ProviderConnection>::default();
    for (name, value) in fields.0 {
        match name.as_str() {
            "id" => scalar(&mut p.id, &value)?,
            "type" => scalar(&mut p.kind, &value)?,
            "name" => scalar(&mut p.name, &value)?,
            "baseurl" => scalar(&mut p.base_url, &value)?,
            "sessionheader" => scalar(&mut p.session_header, &value)?,
            "enabled" => scalar(&mut p.enabled, &value)?,
            "order" => scalar(&mut p.order, &value)?,
            "headers" => match field::<GoMap<String, String>>(&value)?.0 {
                Some(headers) => p.headers.0.get_or_insert_default().extend(headers),
                None => p.headers.0 = None,
            },
            "models" => models.merge(&value, |model, name, value| match name {
                "id" => scalar(&mut model.id, value),
                "enabled" => scalar(&mut model.enabled, value),
                "contextwindow" => scalar(&mut model.context_window, value),
                "tags" => field(value).map(|tags| model.tags = tags),
                "reasoning" => field(value).map(|levels| model.reasoning = levels),
                _ => Err(INVALID_JSON),
            })?,
            // Go validates the input shape, then supplies its own connection.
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
    p.models = models.finish();
    Ok(p)
}

fn scalar<T: DeserializeOwned>(out: &mut T, value: &RawValue) -> Result<(), &'static str> {
    if let Some(value) = field(value)? {
        *out = value;
    }
    Ok(())
}

fn native_denial(request: &Request<Incoming>) -> Option<Response<Body>> {
    ["origin", "sec-fetch-site"]
        .into_iter()
        .any(|name| {
            request
                .headers()
                .get(name)
                .is_some_and(|value| !value.is_empty())
        })
        .then(|| {
            fail(
                StatusCode::FORBIDDEN,
                "native_only",
                "Use the Polymux app to manage settings and speech.",
            )
        })
}

async fn project(settings: &Settings, list: Vec<Provider>) -> Option<Vec<Provider>> {
    let keys = Keychain::new(settings.key_dir.clone());
    tokio::task::spawn_blocking(move || {
        let mut list = with_levels(&CATALOGUE, &list);
        let mut credentials = Credentials::new(Scoped(keys));
        for provider in &mut list {
            for connection in provider.connections.0.iter_mut().flatten() {
                (connection.status, connection.key_hint) = credentials.describe(&connection.id);
            }
        }
        list
    })
    .await
    .ok()
}

fn json_reply(body: Option<String>) -> Response<Body> {
    match body {
        Some(mut body) => {
            body.push('\n');
            // Go's HTTP server only infers Content-Length up to its 2 KiB buffer.
            let body = if body.len() > 2048 {
                StreamBody::new(async_stream::stream! {
                    yield Ok(Frame::data(body.into()));
                })
                .boxed_unsync()
            } else {
                full(body)
            };
            response(StatusCode::OK, "application/json", body)
        }
        None => fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server",
            "The server could not complete this request.",
        ),
    }
}

fn no_store(reply: &mut Response<Body>) {
    reply.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
}

// The normal credential store may migrate legacy Keychain items during a read.
struct Scoped(Keychain);

impl SecretStore for Scoped {
    fn get(&mut self, id: &str) -> Result<Vec<u8>, String> {
        self.0.get_scoped(id)
    }

    fn set(&mut self, _: &str, _: &[u8]) -> Result<(), String> {
        Err("provider credentials are read-only".into())
    }

    fn delete(&mut self, _: &str) -> Result<(), String> {
        Err("provider credentials are read-only".into())
    }
}
