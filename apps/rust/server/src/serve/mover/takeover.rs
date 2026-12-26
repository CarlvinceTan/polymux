use super::*;
use crate::serve::{Result, link_id, lock, network_api};
use polymux_store::DeviceStore;
use std::{
    ffi::CString,
    fs::File,
    process::{Command, Stdio},
};

#[derive(Serialize, Deserialize)]
struct Departing {
    id: String,
    owner: String,
}

fn regular(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(format!("not a regular file: {}", path.display()).into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn identity(data: &Path) -> Result<String> {
    if !data.symlink_metadata()?.is_dir()
        || !data.join("devices").symlink_metadata()?.is_dir()
        || !regular(&data.join("devices/identity.ed25519"))?
    {
        return Err("missing move identity".into());
    }
    link_id(data)
}

fn validate(folder: &Path) -> Result<String> {
    let id = identity(folder)?;
    for name in [
        "polymux.db",
        "devices/pairing.db",
        "devices/local-token",
        NOTE,
    ] {
        if !regular(&folder.join(name))? {
            return Err(format!("missing move file: {name}").into());
        }
    }
    for name in ["maintenance", ".move-unknown", ".move-seal"] {
        if regular(&folder.join(name))? {
            return Err("unexpected pending state in move".into());
        }
    }
    network_api::verify_copy(folder)?;
    let mut pairs = DeviceStore::open(&folder.join("devices/pairing.db"))?;
    let (cert, key) = pairs.identity()?;
    crate::tls::open(&cert, &key)?;
    let host = pairs.host(folder);
    if !pairs
        .device(&host)?
        .is_some_and(|pair| !pair.is_peer() && pair.agent == "local")
    {
        return Err("invalid move owner".into());
    }
    let store = Store::open_existing(&folder.join("polymux.db"))?;
    store.version()?;
    store.has_thread("")?;
    store.plugins()?;
    note(folder)?;
    Ok(id)
}

fn note(folder: &Path) -> Result<MoveNote> {
    let note: MoveNote = serde_json::from_slice(&fs::read(folder.join(NOTE))?)?;
    if !Path::new(&note.from).is_absolute() {
        return Err("missing move origin".into());
    }
    for key in &note.keys {
        let known = match (key.service.as_str(), key.folder.as_str()) {
            (VAULT_SERVICE, "vault") => key.suffix == "/password",
            (PROVIDER_SERVICE, "provider-keys") => key.suffix.strip_prefix('/').is_some_and(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            }),
            _ => false,
        };
        if !known || key.value.is_empty() || !key.value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid moved key".into());
        }
        if !cfg!(target_os = "macos") || polymux_providers::keychain::file_backend() {
            return Err("this server cannot restore Keychain items".into());
        }
    }
    Ok(note)
}

fn sync_tree(folder: &Path, sync: &impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path(), sync)?;
        } else if kind.is_file() {
            sync(&entry.path())?;
        } else if !kind.is_symlink() {
            return Err(io::Error::other("invalid staged file"));
        }
    }
    sync(folder)
}

#[cfg(unix)]
fn sync_path(path: &Path) -> io::Result<()> {
    crate::sys::open(
        fs::OpenOptions::new().read(true),
        path,
        crate::sys::O_NOFOLLOW,
    )?
    .sync_all()
}

/// Windows flushes only through a writable handle, which a folder never has.
#[cfg(windows)]
fn sync_path(path: &Path) -> io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        return crate::sys::sync_dir(path);
    }
    crate::sys::open(
        fs::OpenOptions::new().write(true),
        path,
        crate::sys::O_NOFOLLOW,
    )?
    .sync_all()
}

pub(in crate::serve) fn recover(data: &Path) -> Result<()> {
    if regular(&data.join(".move-unknown"))?
        || regular(&data.join(".ready"))?
        || regular(&incoming_dir(data).join(".ready"))?
    {
        return Ok(());
    }
    let seal = data.join(".move-seal");
    let marker = data.join("maintenance");
    if regular(&seal)? {
        if regular(&marker)? {
            if crate::sys::path_id(&seal)? != crate::sys::path_id(&marker)? {
                return Err("unrelated maintenance marker during move recovery".into());
            }
            fs::remove_file(marker)?;
            sync_path(data)?;
        }
        fs::remove_file(seal)?;
        sync_path(data)?;
    }
    // Older senders could leave a note behind. Never follow a link or remove
    // the only copy of a pending destination's keys.
    if regular(&data.join(NOTE))? {
        fs::remove_file(data.join(NOTE))?;
        sync_path(data)?;
    }
    Ok(())
}

#[derive(Debug)]
pub(in crate::serve) struct Published(io::Error);

impl fmt::Display for Published {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "move published but sync failed: {}", self.0)
    }
}

impl std::error::Error for Published {}

fn publish(folder: &Path, leaving: &Departing) -> Result<()> {
    publish_with(folder, leaving, &sync_path)
}

fn publish_with(
    folder: &Path,
    leaving: &Departing,
    sync: &impl Fn(&Path) -> io::Result<()>,
) -> Result<()> {
    let parent = folder.parent().ok_or("missing staging parent")?;
    sync_tree(folder, sync)?;
    sync(parent)?;
    let temp = folder.join(format!(".ready-{}", new_id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    serde_json::to_writer(&mut file, leaving)?;
    file.sync_all()?;
    #[cfg(all(test, unix))]
    tests::crash("before-publication");
    fs::rename(temp, folder.join(".ready"))?;
    #[cfg(all(test, unix))]
    tests::crash("published");
    sync(folder).and_then(|_| sync(parent)).map_err(Published)?;
    Ok(())
}

pub(super) fn commit_copy(http: &Http, caller: &str) -> Result<()> {
    let folder = incoming_dir(&http.data);
    if !network_api::is_empty(http) || regular(&folder.join(".ready"))? {
        return Err("destination no longer available".into());
    }
    let source = validate(&folder)?;
    let owner = http.auth.devices(|pairs| {
        let peer = pairs.device(caller)?.ok_or("unknown move peer")?;
        if !peer.is_peer() || peer.client != source || source == http.server_id {
            return Err("wrong move peer".into());
        }
        let host = pairs.host(&http.data);
        Ok(pairs.device(&host)?.ok_or("missing host")?.client)
    })?;
    publish(
        &folder,
        &Departing {
            id: http.server_id.clone(),
            owner,
        },
    )
}

// Exchange both names in one operation. A crash leaves the ready marker on
// exactly one side, and both sets of directory locks stay attached to their data.
#[cfg(windows)]
fn exchange(_data: &Path, _incoming: &Path) -> Result<()> {
    // Windows has no atomic swap of two folders, and two renames could leave the
    // profile half moved, so a move onto this server fails closed.
    Err("moving a profile onto this server is not supported on Windows yet".into())
}

#[cfg(unix)]
fn exchange(data: &Path, incoming: &Path) -> Result<()> {
    let a = CString::new(data.as_os_str().as_encoded_bytes())?;
    let b = CString::new(incoming.as_os_str().as_encoded_bytes())?;
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
    #[cfg(target_os = "linux")]
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error().into());
    }
    crate::sys::sync_dir(data.parent().ok_or("missing profile parent")?)?;
    Ok(())
}

pub(in crate::serve) fn activate(data: &Path, key_root: &Path) -> Result<Option<(File, File)>> {
    let incoming = incoming_dir(data);
    let ready = data.join(".ready");
    let settling = regular(&ready)?;
    let mut locks = None;
    if incoming.try_exists()? {
        if !incoming.symlink_metadata()?.is_dir() {
            return Err("invalid incoming directory".into());
        }
        let committed = regular(&incoming.join(".ready"))?;
        if !settling && !committed {
            let _server = lock(&incoming.join(".server.lock"), "incoming server in use")?;
            fs::remove_dir_all(incoming)?;
            return Ok(None);
        }
        if settling && committed {
            return Err("conflicting move markers".into());
        }
        if committed {
            if regular(&incoming.join(".relocated"))? {
                return Err("incoming server already relocated".into());
            }
            locks = Some((
                lock(&incoming.join(".move.lock"), "move in progress")?,
                lock(&incoming.join(".server.lock"), "incoming server in use")?,
            ));
            let bytes = fs::read(incoming.join(".ready"))?;
            let leaving: Departing = if bytes.is_empty() {
                // Go publishes an empty marker and records the outgoing host at startup.
                let mut pairs = DeviceStore::open(&data.join("devices/pairing.db"))?;
                let host = pairs.host(data);
                let leaving = Departing {
                    id: identity(data)?,
                    owner: pairs.device(&host)?.ok_or("missing outgoing host")?.client,
                };
                publish(&incoming, &leaving)?;
                leaving
            } else {
                serde_json::from_slice(&bytes)?
            };
            if identity(data)? != leaving.id || validate(&incoming)? == leaving.id {
                return Err("move identity mismatch".into());
            }
            crate::octet::prompt::require_clear(&incoming)?;
            exchange(data, &incoming)?;
            #[cfg(all(test, unix))]
            tests::crash("exchanged");
        }
    } else if !settling {
        return Ok(None);
    }
    let leaving: Departing = serde_json::from_slice(&fs::read(&ready)?)?;
    if leaving.id.is_empty()
        || identity(data)? == leaving.id
        || (incoming.try_exists()? && identity(&incoming)? != leaving.id)
    {
        return Err("wrong replaced profile".into());
    }
    let relocated = regular(&data.join(".relocated"))?;
    if regular(&data.join(NOTE))? {
        validate(data)?;
        let note = note(data)?;
        for key in note.keys {
            let account = key_account(key_root, &key.folder, &key.suffix);
            let mut command = Command::new(polymux_providers::keychain::security_bin())
                .arg("-i")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            writeln!(
                command.stdin.take().ok_or("missing Keychain input")?,
                "add-generic-password -U -s {} -a \"{account}\" -w \"{}\"",
                key.service,
                key.value
            )?;
            if !command.wait()?.success() {
                return Err("restore moved key failed".into());
            }
        }
        Store::open_existing(&data.join("polymux.db"))?.rebase_move(
            &leaving.id,
            &note.from,
            &data.to_string_lossy(),
        )?;
        #[cfg(all(test, unix))]
        tests::crash("rebased");
        DeviceStore::open(&data.join("devices/pairing.db"))?.rehome(
            data,
            &leaving.owner,
            &leaving.id,
        )?;
        #[cfg(all(test, unix))]
        tests::crash("rehomed");
        write_private(&data.join(".relocated"), b"")?;
        sync_path(&data.join(".relocated"))?;
        sync_path(data)?;
        fs::remove_file(data.join(NOTE))?;
        #[cfg(all(test, unix))]
        tests::crash("settled");
    } else if !relocated {
        return Err("missing takeover note".into());
    }
    sync_path(data)?;
    Store::open_existing(&data.join("polymux.db"))?.finish_rebase()?;
    Ok(locks)
}

pub(in crate::serve) fn finish_copy(data: &Path) -> Result<()> {
    if regular(&data.join(".ready"))? {
        let incoming = incoming_dir(data);
        let _old = if incoming.try_exists()? {
            Some(lock(
                &incoming.join(".server.lock"),
                "replaced server in use",
            )?)
        } else {
            None
        };
        fs::remove_file(data.join(".ready"))?;
        crate::sys::sync_dir(data)?;
        #[cfg(all(test, unix))]
        tests::crash("finalizing");
        if incoming.try_exists()? {
            fs::remove_dir_all(incoming)?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    struct Profile(PathBuf);

    impl Profile {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("polymux-takeover-{}", new_id()));
            fs::create_dir(&root).unwrap();
            Self(crate::sys::canonicalize(&root).unwrap())
        }
    }

    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn stage(data: &Path, owner: &str) -> String {
        Store::open_locked(&data.join("polymux.db")).unwrap();
        let devices = data.join("devices");
        let mut pairs =
            DeviceStore::provision(&devices, || crate::tls::issue("localhost")).unwrap();
        pairs.local_token(&devices).unwrap();
        let host = pairs.host(data);
        pairs.claim(&host, owner).unwrap();
        link_id(data).unwrap()
    }

    const PHASE: &str = "POLYMUX_TEST_TAKEOVER_CHILD";

    pub(super) fn crash(point: &str) {
        if crate::serve::TAKEOVER_TEST.get() && std::env::var(PHASE).as_deref() == Ok(point) {
            fs::write("checkpoint", point).unwrap();
            // Skip Rust destructors, SQLite cleanup, and the test harness's normal exit.
            unsafe { libc::raise(libc::SIGKILL) };
            panic!("SIGKILL returned");
        }
    }

    fn child(profile: &Profile, phase: &str, killed: bool) {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "serve::mover::takeover::tests::takeover_child",
                "--nocapture",
            ])
            .current_dir(&profile.0)
            .env_clear()
            .env("HOME", &profile.0)
            .env("TMPDIR", profile.0.parent().unwrap())
            .env(PHASE, phase)
            .output()
            .unwrap();
        if killed {
            assert_eq!(
                output.status.signal(),
                Some(libc::SIGKILL),
                "{phase}: {output:?}"
            );
        } else {
            assert!(output.status.success(), "{phase}: {output:?}");
        }
        let checkpoint = profile.0.join("checkpoint");
        assert_eq!(fs::read_to_string(&checkpoint).unwrap(), phase);
        fs::remove_file(checkpoint).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn takeover_child() {
        let Ok(phase) = std::env::var(PHASE) else {
            return;
        };
        let root = crate::sys::canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert_eq!(
            root.parent().unwrap(),
            crate::sys::canonicalize(std::env::temp_dir()).unwrap()
        );
        assert!(
            root.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("polymux-takeover-")
        );
        crate::serve::TAKEOVER_TEST.set(true);
        let data = root.join("data");
        if !matches!(phase.as_str(), "restart" | "guarded") {
            let _moving = lock(&data.join(".move.lock"), "busy").unwrap();
            let _server = lock(&data.join(".server.lock"), "busy").unwrap();
            let id = new_id();
            let maintenance = Maintenance::open(data.join("maintenance"), None).unwrap();
            maintenance.seal(&id).unwrap();
            crash("source-sealed");
            let original = identity(&data).unwrap();
            if phase == "unknown" {
                commit_guard(&data, &id, &original, "destination", false).unwrap();
                crash("unknown");
            }
            publish(
                &incoming_dir(&data),
                &Departing {
                    id: original,
                    owner: "here".into(),
                },
            )
            .unwrap();
            crash("durable");
        }
        let args = [
            "--data".into(),
            data.into_os_string(),
            "--octet-worker".into(),
            "unused".into(),
            "--no-tunnel".into(),
            "--no-mdns".into(),
        ];
        let result = crate::serve::run(args.into_iter()).await;
        if phase == "guarded" {
            let err = result.unwrap_err();
            assert!(err.to_string().contains(".move-unknown"), "{err}");
        } else {
            result.unwrap();
            assert_eq!(phase, "restart", "missed crash boundary");
        }
        fs::write("checkpoint", phase).unwrap();
    }

    #[test]
    fn takeover_survives_process_death_and_two_restarts() {
        for point in [
            "before-publication",
            "published",
            "durable",
            "exchanged",
            "rebased",
            "rehomed",
            "settled",
            "finalizing",
        ] {
            let profile = Profile::new();
            let data = profile.0.join("data");
            let incoming = incoming_dir(&data);
            let original = stage(&data, "here");
            let moved = stage(&incoming, "there");
            let from = profile.0.to_str().unwrap();
            let name = "图.png";
            for (root, label) in [(&data, "original"), (&incoming, "moved")] {
                let path = if root == &data {
                    data.join(name)
                } else {
                    profile.0.join(name)
                };
                let record = polymux_store::Attachment {
                    id: "file".into(),
                    name: label.into(),
                    ..Default::default()
                };
                Store::open_existing(&root.join("polymux.db"))
                    .unwrap()
                    .insert_attachment(&record, path.to_str().unwrap())
                    .unwrap();
            }
            fs::write(
                incoming.join(NOTE),
                serde_json::to_vec(&serde_json::json!({"from":from, "keys":[]})).unwrap(),
            )
            .unwrap();
            child(&profile, point, true);
            let committed = point != "before-publication";
            for restart in 1..=2 {
                child(&profile, "restart", false);
                let expected = if committed { &moved } else { &original };
                assert_eq!(
                    &identity(&data).unwrap(),
                    expected,
                    "{point}: restart {restart}"
                );
                let store = Store::open_existing(&data.join("polymux.db")).unwrap();
                let (record, path) = store.attachment("file").unwrap();
                assert_eq!(record.name, if committed { "moved" } else { "original" });
                assert_eq!(
                    Path::new(&path),
                    data.join(name),
                    "{point}: rebase replayed"
                );
                let mut pairs = DeviceStore::open(&data.join("devices/pairing.db")).unwrap();
                let host = pairs.host(&data);
                assert_eq!(pairs.device(&host).unwrap().unwrap().client, "here");
                assert_eq!(data.join(".relocated").exists(), committed);
                assert!(!incoming.exists());
                for marker in [NOTE, ".ready", "maintenance", ".move-seal"] {
                    assert!(!data.join(marker).exists(), "{point}: {marker}");
                }
            }
        }
    }

    #[test]
    fn precommit_source_resumes_after_process_death() {
        let profile = Profile::new();
        let data = profile.0.join("data");
        let original = stage(&data, "here");
        child(&profile, "source-sealed", true);
        assert!(data.join("maintenance").is_file());
        for _ in 0..2 {
            child(&profile, "restart", false);
            assert_eq!(identity(&data).unwrap(), original);
            assert!(!data.join("maintenance").exists());
            assert!(!data.join(".move-seal").exists());
        }
    }

    #[test]
    fn unknown_source_cannot_resume_after_process_death() {
        let profile = Profile::new();
        let data = profile.0.join("data");
        let original = stage(&data, "here");
        child(&profile, "unknown", true);
        let guard = fs::read(data.join(".move-unknown")).unwrap();
        let seal = fs::read(data.join("maintenance")).unwrap();
        let record: Value = serde_json::from_slice(&guard).unwrap();
        assert_eq!(record["source"], original);
        assert_eq!(record["move"], std::str::from_utf8(&seal).unwrap());
        for _ in 0..2 {
            child(&profile, "guarded", false);
            assert_eq!(fs::read(data.join(".move-unknown")).unwrap(), guard);
            assert_eq!(fs::read(data.join("maintenance")).unwrap(), seal);
            assert_eq!(identity(&data).unwrap(), original);
        }
    }

    #[test]
    fn publication_syncs_children_first_and_preserves_uncertain_commit() {
        let profile = Profile::new();
        let incoming = profile.0.join("data.incoming");
        let nested = incoming.join("devices");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("pairing.db");
        fs::write(&file, b"fixture").unwrap();
        let leaving = Departing {
            id: new_id(),
            owner: String::new(),
        };
        for failed in [&file, &nested, &incoming, &profile.0] {
            let result = publish_with(&incoming, &leaving, &|path| {
                if path == failed {
                    Err(io::Error::other("sync failed"))
                } else {
                    Ok(())
                }
            });
            assert!(result.is_err());
            assert!(!incoming.join(".ready").exists());
        }
        let synced = std::cell::RefCell::new(Vec::new());
        let result = publish_with(&incoming, &leaving, &|path| {
            synced.borrow_mut().push(path.to_owned());
            if incoming.join(".ready").exists() {
                Err(io::Error::other("sync after publication failed"))
            } else {
                Ok(())
            }
        });
        assert!(result.unwrap_err().is::<Published>());
        assert!(incoming.join(".ready").exists());
        assert_eq!(
            synced.into_inner(),
            [file, nested, incoming.clone(), profile.0.clone(), incoming]
        );
    }

    #[test]
    fn only_a_definitive_first_refusal_allows_resuming() {
        let profile = Profile::new();
        let guard = commit_guard(&profile.0, "run", "left", "right", true).unwrap();
        let record: Value = serde_json::from_slice(&fs::read(&guard).unwrap()).unwrap();
        assert_eq!(
            record,
            serde_json::json!({"move":"run","source":"left","target":"right","merge":true})
        );
        assert!(!refused(&guard, 0, Outcome::Unknown).unwrap());
        assert!(!refused(&guard, 1, Outcome::Refused).unwrap());
        assert!(guard.exists());
        assert!(refused(&guard, 0, Outcome::Refused).unwrap());
        assert!(!guard.exists());
    }

    #[tokio::test]
    async fn uncertain_publication_returns_no_receipt_and_requests_recovery() {
        let (exit, mut stopped) = tokio::sync::watch::channel(crate::serve::Exit::Stop);
        let reply = recover_reply(exit);
        assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(reply.headers().get(ACK).is_none());
        tokio::time::timeout(Duration::from_secs(3), stopped.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(*stopped.borrow(), crate::serve::Exit::Stop));
    }

    #[test]
    fn commit_requires_exact_status_and_the_destination_receipt() {
        let profile = Profile::new();
        let id = new_id();
        let stage = Stage::new(&profile.0, "peer", &id, false).unwrap();
        let classify =
            |status, headers: &hyper::HeaderMap| outcome(status, headers, &id, &stage.receipt);
        for code in [200, 201, 204, 400, 401, 404, 409, 422, 503] {
            assert_eq!(
                classify(
                    StatusCode::from_u16(code).unwrap(),
                    &hyper::HeaderMap::new()
                ),
                Outcome::Unknown
            );
        }
        let response = |name: &str| stage.acknowledge(Response::new(full("")), name);
        let success = response("committed");
        let refusal = response("refused");
        assert_eq!(
            classify(StatusCode::NO_CONTENT, success.headers()),
            Outcome::Committed
        );
        assert_eq!(
            classify(StatusCode::CONFLICT, refusal.headers()),
            Outcome::Refused
        );
        assert_eq!(
            classify(StatusCode::OK, success.headers()),
            Outcome::Unknown
        );
        assert_eq!(
            classify(StatusCode::NO_CONTENT, response("staged").headers()),
            Outcome::Unknown
        );
        assert_eq!(
            classify(StatusCode::CONFLICT, success.headers()),
            Outcome::Unknown
        );
        assert_eq!(
            classify(StatusCode::SERVICE_UNAVAILABLE, refusal.headers()),
            Outcome::Unknown
        );
        assert_eq!(
            outcome(
                StatusCode::NO_CONTENT,
                success.headers(),
                &new_id(),
                &stage.receipt
            ),
            Outcome::Unknown
        );
        assert_eq!(
            outcome(StatusCode::CONFLICT, refusal.headers(), &id, &new_id()),
            Outcome::Unknown
        );
        let mut duplicate = success.headers().clone();
        duplicate.append(ACK, refusal.headers()[ACK].clone());
        assert_eq!(
            classify(StatusCode::NO_CONTENT, &duplicate),
            Outcome::Unknown
        );
        let legacy = Stage::new(&profile.0, "peer", "", false).unwrap();
        assert!(
            legacy
                .acknowledge(Response::new(full("")), "committed")
                .headers()
                .get(ACK)
                .is_none()
        );
    }

    #[test]
    fn unavailable_legacy_commit_only_releases_its_unpublished_stage() {
        let profile = Profile::new();
        let folder = profile.0.join("data.incoming");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join(NOTE), b"fixture").unwrap();
        let mut slot = Some(Stage::new(&folder, "peer", &new_id(), true).unwrap());
        refuse_unavailable(&mut slot, &folder, "peer", "", true).unwrap();
        assert!(slot.is_some() && folder.join(NOTE).exists());
        slot = Some(Stage::new(&folder, "peer", "", true).unwrap());
        for (caller, merge) in [("other", true), ("peer", false)] {
            refuse_unavailable(&mut slot, &folder, caller, "", merge).unwrap();
            assert!(slot.is_some() && folder.join(NOTE).exists());
        }
        fs::write(folder.join(".ready"), b"").unwrap();
        assert!(refuse_unavailable(&mut slot, &folder, "peer", "", true).is_err());
        assert!(slot.is_some() && folder.join(NOTE).exists());
        fs::remove_file(folder.join(".ready")).unwrap();
        let reply = refuse_unavailable(&mut slot, &folder, "peer", "", true).unwrap();
        assert_eq!(reply.status(), StatusCode::CONFLICT);
        assert!(reply.headers().get(ACK).is_none());
        assert!(slot.is_none() && !folder.exists());
    }

    #[test]
    fn refusal_only_cleans_its_own_unpublished_copy() {
        let profile = Profile::new();
        let folder = profile.0.join("data.incoming");
        fs::create_dir(&folder).unwrap();
        let id = new_id();
        let stage = Stage::new(&folder, "peer", &id, false).unwrap();
        fs::write(folder.join(NOTE), b"fixture").unwrap();
        assert!(discard(&folder, &stage, "other", &id).is_err());
        assert!(discard(&folder, &stage, "peer", &new_id()).is_err());
        assert!(!stage.matches(&folder, "peer", &id, true));
        fs::write(folder.join(".ready"), b"").unwrap();
        assert!(discard(&folder, &stage, "peer", &id).is_err());
        assert!(folder.join(NOTE).exists());
        fs::remove_file(folder.join(".ready")).unwrap();
        let other = profile.0.join("other");
        fs::create_dir(&other).unwrap();
        assert!(discard(&other, &stage, "peer", &id).is_err());
        assert!(other.exists());
        discard(&folder, &stage, "peer", &id).unwrap();
        assert!(!folder.exists());
    }

    #[test]
    fn retired_source_cannot_boot_as_a_new_profile() {
        let profile = Profile::new();
        let data = profile.0.join("data");
        fs::create_dir(&data).unwrap();
        let record = br#"{"source":"left","target":"right","merge":false}"#;
        fs::write(data.join(".move-unknown"), record).unwrap();
        crate::serve::guard_retirement(&data).unwrap();
        assert!(crate::serve::check_retirement(&data).is_err());
        fs::rename(&data, profile.0.join("data.moved-test")).unwrap();
        assert!(crate::serve::check_retirement(&data).is_err());
        assert!(!data.exists());
        assert_eq!(fs::read(profile.0.join("data.retired")).unwrap(), record);
    }

    #[test]
    fn recovery_only_releases_owned_uncommitted_seals() {
        for pending in ["", "source", "target", "unrelated"] {
            let profile = Profile::new();
            let data = profile.0.join("data");
            fs::create_dir(&data).unwrap();
            let marker = data.join("maintenance");
            let id = new_id();
            Maintenance::open(marker.clone(), None)
                .unwrap()
                .seal(&id)
                .unwrap();
            match pending {
                "source" => fs::write(data.join(".move-unknown"), b"pending").unwrap(),
                "target" => {
                    fs::create_dir(incoming_dir(&data)).unwrap();
                    fs::write(incoming_dir(&data).join(".ready"), b"").unwrap();
                }
                "unrelated" => {
                    fs::remove_file(&marker).unwrap();
                    fs::write(&marker, &id).unwrap();
                }
                _ => {}
            }
            assert_eq!(recover(&data).is_err(), pending == "unrelated");
            let reopened = Maintenance::open(marker, None).unwrap();
            assert_eq!(reopened.running(), pending.is_empty());
        }
    }

    #[test]
    fn archive_contains_only_the_in_memory_note() {
        use std::io::Read;
        let profile = Profile::new();
        let data = profile.0.join("data");
        fs::create_dir(&data).unwrap();
        let path = data.join(NOTE);
        fs::write(&path, b"old").unwrap();
        let mut output = Vec::new();
        pack(&mut output, &data, b"current").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"old");
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(output.as_slice()));
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().as_ref(), Path::new(NOTE));
        assert_eq!(entry.header().mode().unwrap(), 0o600);
        let mut content = String::new();
        entry.read_to_string(&mut content).unwrap();
        assert_eq!(content, "current");
        assert!(entries.next().is_none());
        recover(&data).unwrap();
        assert!(!path.exists());
        std::os::unix::fs::symlink("../elsewhere", &path).unwrap();
        assert!(recover(&data).is_err());
        assert!(path.is_symlink());
    }

    #[test]
    fn invalid_or_uncommitted_copy_never_replaces_live_data() {
        let profile = Profile::new();
        let data = profile.0.join("data");
        let incoming = incoming_dir(&data);
        let original = stage(&data, "owner");
        fs::create_dir(&incoming).unwrap();
        activate(&data, &data).unwrap();
        assert!(!incoming.exists());
        fs::create_dir(&incoming).unwrap();
        fs::write(incoming.join(".ready"), b"bad").unwrap();
        assert!(activate(&data, &data).is_err());
        assert_eq!(identity(&data).unwrap(), original);
        assert!(incoming.join(".ready").exists());
    }

    #[test]
    fn committed_copy_resumes_after_exchange_and_keeps_the_local_owner() {
        let profile = Profile::new();
        let data = profile.0.join("data");
        let incoming = incoming_dir(&data);
        let original = stage(&data, "here");
        let source = stage(&incoming, "there");
        fs::write(incoming.join(".ready"), b"").unwrap();
        assert!(activate(&data, &data).is_err(), "missing move note");
        assert_eq!(identity(&data).unwrap(), original);
        fs::write(incoming.join(NOTE), br#"{"from":"/old","keys":null}"#).unwrap();
        let locks = activate(&data, &data).unwrap().unwrap();
        assert!(lock(&data.join(".server.lock"), "busy").is_err());
        assert_eq!(identity(&incoming).unwrap(), original);
        drop(locks);
        // A restart after exchange, before the new server was ready.
        assert!(activate(&data, &data).unwrap().is_none());
        assert_eq!(identity(&data).unwrap(), source);
        let mut pairs = DeviceStore::open(&data.join("devices/pairing.db")).unwrap();
        let host = pairs.host(&data);
        assert_eq!(pairs.device(&host).unwrap().unwrap().client, "here");
        finish_copy(&data).unwrap();
        assert!(!incoming.exists());
        assert!(!data.join(".ready").exists());
        assert!(!data.join(NOTE).exists());
        assert!(data.join(".relocated").exists());
    }

    #[test]
    fn interruption_before_settlement_preserves_both_profiles_for_retry() {
        let profile = Profile::new();
        let data = profile.0.join("data");
        let incoming = incoming_dir(&data);
        let id = stage(&data, "here");
        let source = stage(&incoming, "there");
        publish(
            &incoming,
            &Departing {
                id: id.clone(),
                owner: "here".into(),
            },
        )
        .unwrap();
        fs::write(incoming.join(NOTE), b"invalid").unwrap();
        exchange(&data, &incoming).unwrap();
        assert!(activate(&data, &data).is_err());
        assert_eq!(identity(&incoming).unwrap(), id);
        assert_eq!(identity(&data).unwrap(), source);
        fs::write(data.join(NOTE), br#"{"from":"/old","keys":[]}"#).unwrap();
        activate(&data, &data).unwrap();
        finish_copy(&data).unwrap();
        assert_eq!(identity(&data).unwrap(), source);
        assert!(!incoming.exists());
    }
}
