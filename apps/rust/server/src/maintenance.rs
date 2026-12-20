use crate::{Body, State, fail, full, response, serve::BUILD};
use http_body_util::{BodyExt, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::Mutex,
};
use tokio::sync::watch;

mod receipt;
use receipt::Receipt;

pub(crate) const UPDATE_ENV: &str = "POLYMUX_FIXTURE_UPDATE_ID";
const RECEIPT_FILE: &str = ".activation-receipt";

#[cfg(target_os = "macos")]
pub(crate) fn verify_receipt(data: &std::path::Path, id: &str) -> io::Result<()> {
    if receipt::matches(&data.join(RECEIPT_FILE), id)? {
        Ok(())
    } else {
        Err(io::Error::other(
            "disposable candidate has no matching activation receipt",
        ))
    }
}

pub(crate) struct Maintenance {
    marker: PathBuf,
    receipt: Option<Receipt>,
    inner: Mutex<Admission>,
    changes: watch::Sender<Phase>,
    instance: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Running,
    Draining,
    Ready,
}

struct Admission {
    id: Option<Vec<u8>>,
    phase: Phase,
    active: u64,
    inherited: bool,
    activation_pending: bool,
}

/// Commands that left their turn to run in the background; an update waits for them as for the turn that started them (Go's `admission.fork`).
static DETACHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn detached() -> u64 {
    DETACHED.load(std::sync::atomic::Ordering::SeqCst)
}

pub(crate) struct Fork;

impl Fork {
    pub(crate) fn new() -> Self {
        DETACHED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Fork
    }
}

impl Drop for Fork {
    fn drop(&mut self) {
        DETACHED.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) struct Permit<'a>(&'a Maintenance);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.inner.lock().unwrap().active -= 1;
    }
}

impl Maintenance {
    pub(crate) fn open(marker: PathBuf, bound_update: Option<String>) -> io::Result<Self> {
        let id = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&marker)
        {
            Ok(file) => {
                if !file.metadata()?.is_file() {
                    return Err(io::Error::other("maintenance marker is not a regular file"));
                }
                let mut id = Vec::new();
                file.take(129).read_to_end(&mut id)?;
                if !(16..=128).contains(&id.len()) || std::str::from_utf8(&id).is_err() {
                    return Err(io::Error::other("invalid maintenance identity"));
                }
                Some(id)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        let (receipt, activation_pending) = if let Some(bound) = bound_update {
            let (receipt, pending) = Receipt::bind(&marker, bound, id.as_deref())?;
            (Some(receipt), pending)
        } else {
            (None, false)
        };
        let mut nonce = [0; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| io::Error::other("maintenance instance randomness unavailable"))?;
        let phase = if id.is_some() {
            Phase::Ready
        } else {
            Phase::Running
        };
        Ok(Self {
            marker,
            receipt,
            inner: Mutex::new(Admission {
                id,
                phase,
                active: 0,
                inherited: phase == Phase::Ready,
                activation_pending,
            }),
            changes: watch::Sender::new(phase),
            instance: nonce.iter().map(|byte| format!("{byte:02x}")).collect(),
        })
    }

    /// Go's `admission.snapshot().State == "running"`: a message sent now may steer a running turn.
    pub(crate) fn running(&self) -> bool {
        *self.changes.borrow() == Phase::Running
    }

    pub(crate) fn sealed(&self) -> bool {
        *self.changes.borrow() == Phase::Ready
    }

    pub(crate) fn changes(&self) -> watch::Receiver<Phase> {
        self.changes.subscribe()
    }

    pub(crate) fn claim<T>(
        &self,
        next: impl FnOnce() -> rusqlite::Result<Option<T>>,
    ) -> rusqlite::Result<Option<(T, Permit<'_>)>> {
        let mut admission = self.inner.lock().unwrap();
        if admission.phase != Phase::Running {
            return Ok(None);
        }
        Ok(next()?.map(|job| {
            admission.active += 1;
            (job, Permit(self))
        }))
    }

    pub(crate) fn write(&self) -> Option<Permit<'_>> {
        let mut admission = self.inner.lock().unwrap();
        if admission.phase == Phase::Ready {
            return None;
        }
        admission.active += 1;
        Some(Permit(self))
    }

    /// Admits one background fetch only while the server is running, as Go's
    /// `admission.start` does for a watch poll.
    pub(crate) fn admit(&self) -> Option<Permit<'_>> {
        let mut admission = self.inner.lock().unwrap();
        if admission.phase != Phase::Running {
            return None;
        }
        admission.active += 1;
        Some(Permit(self))
    }

    /// Counts one background job as active work whatever the phase, as Go's
    /// `admission.fork` does for a passkey ceremony.
    pub(crate) fn fork(&self) {
        self.inner.lock().unwrap().active += 1;
    }

    /// Ends the work `fork` counted.
    pub(crate) fn done(&self) {
        self.inner.lock().unwrap().active -= 1;
    }

    pub(crate) fn while_running<T>(&self, write: impl FnOnce() -> T) -> Option<T> {
        let admission = self.inner.lock().unwrap();
        (admission.phase == Phase::Running).then(write)
    }

    /// Seals the server for a move or a merge, as an update begins: new work is
    /// refused and the maintenance identity is published.
    pub(crate) fn seal(&self, id: &str) -> io::Result<()> {
        let mut admission = self.inner.lock().unwrap();
        if admission.phase != Phase::Running {
            return Err(io::Error::other("an update is in progress"));
        }
        self.begin(&mut admission, id, true)
    }

    /// Reports whether running work has finished. `own` is how much of it is the
    /// caller itself; once only that is left, the server stays sealed.
    pub(crate) fn settle(&self, store: &State, own: u64) -> io::Result<bool> {
        let blocked = store
            .lock()
            .unwrap()
            .maintenance_blocked()
            .map_err(io::Error::other)?;
        let mut admission = self.inner.lock().unwrap();
        if admission.active + detached() > own || blocked != 0 {
            return Ok(false);
        }
        if admission.phase != Phase::Ready {
            self.sync_parent()?;
            self.phase(&mut admission, Phase::Ready);
        }
        Ok(true)
    }

    /// Reopens the server after a move that didn't land.
    pub(crate) fn release(&self, id: &str) -> io::Result<()> {
        let mut admission = self.inner.lock().unwrap();
        if admission.id.as_deref() != Some(id.as_bytes()) {
            return Ok(());
        }
        match fs::remove_file(&self.marker) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        admission.id = None;
        admission.inherited = false;
        self.phase(&mut admission, Phase::Running);
        self.clear_move_link()?;
        self.sync_parent()
    }

    /// Keeps the server sealed after a merge has landed, and drops the marker so
    /// the next start runs instead of inheriting this admission.
    pub(crate) fn finish(&self) -> io::Result<()> {
        match fs::remove_file(&self.marker) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        self.clear_move_link()?;
        self.sync_parent()
    }

    fn clear_move_link(&self) -> io::Result<()> {
        match fs::remove_file(self.marker.with_file_name(".move-seal")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub(crate) fn status(&self) -> Value {
        self.inner.lock().unwrap().status(0)
    }

    fn phase(&self, admission: &mut Admission, phase: Phase) {
        admission.phase = phase;
        self.changes.send_replace(phase);
    }

    fn begin(&self, admission: &mut Admission, id: &str, moving: bool) -> io::Result<()> {
        let temp = self
            .marker
            .with_file_name(format!(".maintenance.{}", self.instance));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let published = file
            .write_all(id.as_bytes())
            .and_then(|_| file.sync_all())
            .and_then(|_| {
                if moving {
                    // Only this exact inode can be recovered as a move after a crash.
                    fs::hard_link(&temp, self.marker.with_file_name(".move-seal"))?;
                    self.sync_parent()?;
                }
                Ok(())
            })
            .and_then(|_| fs::hard_link(&temp, &self.marker));
        let _ = fs::remove_file(temp);
        published?;
        // Once published, a directory sync failure must leave claiming paused.
        admission.id = Some(id.as_bytes().to_vec());
        self.phase(admission, Phase::Draining);
        self.sync_parent()
    }

    fn sync_parent(&self) -> io::Result<()> {
        File::open(self.marker.parent().expect("marker has a directory"))?.sync_all()
    }

    fn report(&self, admission: &Admission, blocked: i64) -> Response<Body> {
        let mut value = admission.status(blocked);
        value["buildSHA"] = json!(BUILD);
        value["instance"] = json!(self.instance);
        response(
            StatusCode::OK,
            "application/json",
            full(format!("{value}\n")),
        )
    }
}

impl Admission {
    fn status(&self, blocked: i64) -> Value {
        json!({
            "state": match self.phase {
                Phase::Running => "running",
                Phase::Draining => "draining",
                Phase::Ready => "ready",
            },
            "active": self.active + detached(), "blocked": blocked,
        })
    }
}

impl Maintenance {
    pub(crate) async fn request(
        &self,
        request: Request<Incoming>,
        owner: bool,
        store: &State,
    ) -> Response<Body> {
        if !matches!(*request.method(), Method::GET | Method::HEAD | Method::POST) {
            let mut reply = response(
                StatusCode::METHOD_NOT_ALLOWED,
                "text/plain; charset=utf-8",
                full("Method Not Allowed\n"),
            );
            reply.headers_mut().insert(
                header::ALLOW,
                header::HeaderValue::from_static("GET, HEAD, POST"),
            );
            return reply;
        }
        let reply = if matches!(*request.method(), Method::GET | Method::HEAD) {
            self.report(&self.inner.lock().unwrap(), 0)
        } else if !owner {
            fail(
                StatusCode::FORBIDDEN,
                "owner_required",
                "Server updates require the owner credential.",
            )
        } else {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                #[serde(default)]
                id: String,
                #[serde(default)]
                action: String,
                #[serde(default)]
                instance: Option<String>,
            }
            let input = Limited::new(request.into_body(), 1 << 20)
                .collect()
                .await
                .ok()
                .and_then(|body| serde_json::from_slice::<Input>(&body.to_bytes()).ok());
            match input {
                None => fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Invalid JSON request.",
                ),
                Some(input) if !(16..=128).contains(&input.id.len()) => fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Supply a bounded update identity.",
                ),
                Some(input) => {
                    self.update(&input.id, &input.action, input.instance.as_deref(), store)
                }
            }
        };
        let mut reply = reply;
        reply.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        reply
    }

    fn update(
        &self,
        id: &str,
        action: &str,
        instance: Option<&str>,
        store: &State,
    ) -> Response<Body> {
        let mut admission = self.inner.lock().unwrap();
        if admission.id.is_none() {
            match action {
                "cancel" => return self.report(&admission, 0),
                "begin" => {
                    if self.begin(&mut admission, id, false).is_err() {
                        return fail(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "internal",
                            "Could not persist the maintenance marker.",
                        );
                    }
                    return self.report(&admission, 0);
                }
                _ => {}
            }
        }
        if admission.id.as_deref() != Some(id.as_bytes()) {
            return fail(
                StatusCode::CONFLICT,
                "update_changed",
                "The update owner or server process changed. No restart is safe.",
            );
        }
        match action {
            "seal" | "confirm" => {
                let Ok(blocked) = store.lock().unwrap().maintenance_blocked() else {
                    return fail(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
                        "Could not verify maintenance readiness.",
                    );
                };
                if action == "seal" && admission.active + detached() == 0 && blocked == 0 {
                    if admission.phase != Phase::Ready && self.sync_parent().is_err() {
                        return fail(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "internal",
                            "Could not persist the maintenance marker.",
                        );
                    }
                    self.phase(&mut admission, Phase::Ready);
                }
                return self.report(&admission, blocked);
            }
            // A legacy CLI can cancel after a successful begin on this instance.
            "begin" if admission.inherited => {
                return fail(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unsupported",
                    "This candidate is already sealed.",
                );
            }
            "begin" => {
                if self.sync_parent().is_err() {
                    return fail(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
                        "Could not persist the maintenance marker.",
                    );
                }
                return self.report(&admission, 0);
            }
            "cancel" if admission.activation_pending => {
                return fail(
                    StatusCode::CONFLICT,
                    "update_changed",
                    "A bound candidate requires verified activation.",
                );
            }
            "cancel" => {}
            "activate-fixture"
                if cfg!(target_os = "macos")
                    && std::env::var("POLYMUX_RUST_HOST_FIXTURE").as_deref() == Ok("1") =>
            {
                if instance != Some(&self.instance)
                    || !admission.inherited
                    || admission.phase != Phase::Ready
                    || admission.active + detached() != 0
                    || !matches!(store.lock().unwrap().maintenance_blocked(), Ok(0))
                    || !OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                        .open(&self.marker)
                        .and_then(|file| {
                            if !file.metadata()?.is_file() {
                                return Ok(false);
                            }
                            let mut bytes = Vec::new();
                            file.take(129).read_to_end(&mut bytes)?;
                            Ok(bytes == id.as_bytes())
                        })
                        .unwrap_or(false)
                {
                    return fail(
                        StatusCode::CONFLICT,
                        "update_changed",
                        "The candidate is not sealed for this instance and update.",
                    );
                }
            }
            _ => {
                return fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Choose begin, seal, confirm, or cancel.",
                );
            }
        }
        let removed = fs::remove_file(&self.marker).and_then(|_| {
            if cfg!(debug_assertions)
                && action == "activate-fixture"
                && std::env::var("POLYMUX_TEST_HOST_FAIL_MARKER_SYNC").as_deref() == Ok("1")
            {
                return Err(io::Error::other(
                    "injected fixture marker directory sync failure",
                ));
            }
            self.sync_parent()
        });
        if removed.is_err() {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Could not remove the maintenance marker.",
            );
        }
        if admission.activation_pending
            && !matches!(&self.receipt, Some(receipt) if receipt.publish(&self.instance).is_ok())
        {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Could not persist the fixture activation receipt.",
            );
        }
        admission.activation_pending = false;
        admission.id = None;
        admission.inherited = false;
        self.phase(&mut admission, Phase::Running);
        self.report(&admission, 0)
    }
}

pub(crate) fn updating() -> Response<Body> {
    let mut reply = fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "updating",
        "The server is updating. Try again shortly.",
    );
    reply
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("2"));
    reply
}
