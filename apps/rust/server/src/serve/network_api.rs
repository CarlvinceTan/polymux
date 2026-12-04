use super::body::{self, nul};
use super::provider::native_denial;
use super::settings::Settings;
use crate::auth::Auth;
use crate::client::Clients;
use crate::{Body, State, fail, full};
use hyper::body::Incoming;
use hyper::header::{CACHE_CONTROL, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use polymux_store::Pairing;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{fs, path::Path};

// The device-management routes. Go's mux answers the literal "self" ahead of
// {id}, and the same order applies here.
pub(crate) enum Target {
    Read,
    SelfName,
    Label(String),
    Remove(String),
    Fill(String),
}

pub(crate) fn parse(method: &Method, path: &str) -> Option<Target> {
    let parts: Vec<_> = path.split('/').collect();
    match parts.as_slice() {
        ["", "network"] if *method == Method::GET => Some(Target::Read),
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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn reply(
    auth: &Auth,
    pairing: bool,
    data: &Path,
    state: &State,
    clients: &Clients,
    settings: &Settings,
    server_id: &str,
    self_id: &str,
    target: Target,
    request: Request<Incoming>,
) -> Response<Body> {
    match target {
        Target::Read => read(
            auth, pairing, data, state, clients, settings, server_id, self_id,
        ),
        Target::SelfName => name(auth, pairing, self_id, request).await,
        Target::Label(id) => label(auth, pairing, &id, request).await,
        Target::Remove(id) => remove(auth, pairing, data, state, clients, self_id, &id),
        Target::Fill(id) => no_store(fill(auth, pairing, data, self_id, &id, request).await),
    }
}

// read answers GET /network: who this server is, the devices and peers it
// knows, and who holds a call stream open right now. Every store read keeps
// Go's fallback: a failed list stays empty rather than failing the page.
#[allow(clippy::too_many_arguments)]
fn read(
    auth: &Auth,
    pairing: bool,
    data: &Path,
    state: &State,
    clients: &Clients,
    settings: &Settings,
    server_id: &str,
    self_id: &str,
) -> Response<Body> {
    let name = hostname();
    let mut host = String::new();
    let mut listed = Vec::new();
    let mut peers = Vec::new();
    let mut merged = Vec::new();
    let mut title = String::new();
    let mut icon = String::new();
    if pairing {
        host = host_row(auth, data);
        listed = auth.devices(|store| Ok(store.list()?)).unwrap_or_default();
        peers = auth.devices(|store| Ok(store.peers()?)).unwrap_or_default();
        merged = auth
            .devices(|store| Ok(store.merged()?))
            .unwrap_or_default();
        title = auth
            .devices(|store| Ok(store.network_name()?))
            .unwrap_or_default();
        icon = auth
            .devices(|store| Ok(store.network_icon()?))
            .unwrap_or_default();
    }
    // The host row answers as the machine it runs on, not as whatever it
    // last reported, the way Go overwrites the entry after listing.
    let devices: Vec<Value> = listed
        .iter()
        .filter(|device| !device.revoked && !device.is_peer())
        .map(|device| {
            let mut row = pairing_json(device);
            if device.id == host {
                let fields = row.as_object_mut().unwrap();
                fields.insert("name".into(), json!(name));
                fields.insert("system".into(), json!(host_system()));
            }
            row
        })
        .collect();
    let restricted: Vec<Value> = listed
        .iter()
        .filter(|device| device.revoked && !device.client.is_empty() && !device.is_peer())
        .map(pairing_json)
        .collect();
    let mut online = clients.online();
    if !host.is_empty() && !online.contains(&host) {
        online.push(host.clone());
    }
    let empty = settings.store.providers().is_empty() && state.lock().unwrap().untouched();
    let move_issue = fs::read_to_string(data.join("move-issue")).unwrap_or_default();
    let body = json!({
        "server": {
            "id": server_id, "name": name, "network": title, "icon": icon,
            "build": super::BUILD, "platform": platform(), "role": "server",
        },
        "devices": devices,
        "current": self_id,
        "host": host,
        "online": online,
        "peers": peers.iter().map(peer_json).collect::<Vec<_>>(),
        "restricted": restricted,
        "empty": empty,
        // The mover lands with its own slice: this server is never mid-move.
        "moving": null,
        "moveIssue": move_issue,
        "merged": merged,
    });
    crate::read::json_reply(body.to_string())
}

// pairing_json mirrors device.Pairing's JSON, omitempty included.
fn pairing_json(device: &Pairing) -> Value {
    let mut row = serde_json::Map::new();
    row.insert("id".into(), json!(device.id));
    row.insert("name".into(), json!(device.name));
    row.insert("label".into(), json!(device.label));
    row.insert("agent".into(), json!(device.agent));
    row.insert(
        "capabilities".into(),
        match &device.capabilities {
            Some(caps) => json!(caps),
            None => Value::Null,
        },
    );
    row.insert("revoked".into(), json!(device.revoked));
    row.insert("paired".into(), json!(device.paired));
    if !device.client.is_empty() {
        row.insert("client".into(), json!(device.client));
    }
    if !device.system.is_empty() {
        row.insert("system".into(), json!(device.system));
    }
    if device.fill_locked {
        row.insert("fillLocked".into(), json!(true));
    }
    Value::Object(row)
}

// peer_json mirrors device.Peer's JSON: the token never leaves the database.
fn peer_json(peer: &polymux_store::Peer) -> Value {
    let mut row = serde_json::Map::new();
    row.insert("id".into(), json!(peer.id));
    row.insert("name".into(), json!(peer.name));
    row.insert("url".into(), json!(peer.url));
    if !peer.ticket.is_empty() {
        row.insert("ticket".into(), json!(peer.ticket));
    }
    Value::Object(row)
}

// Go's os.Hostname: the machine's name, empty when the call fails.
fn hostname() -> String {
    let mut buf = vec![0 as libc::c_char; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len()) } != 0 {
        return String::new();
    }
    let name: Vec<u8> = buf
        .iter()
        .map(|byte| *byte as u8)
        .take_while(|byte| *byte != 0)
        .collect();
    String::from_utf8_lossy(&name).into_owned()
}

// server.hostSystem: what this machine runs, worded the way Go words it.
fn host_system() -> String {
    #[cfg(target_os = "macos")]
    let system = {
        match std::process::Command::new("sw_vers")
            .arg("-productVersion")
            .output()
        {
            Ok(out) if out.status.success() => {
                format!("macOS {}", String::from_utf8_lossy(&out.stdout).trim())
            }
            _ => "macOS".to_owned(),
        }
    };
    #[cfg(target_os = "linux")]
    let system = {
        match std::fs::read_to_string("/etc/os-release") {
            Ok(data) => data
                .lines()
                .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                .map_or_else(
                    || "Linux".to_owned(),
                    |value| value.trim_matches('"').to_owned(),
                ),
            Err(_) => "Linux".to_owned(),
        }
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let system = std::env::consts::OS.to_owned();
    system
}

// runtime.GOOS: the one name Rust's OS constant spells differently.
fn platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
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
    let host = host_row(auth, data);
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
    if self_id != host_row(auth, data) {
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

fn host_row(auth: &Auth, data: &Path) -> String {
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
