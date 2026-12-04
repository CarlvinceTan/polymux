use super::body::{self, nul};
use super::provider::native_denial;
use crate::auth::Auth;
use crate::client::Clients;
use crate::{Body, State, fail, full};
use hyper::body::Incoming;
use hyper::header::{CACHE_CONTROL, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde::Deserialize;
use std::path::Path;

// The device-management routes. Go's mux answers the literal "self" ahead of
// {id}, and the same order applies here.
pub(crate) enum Target {
    SelfName,
    Label(String),
    Remove(String),
    Fill(String),
}

pub(crate) fn parse(method: &Method, path: &str) -> Option<Target> {
    let parts: Vec<_> = path.split('/').collect();
    match parts.as_slice() {
        ["", "network", "devices", "self"] if *method == Method::PATCH => Some(Target::SelfName),
        ["", "network", "devices", id, "vault-fill"]
            if *method == Method::PUT && !id.is_empty() =>
        {
            Some(Target::Fill(decode(id)))
        }
        ["", "network", "devices", id] if *method == Method::PATCH && !id.is_empty() => {
            Some(Target::Label(decode(id)))
        }
        ["", "network", "devices", id] if *method == Method::DELETE && !id.is_empty() => {
            Some(Target::Remove(decode(id)))
        }
        _ => None,
    }
}

pub(crate) async fn reply(
    auth: &Auth,
    pairing: bool,
    data: &Path,
    state: &State,
    clients: &Clients,
    self_id: &str,
    target: Target,
    request: Request<Incoming>,
) -> Response<Body> {
    match target {
        Target::SelfName => name(auth, pairing, self_id, request).await,
        Target::Label(id) => label(auth, pairing, &id, request).await,
        Target::Remove(id) => remove(auth, pairing, data, state, clients, self_id, &id),
        Target::Fill(id) => no_store(fill(auth, pairing, data, self_id, &id, request).await),
    }
}

// name renames the caller's own device and records what it reports about
// itself; the system write is fire-and-forget and the ID claim only fails on
// a database fault, exactly as Go sequences them.
async fn name(
    auth: &Auth,
    pairing: bool,
    self_id: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    if !pairing {
        return pairing_404();
    }
    let fields = match body::loose_limited(request, 4096, refused).await {
        Ok(fields) => fields,
        Err(reply) => return reply,
    };
    let pick = |name| body::text(&fields, name, refused);
    let (reported, client, system) = match (pick("Name"), pick("Client"), pick("System")) {
        (Ok(reported), Ok(client), Ok(system)) => (reported, client, system),
        _ => return refused(),
    };
    if let Err(err) = auth.devices(|store| store.rename(self_id, reported.trim())) {
        return fail(StatusCode::BAD_REQUEST, "invalid", &err.to_string());
    }
    if !system.is_empty() {
        let system = system.trim().to_owned();
        let _ = auth.devices(move |store| store.set_system(self_id, &system));
    }
    if auth.devices(|store| store.claim(self_id, &client)).is_err() {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid",
            "Couldn't save this device's ID.",
        );
    }
    accepted()
}

// label names any device; an empty label falls back to the one it reports.
async fn label(auth: &Auth, pairing: bool, id: &str, request: Request<Incoming>) -> Response<Body> {
    if !pairing {
        return pairing_404();
    }
    let fields = match body::loose_limited(request, 4096, refused).await {
        Ok(fields) => fields,
        Err(reply) => return reply,
    };
    let label = match body::text(&fields, "Label", refused) {
        Ok(label) => label,
        Err(reply) => return reply,
    };
    if let Err(err) = auth.devices(|store| store.relabel(id, label.trim())) {
        return fail(StatusCode::BAD_REQUEST, "invalid", &err.to_string());
    }
    accepted()
}

// remove revokes another client, never this device or the server.
fn remove(
    auth: &Auth,
    pairing: bool,
    data: &Path,
    state: &State,
    clients: &Clients,
    self_id: &str,
    id: &str,
) -> Response<Body> {
    if !pairing {
        return pairing_404();
    }
    if id == self_id {
        return fail(
            StatusCode::CONFLICT,
            "self",
            "This device can't remove itself.",
        );
    }
    let host = host(auth, data);
    if id == host {
        return fail(
            StatusCode::CONFLICT,
            "host",
            "The server can’t be removed as a paired device.",
        );
    }
    if auth.devices(|store| store.revoke(id)).is_err() {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "That device isn't paired.",
        );
    }
    // Go logs a failed push cancellation and carries on.
    let _ = state.lock().unwrap().revoke_push(id);
    clients.forget(id);
    accepted()
}

// fill turns a device's vault-fill grant on or off, owner only.
async fn fill(
    auth: &Auth,
    pairing: bool,
    data: &Path,
    self_id: &str,
    id: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    if let Some(denial) = native_denial(&request) {
        return denial;
    }
    if !pairing {
        return pairing_404();
    }
    if self_id != host(auth, data) {
        return fail(
            StatusCode::FORBIDDEN,
            "owner_required",
            "Only the server owner can change vault fill.",
        );
    }
    let input = match body::object::<VaultFill>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    if auth
        .devices(|store| store.set_vault_fill(id, input.enabled))
        .is_err()
    {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "That device isn’t paired, or can’t fill from the vault.",
        );
    }
    accepted()
}

// contract.DeviceVaultFill.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VaultFill {
    #[serde(default, deserialize_with = "nul")]
    enabled: bool,
}

fn host(auth: &Auth, data: &Path) -> String {
    let data = data.to_path_buf();
    auth.devices(move |store| Ok(store.host(&data)))
        .unwrap_or_default()
}

// Go marks every vault-fill answer uncacheable, refusals included.
fn no_store(mut reply: Response<Body>) -> Response<Body> {
    reply
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    reply
}

// The device-name routes share one refusal for every undecodable body.
fn refused() -> Response<Body> {
    fail(StatusCode::BAD_REQUEST, "invalid", "Send a device name.")
}

fn pairing_404() -> Response<Body> {
    fail(
        StatusCode::NOT_FOUND,
        "not_found",
        "Device pairing is unavailable.",
    )
}

fn accepted() -> Response<Body> {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(full(""))
        .unwrap()
}

fn decode(id: &str) -> String {
    percent_encoding::percent_decode_str(id)
        .decode_utf8()
        .map(|id| id.into_owned())
        .unwrap_or_else(|_| id.to_owned())
}
