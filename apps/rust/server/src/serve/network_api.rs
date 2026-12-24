use super::Http;
use super::body::{self, nul};
use super::provider::native_denial;
use crate::auth::Auth;
use crate::{Body, fail, full};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use flate2::read::GzDecoder;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{CACHE_CONTROL, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use polymux_store::{Pairing, PeerRecord, new_token};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519},
    hkdf,
    rand::SystemRandom,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Read},
    net::IpAddr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, symlink},
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tar::Archive;

pub(super) const SEAL_SIZE: usize = 1 << 20;
pub(super) const SEAL_HEADER: &str = "x-polymux-seal";
pub(super) const MERGE_HEADER: &str = "x-polymux-merge";
const PEER_PREFIX: &str = "/network/peer/";

// Network, device, peer and move routes. Go's mux answers literal "self" ahead of {id}.
pub(crate) enum Target {
    Read,
    NameNetwork,
    IconNetwork,
    LinkPeer,
    AllowDevice(String),
    SelfName,
    Label(String),
    Remove(String),
    Fill(String),
    PreviewMove,
    StartMove,
    OwnDevice,
    PeerState,
    PeerLink,
    PeerMoveCheck,
    PeerMoveReceive,
    PeerMoveCommit,
    PeerMoveAbort,
    PeerAddress,
}

pub(crate) fn parse(method: &Method, path: &str) -> Option<Target> {
    let parts: Vec<_> = path.split('/').collect();
    let get = matches!(*method, Method::GET | Method::HEAD);
    match parts.as_slice() {
        ["", "network"] if get => Some(Target::Read),
        ["", "network"] if *method == Method::PATCH => Some(Target::NameNetwork),
        ["", "network", "icon"] if *method == Method::PUT => Some(Target::IconNetwork),
        ["", "network", "peers"] if *method == Method::POST => Some(Target::LinkPeer),
        ["", "network", "move"] if get => Some(Target::PreviewMove),
        ["", "network", "move"] if *method == Method::POST => Some(Target::StartMove),
        ["", "network", "move", "own"] if *method == Method::POST => Some(Target::OwnDevice),
        ["", "network", "devices", "self"] if *method == Method::PATCH => Some(Target::SelfName),
        ["", "network", "devices", id, "allow"] if *method == Method::POST && !id.is_empty() => {
            Some(Target::AllowDevice(decode(id)))
        }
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
        ["", "network", "peer", "state"] if get => Some(Target::PeerState),
        ["", "network", "peer", "link"] if *method == Method::POST => Some(Target::PeerLink),
        ["", "network", "peer", "move", "check"] if *method == Method::POST => {
            Some(Target::PeerMoveCheck)
        }
        ["", "network", "peer", "move", "receive"] if *method == Method::POST => {
            Some(Target::PeerMoveReceive)
        }
        ["", "network", "peer", "move", "commit"] if *method == Method::POST => {
            Some(Target::PeerMoveCommit)
        }
        ["", "network", "peer", "move", "abort"] if *method == Method::POST => {
            Some(Target::PeerMoveAbort)
        }
        ["", "network", "peer", "address"] if *method == Method::POST => Some(Target::PeerAddress),
        _ => None,
    }
}

pub(crate) async fn reply(
    http: &std::sync::Arc<Http>,
    self_id: &str,
    target: Target,
    request: Request<Incoming>,
) -> Response<Body> {
    match target {
        Target::Read => read(http, self_id),
        Target::NameNetwork => name_network(http, request).await,
        Target::IconNetwork => icon_network(http, request).await,
        Target::LinkPeer => link_peer(http, request).await,
        Target::AllowDevice(id) => allow_device(http, &id),
        Target::SelfName => name(&http.auth, http.pairing, self_id, request).await,
        Target::Label(id) => label(&http.auth, http.pairing, &id, request).await,
        Target::Remove(id) => remove(http, self_id, &id),
        Target::Fill(id) => no_store(fill(http, self_id, &id, request).await),
        Target::PreviewMove => preview_move(http, request).await,
        Target::StartMove => super::mover::start_move(http, request).await,
        Target::OwnDevice => own_device(http, self_id),
        Target::PeerState => peer_state(http),
        Target::PeerLink => peer_link(http, self_id, request).await,
        Target::PeerMoveCheck => peer_move_check(http),
        Target::PeerMoveReceive => peer_move_receive(http, self_id, request).await,
        Target::PeerMoveCommit => peer_move_finish(http, self_id, request, false),
        Target::PeerMoveAbort => peer_move_finish(http, self_id, request, true),
        Target::PeerAddress => peer_address(http, self_id, request).await,
    }
}

// read answers GET /network: who this server is, the devices and peers it
// knows, and who holds a call stream open right now. Every store read keeps
// Go's fallback: a failed list stays empty rather than failing the page.
fn read(http: &Http, self_id: &str) -> Response<Body> {
    let name = hostname();
    let mut host = String::new();
    let mut listed = Vec::new();
    let mut peers = Vec::new();
    let mut merged = Vec::new();
    let mut title = String::new();
    let mut icon = String::new();
    if http.pairing {
        host = host_row(&http.auth, &http.data);
        listed = http
            .auth
            .devices(|store| Ok(store.list()?))
            .unwrap_or_default();
        peers = http
            .auth
            .devices(|store| Ok(store.peers()?))
            .unwrap_or_default();
        merged = http
            .auth
            .devices(|store| Ok(store.merged()?))
            .unwrap_or_default();
        title = http
            .auth
            .devices(|store| Ok(store.network_name()?))
            .unwrap_or_default();
        icon = http
            .auth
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
    let mut online = http.clients.online();
    if !host.is_empty() && !online.contains(&host) {
        online.push(host.clone());
    }
    let empty = is_empty(http);
    let move_issue = fs::read_to_string(http.data.join("move-issue")).unwrap_or_default();
    let moving = http.moving.lock().unwrap().clone();
    let body = json!({
        "server": {
            "id": http.server_id, "name": name, "network": title, "icon": icon,
            "build": super::BUILD, "platform": platform(), "role": "server",
        },
        "devices": devices,
        "reactionEmojiVersion": 18,
        "current": self_id,
        "host": host,
        "online": online,
        "peers": peers.iter().map(peer_json).collect::<Vec<_>>(),
        "restricted": restricted,
        "empty": empty,
        "moving": moving,
        "moveIssue": move_issue,
        "merged": merged,
    });
    crate::read::json_reply(body.to_string())
}

pub(super) fn is_empty(http: &Http) -> bool {
    if !http.settings.store.providers().is_empty() {
        return false;
    }
    if !http.state.lock().unwrap().untouched() {
        return false;
    }
    // Listing a never-opened vault would create it just to answer GET /network.
    match http.data.join("vault/vault.kdbx").try_exists() {
        Ok(false) => true,
        Ok(true) => http
            .vault
            .lock()
            .unwrap()
            .list()
            .is_ok_and(|items| items.is_empty()),
        Err(_) => false,
    }
}

// name_network mirrors Go's Server.nameNetwork (PATCH /network).
async fn name_network(http: &Http, request: Request<Incoming>) -> Response<Body> {
    if let Some(denial) = native_denial(&request) {
        return denial;
    }
    if !http.pairing {
        return pairing_404();
    }
    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        #[serde(default, deserialize_with = "nul")]
        name: String,
        #[serde(default, deserialize_with = "nul")]
        first: bool,
    }
    let input = match body::object::<Input>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let name = input.name.trim();
    if name.is_empty() || name.len() > 64 {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid",
            "Choose a name of up to 64 characters.",
        );
    }
    if http
        .auth
        .devices(|store| Ok(store.name_network(name, input.first)?))
        .is_err()
    {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "network",
            "The name could not be saved.",
        );
    }
    accepted()
}

// icon_network mirrors Go's Server.iconNetwork (PUT /network/icon).
async fn icon_network(http: &Http, request: Request<Incoming>) -> Response<Body> {
    if let Some(denial) = native_denial(&request) {
        return denial;
    }
    if !http.pairing {
        return pairing_404();
    }
    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        #[serde(default, deserialize_with = "nul")]
        icon: String,
    }
    let input = match body::object::<Input>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    if input.icon.len() > 200_000
        || (input.icon.contains(':') && !input.icon.starts_with("data:image/"))
    {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid",
            "Choose a preset or a smaller image.",
        );
    }
    if http
        .auth
        .devices(|store| Ok(store.set_network_icon(&input.icon)?))
        .is_err()
    {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "network",
            "The icon could not be saved.",
        );
    }
    accepted()
}

// allow_device mirrors Go's Server.allowDevice (POST /network/devices/{id}/allow).
fn allow_device(http: &Http, id: &str) -> Response<Body> {
    if !http.pairing {
        return pairing_404();
    }
    if http.auth.devices(|store| store.allow(id)).is_err() {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "That device isn't restricted.",
        );
    }
    accepted()
}

// own_device mirrors Go's Server.ownDevice (POST /network/move/own).
fn own_device(http: &Http, self_id: &str) -> Response<Body> {
    if !http.pairing {
        return pairing_404();
    }
    if self_id.is_empty() || self_id != host_row(&http.auth, &http.data) {
        return fail(
            StatusCode::FORBIDDEN,
            "owner_required",
            "Only the app beside this server needs this.",
        );
    }
    let Ok(Some(host)) = http.auth.devices(|store| Ok(store.device(self_id)?)) else {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "own_failed",
            "Couldn't keep this device connected.",
        );
    };
    let Ok(token) = http.auth.devices(|store| store.own(&host)) else {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "own_failed",
            "Couldn't keep this device connected.",
        );
    };
    no_store(crate::read::json_reply(json!({"token": token}).to_string()))
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Invite {
    #[serde(default)]
    url: String,
    #[serde(default)]
    token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    ticket: String,
}

#[derive(Serialize, Deserialize)]
struct Identity {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

#[derive(Serialize, Deserialize)]
struct Hello {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    invite: Invite,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct CheckDevice {
    #[serde(default)]
    client: String,
    #[serde(default)]
    name: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Check {
    #[serde(default)]
    pub(super) build: String,
    #[serde(default)]
    pub(super) empty: bool,
    #[serde(default)]
    pub(super) free: i64,
    #[serde(default)]
    pub(super) key: String,
    #[serde(default)]
    pub(super) supervised: bool,
    #[serde(default)]
    pub(super) devices: Vec<CheckDevice>,
}

// link_peer mirrors Go's Server.linkPeer (POST /network/peers).
async fn link_peer(http: &Http, request: Request<Incoming>) -> Response<Body> {
    if !http.pairing {
        return pairing_404();
    }
    let fields = match body::loose_limited(request, 8192, invalid_request).await {
        Ok(fields) => fields,
        Err(reply) => return reply,
    };
    let invite = match parse_invite(&fields) {
        Ok(invite) => invite,
        Err(reply) => return reply,
    };
    match perform_link(http, invite).await {
        Ok(peer) => crate::read::json_reply(peer_record_json(&peer).to_string()),
        Err(_) => fail(
            StatusCode::BAD_GATEWAY,
            "link_failed",
            "Couldn't link that server.",
        ),
    }
}

async fn perform_link(
    http: &Http,
    invite: Invite,
) -> Result<PeerRecord, Box<dyn std::error::Error + Send + Sync>> {
    let token = new_token()?;
    redeem_invite(&invite, &token).await?;
    let mut peer = PeerRecord {
        id: String::new(),
        name: String::new(),
        url: invite.url,
        ticket: invite.ticket,
        token,
    };
    let other: Identity = peer_request(&peer, Method::GET, "state", Option::<&()>::None).await?;
    if other.id.is_empty() || other.id == http.server_id {
        return Err("that's this server".into());
    }
    peer.id = other.id;
    peer.name = other.name;
    let code = http.auth.issue_grant("peer", &peer.id, &peer.name)?;
    let back = back_invite(http, code.as_str()).await;
    let hello = Hello {
        id: http.server_id.clone(),
        name: hostname(),
        invite: back,
    };
    let _: Option<Value> = peer_request(&peer, Method::POST, "link", Some(&hello)).await?;
    http.auth.devices(|store| Ok(store.save_peer(&peer)?))?;
    Ok(peer)
}

pub(super) async fn announce(http: &Http) {
    let marker = http.data.join(".relocated");
    tokio::time::sleep(Duration::from_secs(5)).await;
    loop {
        let here = back_invite(http, "").await;
        if let Ok(peers) = http.auth.devices(|store| Ok(store.peers()?)) {
            let mut done = true;
            for peer in peers {
                let Ok(Some(record)) = http.auth.devices(|store| Ok(store.peer(&peer.id)?)) else {
                    done = false;
                    continue;
                };
                if peer_request::<_, Value>(&record, Method::POST, "address", Some(&here))
                    .await
                    .is_err()
                {
                    done = false;
                }
            }
            if done && fs::remove_file(&marker).is_ok() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

async fn back_invite(http: &Http, code: &str) -> Invite {
    let endpoint = match &http.tunnel {
        Some(tunnel) => tunnel.ticket().await,
        None => None,
    };
    match endpoint {
        Some(endpoint) if http.tunnel.as_ref().is_some_and(|tunnel| tunnel.only) => Invite {
            url: endpoint.origin,
            token: code.to_owned(),
            ticket: endpoint.ticket,
        },
        // Go's peer invite: the direct address, with a ticket when the tunnel is ready.
        endpoint => Invite {
            url: http.local_origin.clone(),
            token: code.to_owned(),
            ticket: endpoint.map(|endpoint| endpoint.ticket).unwrap_or_default(),
        },
    }
}

// peer_state mirrors Go's Server.peerState (GET /network/peer/state).
fn peer_state(http: &Http) -> Response<Body> {
    crate::read::json_reply(json!({"id": http.server_id, "name": hostname()}).to_string())
}

// peer_link mirrors Go's Server.peerLink (POST /network/peer/link).
async fn peer_link(http: &Http, self_id: &str, request: Request<Incoming>) -> Response<Body> {
    let fields = match body::loose_limited(request, 8192, invalid_request).await {
        Ok(fields) => fields,
        Err(reply) => return reply,
    };
    let hello = match parse_hello(&fields) {
        Ok(hello) => hello,
        Err(reply) => return reply,
    };
    match accept_link(http, self_id, hello).await {
        Ok(()) => accepted(),
        Err(_) => fail(
            StatusCode::BAD_GATEWAY,
            "link_failed",
            "Couldn't link back.",
        ),
    }
}

async fn accept_link(
    http: &Http,
    self_id: &str,
    hello: Hello,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if hello.id.is_empty() || hello.id == http.server_id {
        return Err("that's this server".into());
    }
    let token = new_token()?;
    redeem_invite(&hello.invite, &token).await?;
    http.auth.devices(|store| store.claim(self_id, &hello.id))?;
    let peer = PeerRecord {
        id: hello.id,
        name: hello.name,
        url: hello.invite.url,
        ticket: hello.invite.ticket,
        token,
    };
    http.auth.devices(|store| Ok(store.save_peer(&peer)?))?;
    Ok(())
}

// preview_move mirrors Go's Server.previewMove (GET /network/move).
async fn preview_move(http: &Http, request: Request<Incoming>) -> Response<Body> {
    if !http.pairing {
        return pairing_404();
    }
    let mut target = String::new();
    let mut merge = false;
    for (key, value) in form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
    {
        if key == "target" && target.is_empty() {
            target = value.into_owned();
        } else if key == "merge" && value == "1" {
            merge = true;
        }
    }
    let Ok(Some(peer)) = http.auth.devices(|store| Ok(store.peer(&target)?)) else {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "That server isn't linked.",
        );
    };
    let Ok(check) = peer_request::<(), Check>(&peer, Method::POST, "move/check", None).await else {
        return fail(
            StatusCode::BAD_GATEWAY,
            "peer_unavailable",
            "Couldn't reach that server.",
        );
    };
    let size = data_size(&http.data);
    let mut preview = serde_json::Map::new();
    preview.insert("size".into(), json!(size));
    preview.insert(
        "blockers".into(),
        json!(blockers(&check, &peer.name, size, merge)),
    );
    preview.insert("stays".into(), json!(stays_behind(http)));
    if merge {
        preview_merge(http, &mut preview, &check);
    }
    crate::read::json_reply(Value::Object(preview).to_string())
}

// peer_move_check mirrors Go's Server.peerMoveCheck (POST /network/peer/move/check).
fn peer_move_check(http: &Http) -> Response<Body> {
    let Ok(key) = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new()) else {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "check_failed",
            "Couldn't prepare for a move.",
        );
    };
    let Ok(public) = key.compute_public_key() else {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "check_failed",
            "Couldn't prepare for a move.",
        );
    };
    *http.move_key.lock().unwrap() = Some(key);
    let mut devices = Vec::new();
    if let Ok(pairs) = http.auth.devices(|store| Ok(store.list()?)) {
        for pair in pairs {
            if !pair.revoked && !pair.is_peer() && !pair.client.is_empty() {
                devices.push(CheckDevice {
                    name: device_title(&pair).to_owned(),
                    client: pair.client,
                });
            }
        }
    }
    let check = Check {
        build: super::BUILD.to_owned(),
        empty: is_empty(http),
        free: free_space(&http.data),
        key: URL_SAFE_NO_PAD.encode(public.as_ref()),
        supervised: supervised(),
        devices,
    };
    crate::read::json_reply(serde_json::to_string(&check).unwrap())
}

// peer_move_receive mirrors Go's Server.peerMoveReceive (POST /network/peer/move/receive).
fn transfer_id(headers: &hyper::HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(super::mover::TRANSFER).iter();
    let Some(value) = values.next() else {
        return Some("");
    };
    let id = value.to_str().ok()?;
    (values.next().is_none() && super::mover::valid_id(id)).then_some(id)
}

async fn peer_move_receive(
    http: &Http,
    self_id: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    let Some(id) = transfer_id(request.headers()).map(str::to_owned) else {
        return invalid_request();
    };
    let merging = request
        .headers()
        .get(MERGE_HEADER)
        .and_then(|v| v.to_str().ok())
        == Some("1");
    let has_key = http.move_key.lock().unwrap().is_some();
    if !has_key || (!merging && !is_empty(http)) {
        return fail(
            StatusCode::CONFLICT,
            "not_ready",
            "This server can't take a move.",
        );
    }
    let seal = request
        .headers()
        .get(SEAL_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let Ok(peer_public) = URL_SAFE_NO_PAD.decode(seal) else {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid",
            "That move isn't sealed for this server.",
        );
    };
    if peer_public.len() != 32 {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid",
            "That move isn't sealed for this server.",
        );
    }
    let Some(key) = http.move_key.lock().unwrap().take() else {
        return fail(
            StatusCode::CONFLICT,
            "not_ready",
            "This server can't take a move.",
        );
    };
    let Ok(cipher) = seal_cipher(key, &peer_public) else {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid",
            "That move isn't sealed for this server.",
        );
    };
    let Ok(collected) = request.into_body().collect().await else {
        return fail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "receive_failed",
            "The moved data didn't check out.",
        );
    };
    let folder = incoming_dir(&http.data);
    let Ok(mut staged) = http.staged.try_lock() else {
        return fail(
            StatusCode::CONFLICT,
            "not_ready",
            "Another move is in progress.",
        );
    };
    if staged.is_some()
        || !matches!(folder.symlink_metadata(), Err(err) if err.kind() == io::ErrorKind::NotFound)
    {
        return fail(StatusCode::CONFLICT, "not_ready", "Another move is staged.");
    }
    let result = tokio::task::block_in_place(|| {
        let plain = open_sealed(&collected.to_bytes(), &cipher)?;
        extract_archive(&plain, &folder)?;
        verify_copy(&folder)?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(super::mover::Stage::new(
            &folder, self_id, &id, merging,
        )?)
    });
    let Ok(stage) = result else {
        if let Err(err) = fs::remove_dir_all(&folder)
            && err.kind() != io::ErrorKind::NotFound
        {
            eprintln!("clean up invalid transfer: {err}");
        }
        return fail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "receive_failed",
            "The moved data didn't check out.",
        );
    };
    let reply = stage.acknowledge(accepted(), "staged");
    *staged = Some(stage);
    reply
}

fn peer_move_finish(
    http: &Http,
    self_id: &str,
    request: Request<Incoming>,
    abort: bool,
) -> Response<Body> {
    let Some(id) = transfer_id(request.headers()) else {
        return invalid_request();
    };
    let merge = form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
        .any(|(key, value)| key == "merge" && value == "1");
    tokio::task::block_in_place(|| {
        super::mover::finish_stage(http, self_id, id, (!abort).then_some(merge))
    })
}

// peer_address mirrors Go's Server.peerAddress (POST /network/peer/address).
async fn peer_address(http: &Http, self_id: &str, request: Request<Incoming>) -> Response<Body> {
    let fields = match body::loose_limited(request, 8192, invalid_request).await {
        Ok(fields) => fields,
        Err(reply) => return reply,
    };
    let invite = match parse_invite(&fields) {
        Ok(invite) => invite,
        Err(reply) => return reply,
    };
    let Ok(Some(self_row)) = http.auth.devices(|store| Ok(store.device(self_id)?)) else {
        return fail(
            StatusCode::CONFLICT,
            "unknown_device",
            "This server isn't linked.",
        );
    };
    if self_row.client.is_empty() {
        return fail(
            StatusCode::CONFLICT,
            "unknown_device",
            "This server isn't linked.",
        );
    }
    if http
        .auth
        .devices(|store| Ok(store.relocate(&self_row.client, &invite.url, &invite.ticket)?))
        .is_err()
    {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "address_failed",
            "Couldn't save that address.",
        );
    }
    accepted()
}

pub(super) fn blockers(check: &Check, name: &str, size: i64, merge: bool) -> Vec<String> {
    let mut found = Vec::new();
    if !check.empty && !merge {
        found.push(format!("{name} already has chats on it."));
    }
    if !check.supervised {
        found.push(format!(
            "{name} isn't running as a service, so it couldn't restart."
        ));
    }
    if check.build != super::BUILD {
        found.push("Update both servers to the same version first.".to_owned());
    }
    if check.free < size + size / 10 {
        found.push(format!("{name} doesn't have enough free space."));
    }
    found
}

fn stays_behind(http: &Http) -> Vec<&'static str> {
    let mut stays = vec![
        "Tool logins on this Mac",
        "Files outside Polymux's data folder",
    ];
    // Serves Hub plugins already installed from the hub-plugin branch.
    if http
        .state
        .lock()
        .unwrap()
        .plugins()
        .is_ok_and(|list| list.iter().any(|p| p.name == "hub"))
    {
        stays.push("Hub's iMessage and WeChat bridges");
    }
    stays
}

fn preview_merge(http: &Http, preview: &mut serde_json::Map<String, Value>, check: &Check) {
    preview.insert(
        "stays".into(),
        json!([
            // The Hub line serves Hub plugins already installed from the hub-plugin branch.
            "Plugins, including Hub's linked accounts",
            "Bots' working context; their chats and memory come along",
            "Alert history"
        ]),
    );
    preview.insert(
        "notes".into(),
        json!([
            "Schedules arrive paused.",
            "Bots that share a name both stay, tagged with this server's name."
        ]),
    );
    let Ok(listed) = http.auth.devices(|store| Ok(store.list()?)) else {
        return;
    };
    let mine: Vec<Pairing> = listed
        .into_iter()
        .filter(|pair| !pair.revoked && !pair.is_peer())
        .collect();
    let host = host_row(&http.auth, &http.data);
    let mut gains = Vec::new();
    let mut loses = Vec::new();
    let mut theirs = std::collections::HashSet::new();
    for item in &check.devices {
        theirs.insert(item.client.as_str());
        if !mine.iter().any(|p| p.client == item.client) {
            gains.push(item.name.clone());
        }
    }
    for pair in &mine {
        if pair.id != host && !theirs.contains(pair.client.as_str()) {
            loses.push(device_title(pair).to_owned());
        }
    }
    preview.insert("gains".into(), json!(gains));
    preview.insert("loses".into(), json!(loses));
}

fn device_title(pair: &Pairing) -> &str {
    if !pair.label.is_empty() {
        &pair.label
    } else {
        &pair.name
    }
}

pub(super) fn incoming_dir(data: &Path) -> PathBuf {
    let mut out = data.as_os_str().to_owned();
    out.push(".incoming");
    PathBuf::from(out)
}

pub(super) fn data_size(dir: &Path) -> i64 {
    fn walk(dir: &Path, total: &mut i64) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() {
                if let Ok(meta) = entry.metadata() {
                    *total = total.saturating_add(meta.len() as i64);
                }
            } else if kind.is_dir() {
                walk(&entry.path(), total);
            }
        }
    }
    let mut total = 0;
    walk(dir, &mut total);
    total
}

fn free_space(dir: &Path) -> i64 {
    let Ok(cpath) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return 0;
    };
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) } != 0 {
        return 0;
    }
    (stat.f_bavail as i64).saturating_mul(stat.f_frsize as i64)
}

fn supervised() -> bool {
    if std::env::var_os("INVOCATION_ID").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        crate::host::supervised()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub(super) fn seal_cipher(
    private: EphemeralPrivateKey,
    peer_public: &[u8],
) -> Result<LessSafeKey, Box<dyn std::error::Error + Send + Sync>> {
    let peer = UnparsedPublicKey::new(&X25519, peer_public);
    agreement::agree_ephemeral(private, &peer, |shared| {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]);
        let prk = salt.extract(shared);
        let info: [&[u8]; 1] = [b"polymux move"];
        let okm = prk
            .expand(&info, &AES_256_GCM)
            .map_err(|_| "hkdf expand failed")?;
        let mut raw = [0u8; 32];
        okm.fill(&mut raw).map_err(|_| "hkdf fill failed")?;
        let unbound = UnboundKey::new(&AES_256_GCM, &raw).map_err(|_| "aes key failed")?;
        Ok::<_, &'static str>(LessSafeKey::new(unbound))
    })
    .map_err(|_| "ecdh failed")?
    .map_err(Into::into)
}

fn open_sealed(
    input: &[u8],
    cipher: &LessSafeKey,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let mut pos = 0usize;
    let mut count = 0u64;
    let mut out = Vec::new();
    let max_frame = SEAL_SIZE + AES_256_GCM.tag_len();
    loop {
        if input.len() < pos + 4 {
            return Err("truncated sealed frame length".into());
        }
        let len = u32::from_be_bytes(input[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if len > max_frame || input.len() < pos + len {
            return Err("invalid sealed frame".into());
        }
        let frame = &input[pos..pos + len];
        pos += len;
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[4..12].copy_from_slice(&count.to_be_bytes());
        count += 1;
        let mut buf = frame.to_vec();
        if let Ok(plain) = cipher.open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(&[0u8][..]),
            &mut buf,
        ) {
            out.extend_from_slice(plain);
            continue;
        }
        let mut buf = frame.to_vec();
        let plain = cipher
            .open_in_place(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::from(&[1u8][..]),
                &mut buf,
            )
            .map_err(|_| "sealed frame authentication failed")?;
        out.extend_from_slice(plain);
        if pos != input.len() {
            return Err("trailing bytes after final sealed frame".into());
        }
        return Ok(out);
    }
}

fn extract_archive(
    plain: &[u8],
    root: &Path,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let gz = GzDecoder::new(plain);
    let mut archive = Archive::new(gz);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)?;
    let canon_root = root.canonicalize()?;
    let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let rel = safe_rel_path(&entry.path()?)?;
        if matches!(
            rel.to_str(),
            Some(
                ".ready"
                    | ".relocated"
                    | ".server.lock"
                    | ".move.lock"
                    | "maintenance"
                    | ".move-unknown"
                    | ".move-seal"
            )
        ) {
            return Err("unexpected local move marker".into());
        }
        let dest = canon_root.join(&rel);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dest)?;
        } else if kind.is_file() {
            if let Some(parent) = dest.parent() {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            clear_non_dir(&dest)?;
            let mode = entry.header().mode().unwrap_or(0o600);
            let perm = 0o600 | (mode & 0o100);
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(perm)
                .open(&dest)?;
            io::copy(&mut entry, &mut file)?;
        } else if kind.is_symlink() {
            if let Some(parent) = dest.parent() {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            let target = entry
                .link_name()?
                .ok_or("missing symlink target")?
                .into_owned();
            links.push((rel, target));
        } else {
            return Err("unsupported archive entry".into());
        }
    }
    for (rel, target) in &links {
        let dest = canon_root.join(rel);
        clear_non_dir(&dest)?;
        symlink(target, &dest)?;
    }
    for (rel, target) in &links {
        if target.is_absolute() {
            return Err("unsafe archive symlink".into());
        }
        let parent = rel.parent().unwrap_or_else(|| Path::new(""));
        let joined = parent.join(target);
        let _ = safe_rel_path(&joined)?;
        let full = canon_root.join(rel);
        if let Ok(resolved) = full.canonicalize()
            && !resolved.starts_with(&canon_root)
        {
            return Err("archive symlink escapes root".into());
        }
    }
    Ok(())
}

pub(super) fn safe_rel_path(
    path: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                if !out.pop() {
                    return Err("unsafe archive path".into());
                }
            }
            Component::RootDir | Component::Prefix(_) => return Err("unsafe archive path".into()),
        }
    }
    if out.as_os_str().is_empty() {
        return Err("empty archive path".into());
    }
    Ok(out)
}

fn clear_non_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Err(io::Error::other("archive entry replaces directory")),
        Ok(_) => fs::remove_file(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(super) fn verify_copy(folder: &Path) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    for rel in [
        Path::new("polymux.db"),
        Path::new("devices").join("pairing.db").as_path(),
    ] {
        let path = folder.join(rel);
        if !path.is_file() {
            return Err("missing required database".into());
        }
        // Go opens these read-write, so the close takes the journals it made back.
        let conn = Connection::open(&path)?;
        let check: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        if check != "ok" {
            return Err(format!("quick_check failed: {check}").into());
        }
    }
    Ok(())
}

fn peer_http_client() -> Result<reqwest::Client, Box<dyn std::error::Error + Send + Sync>> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

pub(super) fn trusted(address: &str) -> bool {
    let Ok(parsed) = url::Url::parse(address) else {
        return false;
    };
    if parsed.scheme() == "https" {
        return true;
    }
    if parsed.scheme() != "http" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host == "localhost" {
        return true;
    }
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

async fn redeem_invite(
    invite: &Invite,
    token: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if !trusted(&invite.url) {
        return Err("no secure route to that server".into());
    }
    let client = peer_http_client()?;
    let url = format!("{}/network/pair", invite.url.trim_end_matches('/'));
    let payload = serde_json::to_vec(&json!({"code": invite.token, "token": token}))?;
    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("X-Polymux-Client", "polymux-kit")
        .body(payload)
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(format!("/network/pair returned HTTP {}", response.status().as_u16()).into());
    }
    Ok(())
}

pub(super) async fn peer_request<Req: Serialize, Resp: serde::de::DeserializeOwned>(
    peer: &PeerRecord,
    method: Method,
    route: &str,
    body: Option<&Req>,
) -> Result<Resp, Box<dyn std::error::Error + Send + Sync>> {
    if !trusted(&peer.url) {
        return Err("no secure route to that server".into());
    }
    let client = peer_http_client()?;
    let url = format!("{}{PEER_PREFIX}{route}", peer.url.trim_end_matches('/'));
    let mut req = client
        .request(method, &url)
        .header("Content-Type", "application/json")
        .header("X-Polymux-Client", "polymux-kit")
        .header("Authorization", format!("Bearer {}", peer.token));
    if let Some(payload) = body {
        req = req.body(serde_json::to_vec(payload)?);
    }
    let response = req.send().await?;
    let status = response.status();
    let mut bytes = Vec::new();
    let raw = response.bytes().await?;
    let _ = raw.as_ref().take(4 << 20).read_to_end(&mut bytes);
    if !status.is_success() {
        return Err(format!("{route} returned HTTP {}", status.as_u16()).into());
    }
    if bytes.is_empty() {
        return Ok(serde_json::from_str("null")?);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn parse_invite(fields: &serde_json::Map<String, Value>) -> Result<Invite, Response<Body>> {
    Ok(Invite {
        url: body::text(fields, "URL", invalid_request)?,
        token: body::text(fields, "Token", invalid_request)?,
        ticket: body::text(fields, "Ticket", invalid_request)?,
    })
}

fn parse_hello(fields: &serde_json::Map<String, Value>) -> Result<Hello, Response<Body>> {
    let id = body::text(fields, "ID", invalid_request)?;
    let name = body::text(fields, "Name", invalid_request)?;
    let invite_val = fields.get("invite").or_else(|| {
        fields
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("invite"))
            .map(|(_, v)| v)
    });
    let invite = match invite_val {
        None | Some(Value::Null) => Invite::default(),
        Some(Value::Object(map)) => parse_invite(map)?,
        Some(_) => return Err(invalid_request()),
    };
    Ok(Hello { id, name, invite })
}

pub(super) fn loose_bool(
    fields: &serde_json::Map<String, Value>,
    name: &str,
    refusal: impl Fn() -> Response<Body>,
) -> Result<bool, Response<Body>> {
    let found = fields.get(name).or_else(|| {
        fields
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    });
    match found {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(refusal()),
    }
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

fn peer_record_json(peer: &PeerRecord) -> Value {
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
pub(super) fn hostname() -> String {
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
fn remove(http: &Http, self_id: &str, id: &str) -> Response<Body> {
    if !http.pairing {
        return pairing_404();
    }
    if id == self_id {
        return fail(
            StatusCode::CONFLICT,
            "self",
            "This device can't remove itself.",
        );
    }
    let host = host_row(&http.auth, &http.data);
    if id == host {
        return fail(
            StatusCode::CONFLICT,
            "host",
            "The server can’t be removed as a paired device.",
        );
    }
    if http.auth.devices(|store| store.revoke(id)).is_err() {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "That device isn't paired.",
        );
    }
    // Go logs a failed push cancellation and carries on.
    let _ = http.state.lock().unwrap().revoke_push(id);
    http.clients.forget(id);
    accepted()
}

// fill turns a device's vault-fill grant on or off, owner only.
async fn fill(http: &Http, self_id: &str, id: &str, request: Request<Incoming>) -> Response<Body> {
    if let Some(denial) = native_denial(&request) {
        return denial;
    }
    if !http.pairing {
        return pairing_404();
    }
    if self_id != host_row(&http.auth, &http.data) {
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
    if http
        .auth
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

// Go marks every vault-fill and own-device answer uncacheable, refusals included.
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

pub(super) fn invalid_request() -> Response<Body> {
    fail(StatusCode::BAD_REQUEST, "invalid", "Send a valid request.")
}

pub(super) fn pairing_404() -> Response<Body> {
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
