//! Go's `move.go` and `merge.go`: handing this server's data to a peer, and
//! taking a peer's data in.
//!
//! Go runs the transfer in a worker process that outlives the server; here it
//! runs in the server itself, sealed exactly as an update seals it.

use super::Http;
use super::network_api::{
    Check, MERGE_HEADER, SEAL_HEADER, SEAL_SIZE, blockers, data_size, incoming_dir,
    invalid_request, loose_bool, pairing_404, peer_request, safe_rel_path, seal_cipher, trusted,
};
use crate::maintenance::Maintenance;
use crate::{Body, fail, full};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use flate2::Compression;
use flate2::write::GzEncoder;
use hyper::{Method, Request, Response, StatusCode, body::Incoming};
use polymux_providers::{Keychain, SecretStore, standalone};
use polymux_settings::{GoList, Provider};
use polymux_store::{
    CredentialImports, CredentialStore, PeerRecord, Store, adopt_merge_folders, new_id,
};
use polymux_vault::Keys;
use ring::{
    aead::{Aad, LessSafeKey, Nonce},
    agreement::{EphemeralPrivateKey, X25519},
    rand::SystemRandom,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tar::{Builder, EntryType, Header};
use tokio::time::sleep;

/// How long a move waits for running work before giving up.
const DRAIN_LIMIT: Duration = Duration::from_secs(600);

/// How long a move leaves connected clients to learn where the server is going.
const HOLD: Duration = Duration::from_secs(12);

/// The file a failed move leaves its reason in.
const ISSUE: &str = "move-issue";

/// The note a move carries in the data folder.
const NOTE: &str = ".move-keys.json";

/// The vault file inside the data folder's `vault` directory.
const VAULT_FILE: &str = "vault.kdbx";

const VAULT_SERVICE: &str = "com.polymux.vault";
const HUB_SERVICE: &str = "com.polymux.hub";
const PROVIDER_SERVICE: &str = "com.polymux.provider";

/// Files about this machine's state, not the server's.
const LOCAL_ONLY: &[&str] = &[
    ".server.lock",
    ".move.lock",
    ".move-unknown",
    ".relocated",
    "maintenance",
    ISSUE,
];

/// What clients need to follow a live move, Go's `moveState`.
#[derive(Clone, Serialize)]
pub(crate) struct Moving {
    pub(crate) target: String,
    pub(crate) url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) ticket: String,
    /// The server is being absorbed, so credentials for it won't carry over.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) merge: bool,
}

/// A keychain item a move carries. Its account depends on the data folder's
/// path; Go's `network.MovedKey`.
#[derive(Clone, Serialize, Deserialize)]
struct MovedKey {
    #[serde(default)]
    service: String,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    suffix: String,
    #[serde(default)]
    value: String,
}

/// Go's `network.MoveNote`: where the data came from, and the keys that aren't
/// in the folder.
#[derive(Default, Serialize, Deserialize)]
struct MoveNote {
    #[serde(default)]
    from: String,
    #[serde(default)]
    keys: Vec<MovedKey>,
}

impl MoveNote {
    fn key(&self, service: &str, suffix: &str) -> Option<&str> {
        self.keys
            .iter()
            .find(|key| key.service == service && key.suffix == suffix)
            .map(|key| key.value.as_str())
    }
}

/// What a merge must decrypt with the other server's keys. Reading it all up
/// front means a missing key stops the merge before anything here changes.
struct Imports {
    /// The other server's vault file and its password.
    vault: Option<(PathBuf, String)>,
    credentials: Option<CredentialImports>,
    providers: Vec<Provider>,
    keys: BTreeMap<String, Vec<u8>>,
}

/// Seals this server and hands its data to a transfer, Go's `startMove`. Work in
/// flight finishes first, and the answer comes straight back: from here clients
/// watch `/network`.
pub(crate) async fn start_move(http: &Arc<Http>, request: Request<Incoming>) -> Response<Body> {
    if !http.pairing {
        return pairing_404();
    }
    let fields = match super::body::loose_limited(request, 8192, invalid_request).await {
        Ok(fields) => fields,
        Err(reply) => return reply,
    };
    let target = match super::body::text(&fields, "Target", invalid_request) {
        Ok(target) => target,
        Err(reply) => return reply,
    };
    let merge = match loose_bool(&fields, "Merge", invalid_request) {
        Ok(merge) => merge,
        Err(reply) => return reply,
    };
    if http.maintenance.is_none() {
        return fail(
            StatusCode::CONFLICT,
            "unavailable",
            "This server can't move.",
        );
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
    let found = blockers(&check, &peer.name, data_size(&http.data), merge);
    if let Some(first) = found.first() {
        return fail(StatusCode::CONFLICT, "blocked", first);
    }
    let state = Moving {
        target: peer.id.clone(),
        url: peer.url.clone(),
        ticket: move_ticket(http).await,
        merge,
    };
    {
        let mut moving = http.moving.lock().unwrap();
        if moving.is_some() {
            return fail(
                StatusCode::CONFLICT,
                "moving",
                "This server is already moving.",
            );
        }
        *moving = Some(state);
    }
    let _ = fs::remove_file(http.data.join(ISSUE));
    tokio::spawn(run_move(http.clone(), peer, merge));
    Response::builder()
        .status(StatusCode::ACCEPTED)
        .body(full(""))
        .unwrap()
}

/// The ticket a peer needs to reach this server through its tunnel, which Go
/// reads from the relay.
async fn move_ticket(http: &Http) -> String {
    match &http.tunnel {
        Some(tunnel) => tunnel.ticket().await.unwrap_or_default(),
        None => String::new(),
    }
}

/// Go's `runMove`: wait for clients to notice, seal, transfer, then stop.
async fn run_move(http: Arc<Http>, peer: PeerRecord, merge: bool) {
    sleep(HOLD).await;
    let Some(maintenance) = http.maintenance.as_ref() else {
        return;
    };
    let id = new_id();
    if let Err(err) = tokio::task::block_in_place(|| seal(&http, maintenance, &id, 0)) {
        failed(&http, &err);
        return;
    }
    // Go copies the folder once this server has exited. Copying it here needs the
    // journals written back first, or the copy could be torn.
    tokio::task::block_in_place(|| checkpoint(&http));
    match transfer(&http, &peer, merge).await {
        Ok(()) => {
            http.exit.send_replace(true);
        }
        Err(err) => {
            release(&http, &id);
            failed(&http, &err);
        }
    }
}

/// Seals the server, then waits for running work to finish. `own` is how much of
/// what's running is the caller itself, which would otherwise wait on its own
/// request.
fn seal(
    http: &Http,
    maintenance: &Maintenance,
    id: &str,
    own: u64,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    maintenance.seal(id)?;
    let deadline = Instant::now() + DRAIN_LIMIT;
    loop {
        match maintenance.settle(&http.state, own) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(err) => {
                release(http, id);
                return Err(err.into());
            }
        }
        if Instant::now() >= deadline {
            release(http, id);
            return Err("the server didn't finish its work in time".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn release(http: &Http, id: &str) {
    if let Some(maintenance) = http.maintenance.as_ref()
        && let Err(err) = maintenance.release(id)
    {
        eprintln!("resume after a failed move: {err}");
    }
}

fn checkpoint(http: &Http) {
    if let Err(err) = http.state.lock().unwrap().checkpoint() {
        eprintln!("checkpoint before a move: {err}");
    }
    let checked = http.auth.devices(|store| {
        store.checkpoint()?;
        Ok(())
    });
    if let Err(err) = checked {
        eprintln!("checkpoint before a move: {err}");
    }
}

/// A failed move leaves its reason where clients look for it.
fn failed(http: &Http, err: &dyn fmt::Display) {
    eprintln!("move failed: {err}");
    *http.moving.lock().unwrap() = None;
    if let Err(err) = write_private(&http.data.join(ISSUE), b"Couldn't move this server.") {
        eprintln!("record a failed move: {err}");
    }
}

/// Go's worker `transfer`: check the target again, pack the data, send it, and
/// commit. Anything that fails before the commit is answered with an abort.
async fn transfer(
    http: &Http,
    peer: &PeerRecord,
    merge: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let check = peer_request::<(), Check>(peer, Method::POST, "move/check", None).await?;
    if !check.empty && !merge {
        return Err("the target isn't empty".into());
    }
    let note = MoveNote {
        from: http.data.to_string_lossy().into_owned(),
        keys: move_keys(&http.data)?,
    };
    let path = http.data.join(NOTE);
    write_private(&path, &serde_json::to_vec(&note)?)?;
    let sent = async {
        let (sealed, sender) = tokio::task::block_in_place(|| seal_data(&http.data, &check.key))?;
        send(peer, sealed, sender, merge).await
    }
    .await;
    let _ = fs::remove_file(&path);
    if let Err(err) = sent {
        let _ = peer_request::<(), Value>(peer, Method::POST, "move/abort", None).await;
        return Err(err);
    }
    commit(peer, merge).await
}

/// Packs the data folder and seals it to the target. The sender's half of the
/// key travels back for the `X-Polymux-Seal` header.
fn seal_data(
    data: &Path,
    target: &str,
) -> Result<(Vec<u8>, String), Box<dyn std::error::Error + Send + Sync>> {
    let key = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new())
        .map_err(|_| "move key unavailable")?;
    let public = key
        .compute_public_key()
        .map_err(|_| "move key unavailable")?;
    let peer = URL_SAFE_NO_PAD.decode(target)?;
    let cipher = seal_cipher(key, &peer)?;
    let mut sealed = Sealer::new(cipher);
    pack(&mut sealed, data)?;
    sealed.frame(true)?;
    Ok((sealed.out, URL_SAFE_NO_PAD.encode(public.as_ref())))
}

/// Writes sealed frames; the last one is marked, so a cut-off stream can't pass
/// as complete. Go's `network.sealer`.
struct Sealer {
    out: Vec<u8>,
    cipher: LessSafeKey,
    data: Vec<u8>,
    count: u64,
}

impl Sealer {
    fn new(cipher: LessSafeKey) -> Self {
        Self {
            out: Vec::new(),
            cipher,
            data: Vec::new(),
            count: 0,
        }
    }

    fn frame(&mut self, last: bool) -> io::Result<()> {
        let nonce = frame_nonce(self.count);
        self.count += 1;
        let mark: &[u8] = if last { &[1] } else { &[0] };
        let mut sealed = std::mem::take(&mut self.data);
        self.cipher
            .seal_in_place_append_tag(nonce, Aad::from(mark), &mut sealed)
            .map_err(|_| io::Error::other("sealed frame failed"))?;
        self.out
            .extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        self.out.extend_from_slice(&sealed);
        Ok(())
    }
}

impl io::Write for Sealer {
    fn write(&mut self, mut chunk: &[u8]) -> io::Result<usize> {
        let written = chunk.len();
        while !chunk.is_empty() {
            let take = (SEAL_SIZE - self.data.len()).min(chunk.len());
            self.data.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
            if self.data.len() == SEAL_SIZE {
                self.frame(false)?;
            }
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn frame_nonce(count: u64) -> Nonce {
    let mut value = [0u8; 12];
    value[4..12].copy_from_slice(&count.to_be_bytes());
    Nonce::assume_unique_for_key(value)
}

/// Packs `root` as a gzipped tar through the sealer, leaving out what belongs to
/// this machine rather than the server. Go's `archive.Write`.
fn pack(sealer: &mut Sealer, root: &Path) -> io::Result<()> {
    let gz = GzEncoder::new(sealer, Compression::default());
    let mut tar = Builder::new(gz);
    walk(&mut tar, root, Path::new(""))?;
    tar.into_inner()?.finish()?;
    Ok(())
}

fn walk(tar: &mut Builder<GzEncoder<&mut Sealer>>, root: &Path, rel: &Path) -> io::Result<()> {
    let mut entries = fs::read_dir(root.join(rel))?.collect::<io::Result<Vec<_>>>()?;
    // Go walks in name order, and a deterministic archive is easier to compare.
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let child = rel.join(entry.file_name());
        let name = child.to_string_lossy().into_owned();
        let info = fs::symlink_metadata(entry.path())?;
        // The checkpoint wrote the journals back, so what is left of them carries
        // nothing a copy needs.
        if name.ends_with(".db-wal") || name.ends_with(".db-shm") {
            continue;
        }
        let mut header = Header::new_gnu();
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(
            info.modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_secs()),
        );
        header.set_mode(info.permissions().mode() & 0o777);
        if info.is_dir() {
            if LOCAL_ONLY.iter().any(|skip| *skip == name) {
                continue;
            }
            header.set_entry_type(EntryType::Directory);
            header.set_size(0);
            header.set_cksum();
            tar.append_data(&mut header, format!("{name}/"), io::empty())?;
            walk(tar, root, &child)?;
        } else if info.is_file() {
            if LOCAL_ONLY.iter().any(|skip| *skip == name) {
                continue;
            }
            header.set_entry_type(EntryType::Regular);
            header.set_size(info.len());
            header.set_cksum();
            tar.append_data(&mut header, &name, fs::File::open(entry.path())?)?;
        } else if info.is_symlink() {
            // A link that leaves the folder would make the copy unrestorable.
            let target = fs::read_link(entry.path())?;
            let inside = !target.is_absolute() && safe_rel_path(&rel.join(&target)).is_ok();
            if !inside {
                eprintln!("Skipping {name}: it links outside the data directory.");
                continue;
            }
            header.set_entry_type(EntryType::Symlink);
            header.set_size(0);
            header.set_link_name(&target)?;
            header.set_cksum();
            tar.append_data(&mut header, &name, io::empty())?;
        }
    }
    Ok(())
}

/// Streams a sealed copy to a peer, which keeps it aside until a commit.
async fn send(
    peer: &PeerRecord,
    sealed: Vec<u8>,
    sender: String,
    merge: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if !trusted(&peer.url) {
        return Err("no secure route to that server".into());
    }
    let url = format!(
        "{}/network/peer/move/receive",
        peer.url.trim_end_matches('/')
    );
    let mut request = patient_client()?
        .post(&url)
        .header("Content-Type", "application/octet-stream")
        .header("X-Polymux-Client", "polymux-kit")
        .header("Authorization", format!("Bearer {}", peer.token))
        .header(SEAL_HEADER, sender);
    if merge {
        request = request.header(MERGE_HEADER, "1");
    }
    let response = request.body(sealed).send().await?;
    let status = response.status();
    let _ = response.bytes().await;
    if !status.is_success() {
        return Err(format!("the target refused the data: HTTP {}", status.as_u16()).into());
    }
    Ok(())
}

/// Tells a peer to take over, or to take the data in. Past this it must never
/// serve; a retry covers a peer that is still answering its last request.
async fn commit(
    peer: &PeerRecord,
    merge: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let route = if merge {
        "move/commit?merge=1"
    } else {
        "move/commit"
    };
    let mut last = None;
    for attempt in 0..3 {
        match commit_once(peer, route).await {
            Ok(()) => return Ok(()),
            // A refusal means the peer will never take it, so a retry is pointless.
            Err(err) => {
                if err.starts_with("refused") {
                    return Err(err.into());
                }
                last = Some(err);
            }
        }
        if attempt < 2 {
            sleep(Duration::from_secs(2)).await;
        }
    }
    Err(last
        .unwrap_or_else(|| "the target didn't answer".to_owned())
        .into())
}

async fn commit_once(peer: &PeerRecord, route: &str) -> Result<(), String> {
    if !trusted(&peer.url) {
        return Err("no secure route to that server".to_owned());
    }
    let url = format!("{}/network/peer/{route}", peer.url.trim_end_matches('/'));
    let response = patient_client()
        .map_err(|err| err.to_string())?
        .post(&url)
        .header("X-Polymux-Client", "polymux-kit")
        .header("Authorization", format!("Bearer {}", peer.token))
        .send()
        .await
        .map_err(|err| err.to_string())?;
    let status = response.status();
    let _ = response.bytes().await;
    if status.is_success() {
        return Ok(());
    }
    if status.is_client_error() {
        return Err(format!(
            "refused: the target answered HTTP {}",
            status.as_u16()
        ));
    }
    Err(format!("the target answered HTTP {}", status.as_u16()))
}

/// A transfer takes as long as it takes, so only its own bound ends it.
fn patient_client() -> Result<reqwest::Client, Box<dyn std::error::Error + Send + Sync>> {
    Ok(reqwest::Client::builder()
        .timeout(DRAIN_LIMIT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// What lives outside the data folder. Off macOS these are files in it already.
fn move_keys(data: &Path) -> Result<Vec<MovedKey>, Box<dyn std::error::Error + Send + Sync>> {
    if !cfg!(target_os = "macos") || polymux_providers::keychain::file_backend() {
        return Ok(Vec::new());
    }
    let mut wanted = vec![
        MovedKey {
            service: VAULT_SERVICE.to_owned(),
            folder: "vault".to_owned(),
            suffix: "/password".to_owned(),
            value: String::new(),
        },
        MovedKey {
            service: HUB_SERVICE.to_owned(),
            folder: "plugins/hub/data".to_owned(),
            suffix: String::new(),
            value: String::new(),
        },
    ];
    for id in provider_keys(data)? {
        wanted.push(MovedKey {
            service: PROVIDER_SERVICE.to_owned(),
            folder: "provider-keys".to_owned(),
            suffix: format!("/{id}"),
            value: String::new(),
        });
    }
    let mut found = Vec::new();
    for mut key in wanted {
        let account = key_account(data, &key.folder, &key.suffix);
        let Some(value) = keychain_find(&key.service, &account)? else {
            continue;
        };
        key.value = value;
        found.push(key);
    }
    Ok(found)
}

/// Every account the provider list keeps a secret under: each connection, or the
/// provider itself in a list saved before connections.
fn provider_keys(data: &Path) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
    let store = polymux_settings::Store::open(&data.join("settings.json"))?;
    let mut ids = Vec::new();
    for provider in store.providers() {
        let connections = provider.connections.0.unwrap_or_default();
        if connections.is_empty() {
            ids.push(provider.id);
        }
        ids.extend(connections.into_iter().map(|connection| connection.id));
    }
    Ok(ids)
}

fn key_account(data: &Path, folder: &str, suffix: &str) -> String {
    let path = std::path::absolute(data.join(folder)).unwrap_or_else(|_| data.join(folder));
    let digest = ring::digest::digest(&ring::digest::SHA256, path.to_string_lossy().as_bytes());
    let hex: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{hex}{suffix}")
}

/// Reads one Keychain item. Go treats exit code 44 as "not there" and anything
/// else as a reason to stop, such as a locked Keychain.
fn keychain_find(
    service: &str,
    account: &str,
) -> Result<Option<String>, Box<dyn std::error::Error + Send + Sync>> {
    let output = std::process::Command::new(polymux_providers::keychain::security_bin())
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()?;
    if output.status.code() == Some(44) {
        return Ok(None);
    }
    if !output.status.success() {
        return Err(format!("read {service} from the Keychain").into());
    }
    Ok(Some(
        String::from_utf8_lossy(&output.stdout).trim().to_owned(),
    ))
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)?.write_all(bytes)
}

fn unhex(value: &str) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    polymux_providers::sha256::unhex(value)
        .ok_or_else(|| "that move carried an unreadable key".into())
}

/// POST /network/peer/merge, Go's `peerMerge`. A merge happens while the source
/// can still resume, and the answer waits for it: until then, nothing here has
/// changed.
pub(crate) async fn peer_merge(http: &Arc<Http>, self_id: &str) -> Response<Body> {
    let self_row = http
        .auth
        .devices(|store| Ok(store.device(self_id)?))
        .ok()
        .flatten();
    let peer = match self_row {
        Some(row) if !row.client.is_empty() => http
            .auth
            .devices(|store| Ok(store.peer(&row.client)?))
            .ok()
            .flatten(),
        _ => None,
    };
    let Some(peer) = peer else {
        return fail(
            StatusCode::CONFLICT,
            "unknown_device",
            "This server isn't linked.",
        );
    };
    let absorbed = tokio::task::block_in_place(|| absorb(http, &peer));
    match absorbed {
        Ok(()) => {
            // Bots and chats that arrived in the database only reach the running
            // server through a restart.
            let exit = http.exit.clone();
            tokio::spawn(async move {
                sleep(Duration::from_millis(200)).await;
                exit.send_replace(true);
            });
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(full(""))
                .unwrap()
        }
        Err(err) => {
            eprintln!("merge: {err}");
            let _ = fs::remove_dir_all(incoming_dir(&http.data));
            fail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "merge_failed",
                "Couldn't merge that server.",
            )
        }
    }
}

/// Takes in a copy that has arrived. Nothing before the database commit can be
/// seen by anyone, so a failure here leaves this server as it was and the source
/// free to resume.
fn absorb(http: &Http, peer: &PeerRecord) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let folder = incoming_dir(&http.data);
    let note: MoveNote = serde_json::from_slice(&fs::read(folder.join(NOTE))?)?;
    let found = read_imports(&folder, &note)?;
    let Some(maintenance) = http.maintenance.as_ref() else {
        return Err("this server can't take a move".into());
    };
    let id = new_id();
    // The commit request itself is running work, so it may be what's left.
    seal(http, maintenance, &id, 1)?;
    if let Err(err) = adopt_merge_folders(&folder, &http.data) {
        release(http, &id);
        return Err(err.into());
    }
    let source = folder.join("polymux.db").to_string_lossy().into_owned();
    let merged = http.state.lock().unwrap().merge(
        &source,
        &peer.name,
        &note.from,
        &http.data.to_string_lossy(),
    );
    if let Err(err) = merged {
        release(http, &id);
        return Err(err.into());
    }
    // Sealing lasts through a restart, and this one has nothing left to wait for.
    if let Err(err) = maintenance.finish() {
        eprintln!("finish a merge: {err}");
    }
    // The chats are in. What's left can't undo that, so a failure here is
    // reported, not returned.
    let issues = apply(http, found);
    if !issues.is_empty() {
        for issue in &issues {
            eprintln!("finish a merge: {issue}");
        }
        if let Err(err) = write_private(
            &http.data.join(ISSUE),
            b"Some keys from the merged server didn't arrive.",
        ) {
            eprintln!("record an incomplete merge: {err}");
        }
    }
    if let Err(err) = http.auth.devices(|store| Ok(store.absorb(&peer.id)?)) {
        eprintln!("finish a merge: {err}");
    }
    fs::remove_dir_all(&folder)?;
    Ok(())
}

/// Reads what a merge must decrypt with the other server's keys.
fn read_imports(
    folder: &Path,
    note: &MoveNote,
) -> Result<Imports, Box<dyn std::error::Error + Send + Sync>> {
    // The vault password is read up front as Go does, so a missing key stops the
    // merge before anything here changes.
    let vault_file = folder.join("vault").join(VAULT_FILE);
    let vault = if vault_file.exists() {
        let password = match note.key(VAULT_SERVICE, "/password") {
            Some(value) => unhex(value)?,
            None => vault_password(&folder.join("vault"))?,
        };
        Some((vault_file, String::from_utf8(password)?))
    } else {
        None
    };
    let source = Store::open_existing(&folder.join("polymux.db"))?;
    let credentials = CredentialStore::read_imports(&source, &folder.join("credentials"))?;
    let theirs = polymux_settings::Store::open(&folder.join("settings.json"))?;
    let (imported, _) =
        polymux_providers::migrate(&super::provider::CATALOGUE, &theirs.providers());
    let mut providers = Vec::new();
    let mut keys = BTreeMap::new();
    for provider in imported {
        for connection in provider.connections.0.iter().flatten() {
            if let Some(value) = note.key(PROVIDER_SERVICE, &format!("/{}", connection.id)) {
                keys.insert(connection.id.clone(), unhex(value)?);
            }
        }
        providers.push(provider);
    }
    Ok(Imports {
        vault,
        credentials: Some(credentials),
        providers,
        keys,
    })
}

fn vault_password(dir: &Path) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let keys: Box<dyn Keys> = if cfg!(target_os = "macos") {
        Box::new(polymux_vault::MacKeys {
            dir: dir.to_path_buf(),
            keychain: None,
        })
    } else {
        Box::new(polymux_vault::FileKeys {
            dir: dir.to_path_buf(),
            protection: "owner-only file",
        })
    };
    Ok(keys.load()?)
}

/// Saves what was decrypted under this server's own keys. This server's version
/// wins. One bad part mustn't cost the rest, so each failure is returned and the
/// others go on.
fn apply(http: &Http, found: Imports) -> Vec<String> {
    let mut failed = Vec::new();
    // This server's version wins; the other's newer edits and its entries join.
    if let Some((file, password)) = &found.vault
        && let Err(err) = http.vault.lock().unwrap().merge_file(file, password)
    {
        failed.push(format!("merge the vault: {err}"));
    }
    if let Some(imports) = found.credentials {
        let state = http.state.lock().unwrap();
        let mut secrets = http.secrets.lock().unwrap();
        if let Err(err) = secrets.apply_imports(&state, imports) {
            failed.push(err.to_string());
        }
    }
    let mut mine = http.settings.store.providers();
    let mut keys = Keychain::new(http.data.join("provider-keys"));
    let mut added = false;
    for provider in found.providers {
        // Another server's account-based provider joins the one this server has,
        // as more connections.
        let target = mine.iter().position(|candidate| {
            candidate.id == provider.id
                || (!standalone(&provider.kind) && candidate.kind == provider.kind)
        });
        let Some(target) = target else {
            let mut provider = provider;
            provider.order = mine.len() as i64;
            for connection in provider.connections.0.iter().flatten() {
                if let Some(key) = found.keys.get(&connection.id)
                    && let Err(err) = keys.set(&connection.id, key)
                {
                    failed.push(err);
                }
            }
            mine.push(provider);
            added = true;
            continue;
        };
        for connection in provider.connections.0.iter().flatten() {
            let known = mine[target]
                .connections
                .0
                .iter()
                .flatten()
                .any(|candidate| candidate.id == connection.id);
            if known {
                continue;
            }
            let mut connections = mine[target].connections.0.clone().unwrap_or_default();
            connections.push(connection.clone());
            mine[target].connections = GoList(Some(connections));
            added = true;
            if let Some(key) = found.keys.get(&connection.id)
                && let Err(err) = keys.set(&connection.id, key)
            {
                failed.push(err);
            }
        }
    }
    if added && let Err(err) = http.settings.save_providers(&mine) {
        failed.push(err.to_string());
    }
    failed
}
