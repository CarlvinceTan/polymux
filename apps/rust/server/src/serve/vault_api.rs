// Go's vaultRoutes: management of the KeePass vault and device fill. Import,
// private cards, sync changes and browser use are not ported.
use super::{Http, body, provider::native_denial};
use crate::{Body, fail, full, read, response};
use hyper::body::Incoming;
use hyper::header::{CACHE_CONTROL, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use percent_encoding::percent_decode_str;
use polymux_settings::to_json;
use polymux_store::Fill;
use polymux_vault::{Code, Error, FileKeys, Item, Keys, MacKeys, Store};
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
        None if cfg!(target_os = "macos") => Box::new(MacKeys { dir }),
        None => Box::new(FileKeys { dir, protection }),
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
    Fill(String),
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
        // A vault with a sync location is refused above, so a readable one has none.
        Route::Sync => with(http, Store::browser).map_or_else(failed, |_| {
            json(&serde_json::json!({"location": "", "state": "off", "syncedAt": 0}))
        }),
        Route::Fill(id) => fill(http, device, &id, request).await,
    }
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
