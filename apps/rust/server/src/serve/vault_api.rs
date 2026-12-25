// Go's vaultRoutes: management of the KeePass vault, import, private cards and
// device fill. Browser use is not ported.
use super::{Http, attachment::upload::multipart::Form, body, provider::native_denial};
use crate::{Body, fail, full, read, response};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::header::{CACHE_CONTROL, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use percent_encoding::percent_decode_str;
use polymux_settings::to_json;
use polymux_store::Fill;
use polymux_store::VaultCard;
use polymux_vault::{
    Code, Error, FileKeys, IMPORT_LIMIT, ImportError, Imported, Item, KDBX_LIMIT, KEY_FILE_LIMIT,
    Keys, MacKeys, Store, SyncError,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

pub(super) fn open(data: &Path, key_root: &Path) -> Mutex<Store> {
    let protection = if cfg!(target_os = "macos") {
        "keychain"
    } else {
        "owner-only file"
    };
    let dir = key_root.join("vault");
    // Tests set a folder here so they never touch the login Keychain.
    let keys: Box<dyn Keys> = match std::env::var_os("POLYMUX_VAULT_TEST_KEYS") {
        Some(dir) => Box::new(FileKeys {
            dir: dir.into(),
            protection,
        }),
        None if cfg!(target_os = "macos") && !polymux_vault::file_backend() => Box::new(MacKeys {
            dir,
            keychain: None,
        }),
        None if cfg!(windows) && !polymux_vault::file_backend() => {
            Box::new(polymux_vault::WinKeys { dir })
        }
        None => {
            polymux_providers::keychain::warn_file_store();
            Box::new(FileKeys { dir, protection })
        }
    };
    Mutex::new(Store::new(data.join("vault"), keys))
}

pub(super) enum Route {
    Status,
    List,
    Get(String),
    Put(String),
    Delete(String),
    Browser,
    SetBrowser,
    Sync,
    SetSync,
    Fill(String),
    Import,
    CardSave(String),
    CardImport(String),
}

pub(super) fn parse(method: &Method, path: &str) -> Option<Route> {
    let parts: Vec<_> = path.split('/').collect();
    let decoded = |value: &str| {
        (!value.is_empty()).then(|| percent_decode_str(value).decode_utf8_lossy().into_owned())
    };
    let read = matches!(*method, Method::GET | Method::HEAD);
    Some(match parts.as_slice() {
        ["", "vault"] if read => Route::Status,
        ["", "vault", "items"] if read => Route::List,
        ["", "vault", "items", id] if read => Route::Get(decoded(id)?),
        ["", "vault", "items", id] if method == Method::PUT => Route::Put(decoded(id)?),
        ["", "vault", "items", id] if method == Method::DELETE => Route::Delete(decoded(id)?),
        ["", "vault", "items", id, "fill"] if method == Method::POST => Route::Fill(decoded(id)?),
        ["", "vault", "browser"] if read => Route::Browser,
        ["", "vault", "browser"] if method == Method::PUT => Route::SetBrowser,
        ["", "vault", "sync"] if read => Route::Sync,
        ["", "vault", "sync"] if method == Method::PUT => Route::SetSync,
        ["", "vault", "import"] if method == Method::POST => Route::Import,
        ["", "vault", "cards", id, "save"] if method == Method::POST => {
            Route::CardSave(decoded(id)?)
        }
        ["", "vault", "cards", id, "import"] if method == Method::POST => {
            Route::CardImport(decoded(id)?)
        }
        _ => return None,
    })
}

const LIMIT: usize = 128 << 10;

// contract.VaultItem.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WireItem {
    id: Option<String>,
    kind: Option<String>,
    title: Option<String>,
    url: Option<String>,
    fields: Option<BTreeMap<String, Option<String>>>,
    codes: Option<Vec<Option<WireCode>>>,
    revision: Option<i64>,
    removed: Option<Vec<Option<String>>>,
    origins: Option<Vec<Option<String>>>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WireCode {
    id: Option<String>,
    value: Option<String>,
    used: Option<bool>,
}

impl WireItem {
    fn split(self) -> (Item, Vec<String>) {
        let removed = self.removed.unwrap_or_default();
        let item = Item {
            id: self.id.unwrap_or_default(),
            kind: self.kind.unwrap_or_default(),
            title: self.title.unwrap_or_default(),
            url: self.url.unwrap_or_default(),
            fields: self.fields.map(|fields| {
                fields
                    .into_iter()
                    .map(|(key, value)| (key, value.unwrap_or_default()))
                    .collect()
            }),
            codes: self.codes.map(|codes| {
                codes
                    .into_iter()
                    .map(|code| {
                        let code = code.unwrap_or_default();
                        Code {
                            id: code.id.unwrap_or_default(),
                            value: code.value.unwrap_or_default(),
                            used: code.used.unwrap_or_default(),
                        }
                    })
                    .collect()
            }),
            revision: self.revision.unwrap_or_default(),
            origins: self
                .origins
                .map(|list| list.into_iter().map(Option::unwrap_or_default).collect()),
        };
        (item, removed.into_iter().flatten().collect())
    }
}

// wireItem: which fields hold values, never the values.
#[derive(Serialize)]
struct Hidden {
    id: String,
    kind: String,
    title: String,
    url: String,
    fields: BTreeMap<String, &'static str>,
    codes: Vec<HiddenCode>,
    revision: i64,
    removed: [&'static str; 0],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    origins: Vec<String>,
}

#[derive(Serialize)]
struct HiddenCode {
    id: String,
    value: &'static str,
    used: bool,
}

fn hidden(item: Item) -> Hidden {
    Hidden {
        fields: item
            .fields
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(key, _)| (key, ""))
            .collect(),
        codes: item
            .codes
            .unwrap_or_default()
            .into_iter()
            .map(|code| HiddenCode {
                id: code.id,
                value: "",
                used: code.used,
            })
            .collect(),
        id: item.id,
        kind: item.kind,
        title: item.title,
        url: item.url,
        revision: item.revision,
        removed: [],
        origins: item.origins.unwrap_or_default(),
    }
}

fn json(value: &impl Serialize) -> Response<Body> {
    match to_json(value) {
        Some(body) => read::json_reply(body),
        None => failed(Error::Io),
    }
}

fn failed(err: Error) -> Response<Body> {
    let (status, code, message) = match err {
        Error::Conflict => (
            StatusCode::CONFLICT,
            "vault_conflict",
            "This entry changed. Reopen it before saving.",
        ),
        Error::Missing => (
            StatusCode::NOT_FOUND,
            "vault_missing",
            "This entry is no longer available.",
        ),
        Error::Invalid => (
            StatusCode::BAD_REQUEST,
            "vault_invalid",
            "Check the entry details.",
        ),
        Error::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "vault_unavailable",
            "The vault is unavailable. Check the server’s secure key storage.",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "vault_failed",
            "Couldn’t complete this vault action.",
        ),
    };
    fail(status, code, message)
}

// Key derivation takes real time, so it runs off the async reactor.
fn with<T>(http: &Http, run: impl FnOnce(&mut Store) -> T) -> T {
    tokio::task::block_in_place(|| run(&mut http.vault.lock().unwrap()))
}

pub(super) async fn reply(
    http: &Http,
    device: &str,
    route: Route,
    request: Request<Incoming>,
) -> Response<Body> {
    let mut reply = handle(http, device, route, request).await;
    reply
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    reply
}

async fn handle(
    http: &Http,
    device: &str,
    route: Route,
    request: Request<Incoming>,
) -> Response<Body> {
    if let Some(denial) = native_denial(&request) {
        return denial;
    }
    match route {
        Route::Status => json(&with(http, Store::status)),
        Route::List => with(http, Store::list).map_or_else(failed, |items| json(&items)),
        Route::Get(id) => {
            with(http, |vault| vault.get(&id)).map_or_else(failed, |item| json(&hidden(item)))
        }
        Route::Put(id) => {
            let input = match body::object_limited::<WireItem>(request, LIMIT).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            let (item, removed) = input.split();
            if item.id != id {
                return failed(Error::Invalid);
            }
            with(http, |vault| vault.edit(item, &removed))
                .map_or_else(failed, |item| json(&hidden(item)))
        }
        Route::Delete(id) => {
            let revision = request
                .uri()
                .query()
                .and_then(|query| {
                    form_urlencoded::parse(query.as_bytes()).find(|(key, _)| key == "revision")
                })
                .and_then(|(_, value)| value.parse::<i64>().ok())
                .filter(|revision| *revision >= 1);
            let Some(revision) = revision else {
                return failed(Error::Invalid);
            };
            match with(http, |vault| vault.delete(&id, revision)) {
                Ok(()) => response(StatusCode::NO_CONTENT, "", full("")),
                Err(err) => failed(err),
            }
        }
        Route::Browser => {
            with(http, Store::browser).map_or_else(failed, |endpoint| json(&Browser { endpoint }))
        }
        Route::SetBrowser => {
            let input = match body::object_limited::<BrowserInput>(request, LIMIT).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            let endpoint = input.endpoint.unwrap_or_default();
            if with(http, |vault| vault.set_browser(&endpoint)).is_err() {
                return fail(
                    StatusCode::BAD_REQUEST,
                    "vault_browser",
                    "Enter a loopback Chromium debugging address with a port.",
                );
            }
            json(&Browser { endpoint })
        }
        Route::Sync => with(http, Store::sync).map_or_else(failed, |status| json(&status)),
        Route::SetSync => {
            let input = match body::object_limited::<SyncInput>(request, LIMIT).await {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            let location = input.location.unwrap_or_default();
            let password = input.password.unwrap_or_default();
            match with(http, |vault| vault.set_sync(&location, &password)) {
                Ok(status) => json(&status),
                Err(SyncError::Password) => fail(
                    StatusCode::BAD_REQUEST,
                    "vault_sync_password",
                    "That password doesn’t open the vault file there.",
                ),
                Err(SyncError::Weak) => fail(
                    StatusCode::BAD_REQUEST,
                    "vault_sync_password",
                    "Choose a password of at least 8 characters for the synced vault.",
                ),
                Err(SyncError::Location) => fail(
                    StatusCode::BAD_REQUEST,
                    "vault_sync_location",
                    "Enter the full path of a folder or a .kdbx file.",
                ),
                Err(SyncError::Unavailable) => fail(
                    StatusCode::CONFLICT,
                    "vault_sync_unavailable",
                    "Couldn’t reach that folder. Check that it exists on the server.",
                ),
                Err(SyncError::Vault(err)) => failed(err),
            }
        }
        Route::Fill(id) => fill(http, device, &id, request).await,
        Route::Import => match items(request, &VaultCard::default()).await {
            Ok(items) => with(http, |vault| vault.import(items, || Ok(())))
                .map_or_else(failed, |result| json(&result)),
            Err(err) => import_failed(err),
        },
        Route::CardSave(id) => save_card(http, &id, request).await,
        Route::CardImport(id) => import_card(http, &id, request).await,
    }
}

fn card(http: &Http, id: &str, action: &str) -> Result<(String, VaultCard), Response<Body>> {
    http.state
        .lock()
        .unwrap()
        .vault_card(id)
        .and_then(|card| {
            let reference = card.parts?.into_iter().next()?.vault?;
            (reference.action == action).then_some((card.id, reference))
        })
        .ok_or_else(|| {
            fail(
                StatusCode::CONFLICT,
                "vault_card",
                "This private card is unavailable.",
            )
        })
}

fn finish<'a>(http: &'a Http, id: &'a str) -> impl FnOnce() -> Result<(), Error> + 'a {
    move || {
        http.state
            .lock()
            .unwrap()
            .finish_vault(id)
            .map_err(|_| Error::Io)
    }
}

async fn save_card(http: &Http, id: &str, request: Request<Incoming>) -> Response<Body> {
    let (card_id, reference) = match card(http, id, "edit") {
        Ok(found) => found,
        Err(reply) => return reply,
    };
    let input = match body::object_limited::<WireItem>(request, LIMIT).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let (item, removed) = input.split();
    if item.id != reference.item_id || item.kind != reference.kind {
        return failed(Error::Invalid);
    }
    if reference.status == "done" {
        return with(http, |vault| vault.get(&reference.item_id))
            .map_or_else(failed, |item| json(&hidden(item)));
    }
    with(http, |vault| {
        vault.edit_with(item, &removed, finish(http, &card_id))
    })
    .map_or_else(failed, |item| json(&hidden(item)))
}

async fn import_card(http: &Http, id: &str, request: Request<Incoming>) -> Response<Body> {
    let (card_id, reference) = match card(http, id, "import") {
        Ok(found) => found,
        Err(reply) => return reply,
    };
    if reference.status == "done" {
        return json(&Imported::default());
    }
    match items(request, &reference).await {
        Ok(items) => with(http, |vault| vault.import(items, finish(http, &card_id)))
            .map_or_else(failed, |result| json(&result)),
        Err(err) => import_failed(err),
    }
}

fn import_failed(err: ImportError) -> Response<Body> {
    let message = err.message();
    response(
        StatusCode::BAD_REQUEST,
        "application/json",
        full(format!(
            "{}\n",
            to_json(&serde_json::json!({"code": "vault_import", "message": message}))
                .unwrap_or_default()
        )),
    )
}

#[derive(Default)]
struct Files {
    file: Vec<u8>,
    key: Vec<u8>,
    password: String,
}

async fn upload(request: Request<Incoming>) -> Result<Files, ImportError> {
    let bad = |_| ImportError::Form;
    let mut form = Form::new(request).await.map_err(bad)?;
    let mut files = Files::default();
    let mut seen = Vec::new();
    while let Some(part) = form.next().await.map_err(bad)? {
        if seen.contains(&part.name) {
            return Err(ImportError::Form);
        }
        let limit = match part.name.as_str() {
            "file" => KDBX_LIMIT,
            "keyfile" => KEY_FILE_LIMIT,
            "password" => 1024,
            _ => return Err(ImportError::Form),
        };
        let mut data = Vec::new();
        while let Some(bytes) = form.chunk().await.map_err(bad)? {
            if data.len() + bytes.len() > limit {
                return Err(ImportError::Form);
            }
            data.extend_from_slice(&bytes);
        }
        match part.name.as_str() {
            "file" => files.file = data,
            "keyfile" => files.key = data,
            _ => files.password = String::from_utf8_lossy(&data).into_owned(),
        }
        seen.push(part.name);
    }
    Ok(files)
}

// Only a regular file of bounded size, never blocking on a pipe.
fn read_regular(file: &str, limit: usize) -> Result<Vec<u8>, ImportError> {
    use std::io::Read;
    let file = crate::sys::open(
        std::fs::OpenOptions::new().read(true),
        std::path::Path::new(file),
        crate::sys::O_NONBLOCK,
    )
    .map_err(|_| ImportError::Form)?;
    let mut data = Vec::new();
    let regular = file
        .metadata()
        .is_ok_and(|info| info.is_file() && info.len() <= limit as u64);
    if !regular || file.take(limit as u64 + 1).read_to_end(&mut data).is_err() || data.len() > limit
    {
        return Err(ImportError::Form);
    }
    Ok(data)
}

// Go's importItems: a multipart upload is a KDBX file, anything else CSV or JSON.
async fn items(
    request: Request<Incoming>,
    reference: &VaultCard,
) -> Result<Vec<Item>, ImportError> {
    let multipart = request
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"multipart/form-data"));
    if !multipart {
        let data = Limited::new(request.into_body(), IMPORT_LIMIT + 1)
            .collect()
            .await
            .map_err(|_| ImportError::Content)?
            .to_bytes();
        if data.len() > IMPORT_LIMIT {
            return Err(ImportError::Content);
        }
        if polymux_vault::is_kdbx(&data) {
            return Err(ImportError::Kdbx);
        }
        return tokio::task::block_in_place(|| polymux_vault::parse_import(&data));
    }
    let mut files = upload(request).await?;
    if files.file.is_empty()
        && let Some(path) = reference.path.as_deref().filter(|path| !path.is_empty())
    {
        files.file = read_regular(path, KDBX_LIMIT)?;
    }
    if files.file.is_empty() {
        return Err(ImportError::Form);
    }
    if files.key.is_empty()
        && let Some(path) = reference
            .key_path
            .as_deref()
            .filter(|path| !path.is_empty())
    {
        files.key = read_regular(path, KEY_FILE_LIMIT)?;
    }
    tokio::task::block_in_place(|| {
        polymux_vault::parse_kdbx(&files.file, &files.password, &files.key)
    })
}

#[derive(Serialize)]
struct Browser {
    endpoint: String,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct BrowserInput {
    endpoint: Option<String>,
}

// contract.VaultSyncChange.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SyncInput {
    location: Option<String>,
    password: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FillInput {
    origin: Option<String>,
    fields: Option<Vec<Option<String>>>,
}

async fn fill(http: &Http, device: &str, id: &str, request: Request<Incoming>) -> Response<Body> {
    if !http.pairing {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "pair_unavailable",
            "Device pairing is unavailable.",
        );
    }
    let input = match body::object_limited::<FillInput>(request, LIMIT).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let fields: Vec<String> = input
        .fields
        .unwrap_or_default()
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect();
    let valid = !fields.is_empty()
        && fields.len() <= 3
        && fields.iter().enumerate().all(|(n, field)| {
            ["username", "password", "code"].contains(&field.as_str())
                && !fields[..n].contains(field)
        });
    let origin = polymux_vault::strict_origin(&input.origin.unwrap_or_default());
    let (Ok(origin), true) = (origin, valid) else {
        return fail(
            StatusCode::BAD_REQUEST,
            "vault_fill_invalid",
            "Send an HTTPS origin and fields from username, password and code.",
        );
    };
    let audit = |outcome: &str| {
        eprintln!(
            "level=INFO msg=\"vault fill\" device={device:?} item={id:?} origin={origin:?} fields={fields:?} outcome={outcome}"
        );
    };
    let locked = |status| {
        audit("locked");
        fail(
            status,
            "vault_fill_locked",
            "Vault fill is locked for this device after too many requests. The server owner must turn it on again.",
        )
    };
    let begun = http
        .auth
        .devices(|store| store.begin_fill(device, id, &origin, &fields));
    let row = match begun {
        Ok(Fill::Begun(row)) => row,
        Ok(Fill::Locked(true)) => return locked(StatusCode::TOO_MANY_REQUESTS),
        Ok(Fill::Locked(false)) => return locked(StatusCode::FORBIDDEN),
        Ok(Fill::Denied) => {
            return fail(
                StatusCode::FORBIDDEN,
                "vault_fill_grant",
                "The server owner hasn’t allowed this device to fill from the vault.",
            );
        }
        Err(_) => return failed(Error::Io),
    };
    let values = with(http, |vault| vault.release(id, &origin, &fields));
    let released = values.is_ok();
    // Nothing leaves unless its release is on record.
    if http
        .auth
        .devices(|store| store.end_fill(row, released))
        .is_err()
        && released
    {
        return failed(Error::Io);
    }
    audit(if released { "released" } else { "refused" });
    let refuse = |status, code, message| fail(status, code, message);
    match values {
        Ok(values) => json(&values.into_iter().collect::<BTreeMap<_, _>>()),
        Err(Error::Unbound) => refuse(
            StatusCode::FORBIDDEN,
            "vault_fill_unbound",
            "Save a website on this entry before filling it.",
        ),
        Err(Error::Origin) => refuse(
            StatusCode::FORBIDDEN,
            "vault_fill_origin",
            "This entry isn’t saved for that website.",
        ),
        Err(Error::Field) => refuse(
            StatusCode::NOT_FOUND,
            "vault_fill_field",
            "This entry has no value for a requested field.",
        ),
        Err(err) => failed(err),
    }
}
