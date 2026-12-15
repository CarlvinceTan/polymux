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

#[cfg(target_os = "linux")]
pub(super) mod discovery;
pub(crate) mod login;
pub(crate) mod migrate;
pub(crate) mod oauth;
mod oauth_page;
pub(crate) mod scope;

// Recorded from the same pinned PiG catalogue as the provider parity corpus.
pub(super) static CATALOGUE: LazyLock<Meta> = LazyLock::new(|| {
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
    if http.first_agent().is_some() {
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
    if let Err(reply) = write(http, occupied, |settings| persist(settings, &provider)) {
        return reply;
    }
    let projected = project(&http.settings, vec![provider]).await;
    json_reply(projected.and_then(|list| to_json(&list[0])))
}

fn write<T>(
    http: &Http,
    active: fn() -> Response<Body>,
    save: impl FnOnce(&Settings) -> Result<T, Response<Body>>,
) -> Result<T, Response<Body>> {
    tokio::task::block_in_place(|| {
        let settings = &http.settings;
        // First-bot publication reads providers under the same write lock.
        let _write = settings.writes.lock().unwrap();
        if http.first_agent().is_some() {
            return Err(active());
        }
        let closing = http.admission.borrow();
        if *closing {
            return Err(fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "closing",
                "The server is restarting. Try again shortly.",
            ));
        }
        save(settings)
    })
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

#[cfg(target_os = "linux")]
pub(super) struct KeyPath {
    provider: String,
    connection: String,
}

#[cfg(target_os = "linux")]
impl KeyPath {
    pub(super) fn parse(path: &str) -> Option<Self> {
        let mut segments = path.strip_prefix('/')?.split('/');
        let mut next = || {
            let segment = segments.next().filter(|segment| !segment.is_empty())?;
            percent_encoding::percent_decode_str(segment)
                .decode_utf8()
                .ok()
        };
        if next()? != "providers" {
            return None;
        }
        let provider = next()?.into_owned();
        if next()? != "connections" {
            return None;
        }
        let connection = next()?.into_owned();
        (next()? == "key" && segments.next().is_none()).then_some(Self {
            provider,
            connection,
        })
    }

    pub(super) async fn reply(self, http: &Http, request: Request<Incoming>) -> Response<Body> {
        let mut reply = self.rotate(http, request).await;
        no_store(&mut reply);
        reply
    }

    async fn rotate(self, http: &Http, request: Request<Incoming>) -> Response<Body> {
        if let Some(denied) = native_denial(&request) {
            return denied;
        }
        if http.first_agent().is_some() {
            return key_occupied();
        }
        // Go looks up the provider before decoding the body.
        if !http
            .settings
            .store
            .providers()
            .iter()
            .any(|p| p.id == self.provider)
        {
            return unknown_provider();
        }
        let key = match decode_key(request.into_body()).await {
            Ok(key) => key,
            Err(message) => return fail(StatusCode::BAD_REQUEST, "invalid_request", message),
        };
        match write(http, key_occupied, |settings| {
            self.save(settings, key.trim())
        }) {
            Ok(body) => json_reply(body),
            Err(reply) => reply,
        }
    }

    fn owner<'a>(&self, list: &'a [Provider]) -> Result<&'a Provider, Response<Body>> {
        let mut matches = list.iter().filter(|p| p.id == self.provider);
        let provider = matches.next().ok_or_else(unknown_provider)?;
        let connections = provider.connections.0.as_deref().unwrap_or_default();
        let owners = connections
            .iter()
            .filter(|c| c.id == self.connection)
            .count();
        if owners == 0 {
            return Err(fail(
                StatusCode::NOT_FOUND,
                "unknown_connection",
                "Connection not found.",
            ));
        }
        let manifest = format!("{}#auth", self.connection);
        let shared = |id: &str| {
            id == self.connection
                || id == manifest
                || id
                    .strip_prefix(&manifest)
                    .is_some_and(|suffix| suffix.starts_with('.'))
        };
        // Include disabled and implicit legacy connections: each can own this secret.
        if owners > 1
            || matches.next().is_some()
            || list
                .iter()
                .filter(|other| other.id != self.provider)
                .any(|other| match other.connections.0.as_deref() {
                    Some(connections) if !connections.is_empty() => {
                        connections.iter().any(|c| shared(&c.id))
                    }
                    _ => shared(&other.id),
                })
        {
            return Err(fail(
                StatusCode::CONFLICT,
                "connection_conflict",
                "This connection does not own a unique credential.",
            ));
        }
        if provider.kind != "custom"
            || !matches!(connections, [connection] if connection.id == provider.id)
            || self.connection.ends_with("#auth")
            || self.connection.contains("#auth.")
        {
            return Err(fail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_connection",
                "Use a custom provider with one connection that matches its provider ID.",
            ));
        }
        Ok(provider)
    }

    fn save(&self, settings: &Settings, key: &str) -> Result<Option<String>, Response<Body>> {
        let list = settings.store.providers();
        let provider = self.owner(&list)?;
        if key.is_empty() {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "invalid_key",
                "Enter an API key.",
            ));
        }
        // The first-bot runtime consumes only a simple raw key.
        if key.len() > polymux_providers::CHUNK || !key.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "invalid_key",
                "Enter a supported API key.",
            ));
        }
        let keys = Keychain::new(settings.key_dir.clone());
        let manifest = format!("{}#auth", self.connection);
        check_key_files(&keys, &self.connection, &manifest).map_err(|_| key_store())?;
        store_file_key(settings, &keys, &self.connection, key, |dir| {
            std::fs::File::open(dir)?.sync_all()
        })
        .map_err(|_| key_store())?;
        let list = describe(keys, std::slice::from_ref(provider));
        Ok(to_json(&list[0]))
    }
}

#[cfg(target_os = "linux")]
fn check_key_files(keys: &Keychain, id: &str, manifest: &str) -> Result<(), ()> {
    use std::{fs, io, os::unix::fs::MetadataExt};

    // Refuse linked paths and structured credentials in this disposable file store.
    let owner = unsafe { libc::geteuid() };
    let check = |path: &std::path::Path, safe: fn(&fs::Metadata) -> bool| match fs::symlink_metadata(
        path,
    ) {
        Ok(info) if info.uid() == owner && info.mode() & 0o077 == 0 && safe(&info) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(()),
    };
    check(keys.dir(), fs::Metadata::is_dir)?;
    check(&keys.file(id), |info| info.is_file() && info.nlink() == 1)?;
    check(&keys.file(manifest), |_| false)
}

#[cfg(target_os = "linux")]
fn store_file_key(
    settings: &Settings,
    keys: &Keychain,
    id: &str,
    key: &str,
    sync: impl FnOnce(&std::path::Path) -> std::io::Result<()>,
) -> Result<(), ()> {
    use ring::rand::{SecureRandom, SystemRandom};
    use std::{fs, os::unix::fs::DirBuilderExt};

    let mut nonce = [0; 8];
    SystemRandom::new().fill(&mut nonce).map_err(|_| ())?;
    let staging = keys
        .dir()
        .join(format!(".rotate-{:016x}", u64::from_ne_bytes(nonce)));
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(keys.dir())
        .map_err(|_| ())?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&staging)
        .map_err(|_| ())?;
    // Stage with the shared credential codec, then publish the complete key in one rename.
    let staged = Keychain::new(&staging);
    let file = staged.file(id);
    let result = (|| {
        Credentials::new(staged)
            .store_key(id, key)
            .map_err(|_| ())?;
        fs::File::open(&file)
            .and_then(|file| file.sync_all())
            .map_err(|_| ())?;
        fs::rename(&file, keys.file(id)).map_err(|_| ())?;
        // The replacement is already visible even if its directory sync fails.
        settings.providers_changed();
        sync(keys.dir()).map_err(|_| ())
    })();
    let _ = fs::remove_file(file);
    let _ = fs::remove_dir(staging);
    result
}

#[cfg(all(test, target_os = "linux"))]
mod key_tests {
    use super::{Keychain, Settings, store_file_key};
    use ring::rand::{SecureRandom, SystemRandom};
    use std::{fs, io};

    #[test]
    fn key_epoch_advances_even_if_sync_after_rename_fails() {
        let mut nonce = [0; 8];
        SystemRandom::new().fill(&mut nonce).unwrap();
        let dir =
            std::env::temp_dir().join(format!("polymux-key-test-{}", u64::from_ne_bytes(nonce)));
        fs::create_dir(&dir).unwrap();
        struct Temp(std::path::PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let dir = Temp(dir);
        let settings = Settings::open(&dir.0, dir.0.join("provider-keys")).unwrap();
        let keys = Keychain::new(&settings.key_dir);
        let epoch = settings.providers_epoch();
        let result = store_file_key(&settings, &keys, "fixture", "synthetic-key", |_| {
            Err(io::Error::other("injected parent directory sync failure"))
        });
        assert!(result.is_err());
        assert_eq!(keys.get_scoped("fixture").unwrap(), b"synthetic-key");
        assert_ne!(settings.providers_epoch(), epoch);
    }
}

#[cfg(target_os = "linux")]
async fn decode_key(body: Incoming) -> Result<String, &'static str> {
    let (fields, trailing) = object(body).await?;
    let mut key = String::new();
    for (name, value) in fields.0 {
        if name != "key" {
            return Err(INVALID_JSON);
        }
        scalar(&mut key, &value)?;
    }
    if trailing {
        return Err(ONE_OBJECT);
    }
    Ok(key)
}

#[cfg(target_os = "linux")]
fn unknown_provider() -> Response<Body> {
    fail(
        StatusCode::NOT_FOUND,
        "unknown_provider",
        "Provider not found.",
    )
}

#[cfg(target_os = "linux")]
fn key_store() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "key_store",
        "Could not store API key. Retry.",
    )
}

#[cfg(target_os = "linux")]
fn key_occupied() -> Response<Body> {
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "provider_runtime_active",
        "Rust serve can only set provider keys before its first bot is created.",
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

pub(crate) fn native_denial(request: &Request<Incoming>) -> Option<Response<Body>> {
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
    tokio::task::spawn_blocking(move || describe(keys, &list))
        .await
        .ok()
}

fn describe(keys: Keychain, list: &[Provider]) -> Vec<Provider> {
    let mut list = with_levels(&CATALOGUE, list);
    let mut credentials = Credentials::new(Scoped(keys));
    for provider in &mut list {
        // Go encodes these required arrays as [] even when settings omit them.
        for model in provider.models.0.get_or_insert_default() {
            model.tags.0.get_or_insert_default();
        }
        for connection in provider.connections.0.get_or_insert_default() {
            (connection.status, connection.key_hint) = credentials.describe(&connection.id);
        }
    }
    list
}

#[cfg(test)]
#[test]
fn provider_replies_always_include_required_arrays() {
    let providers: Vec<Provider> = serde_json::from_str(
        r#"[{"id":"north","models":[{"id":"alpha"},{"id":"beta","tags":null},
            {"id":"gamma","tags":["text","vision"]}]},{"id":"south"}]"#,
    )
    .unwrap();
    let views = describe(Keychain::new(std::env::temp_dir()), &providers);
    let reply = serde_json::to_value(views).unwrap();
    assert_eq!(reply[0]["models"][0]["tags"], serde_json::json!([]));
    assert_eq!(reply[0]["models"][1]["tags"], serde_json::json!([]));
    assert_eq!(
        reply[0]["models"][2]["tags"],
        serde_json::json!(["text", "vision"])
    );
    assert_eq!(reply[1]["models"], serde_json::json!([]));
    assert_eq!(reply[1]["connections"], serde_json::json!([]));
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
