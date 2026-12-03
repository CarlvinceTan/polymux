use super::{BoundConnection, Job, Method, Result, checked, field, launch, pid, text};
use crate::serve::BUILD;
use hyper::{StatusCode, body::Bytes};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};
use tokio::time::{Instant, sleep};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    state: String,
    active: u64,
    blocked: u64,
    instance: String,
    #[serde(rename = "buildSHA")]
    build: String,
}

impl Status {
    fn ready(&self) -> bool {
        self.state == "ready" && self.active == 0 && self.blocked == 0
    }

    fn same(&self, other: &Self) -> bool {
        self.instance == other.instance && self.build == other.build
    }
}

#[derive(Deserialize)]
pub(super) struct Health {
    status: String,
    pub(super) runtime: String,
    #[serde(rename = "buildSHA")]
    build: String,
}

mod intent;
use intent::{Candidate, Intent, Phase};

impl Job {
    pub(super) async fn update(&self) -> Result<()> {
        let pending = Intent::load(self)?;
        if pending
            .as_ref()
            .is_some_and(|intent| matches!(intent.phase, Phase::Bootout | Phase::Bootstrap))
        {
            return Err(
                "disposable update may have entered launchctl; refusing automatic replay".into(),
            );
        }
        let resume_unloaded = pending
            .as_ref()
            .is_some_and(|intent| intent.phase == Phase::Unloaded);
        let loaded = self.loaded()?;
        if loaded.is_none() && !resume_unloaded {
            if pending.is_some() || fs::symlink_metadata(&self.plist).is_ok() {
                return Err("disposable app job is not running; refusing to restart it".into());
            }
            return Ok(());
        }
        let helper = std::env::current_exe()?.canonicalize()?;
        let bundle = helper
            .ancestors()
            .nth(6)
            .ok_or("expected the embedded server helper")?;
        if bundle.parent() != self.data.parent()
            || bundle.extension().is_none_or(|ext| ext != "app")
            || helper.strip_prefix(bundle)?
                != Path::new("Contents/Helpers/Polymux Server.app/Contents/MacOS/polymux")
        {
            return Err("update requires the same bundled helper in the disposable root".into());
        }
        if BUILD.is_empty() || BUILD == "unknown" {
            return Err("update requires an explicit candidate build stamp".into());
        }
        let token = self.token()?;
        if let Some(intent) = pending
            .as_ref()
            .filter(|intent| intent.phase == Phase::CandidateReady)
        {
            return self.activate_candidate(&helper, &token, intent).await;
        }
        if resume_unloaded {
            return self
                .start_candidate(&helper, &token, pending.expect("unloaded intent"))
                .await;
        }
        let old_pid = self.validate_job(&loaded.ok_or("incumbent unloaded")?, &helper)?;
        let mut conn = BoundConnection::connect(self.address, old_pid, &token).await?;
        let incumbent = inspect_health(&mut conn).await?;
        let old = status(&mut conn, "", "").await?;
        if incumbent.status != "ok"
            && !(pending.is_some()
                && incumbent.runtime == "PiG"
                && incumbent.status == "updating"
                && old.ready())
        {
            return Err("disposable server is not healthy".into());
        }
        if old.instance.is_empty() || incumbent.build != old.build {
            return Err("incumbent build or instance could not be identified".into());
        }
        if incumbent.runtime == "Octet" && old.build == BUILD {
            if pending.is_some()
                || old.state != "running"
                || !matches!(fs::symlink_metadata(self.data.join("maintenance")), Err(err) if err.kind() == io::ErrorKind::NotFound)
            {
                return Err(
                    "same-build admission is not open; leaving maintenance untouched".into(),
                );
            }
            return Ok(());
        }
        if incumbent.runtime != "PiG" {
            return Err("expected a PiG incumbent; no update was started".into());
        }
        if std::env::var("POLYMUX_HOST_IMPORT_PIG").as_deref() != Ok("1") {
            return Err("PiG app update requires the disposable import flag".into());
        }
        let id = match &pending {
            Some(intent) => intent.id.clone(),
            None => intent::nonce()?,
        };
        let unit = self.unit(Some(&id))?;
        let intent = if let Some(intent) = pending {
            intent.verify_incumbent(self, &helper, old_pid, &old, &token, &unit)?;
            match old.state.as_str() {
                "draining" | "ready" => self.marker(&intent.id)?,
                _ => return Err("incumbent has no matching drain to resume".into()),
            }
            intent
        } else {
            if old.state != "running" {
                return Err("expected a running PiG incumbent; no update was started".into());
            }
            self.require_unsealed()?;
            Intent::new(self, &helper, old_pid, &old, &token, id, &unit)?
        };
        self.cutover(&helper, old_pid, &token, conn, &old, intent)
            .await
    }

    async fn cutover(
        &self,
        helper: &Path,
        old_pid: u32,
        token: &str,
        mut conn: BoundConnection,
        old: &Status,
        mut intent: Intent,
    ) -> Result<()> {
        let id = intent.id.as_str();
        if old.state == "running" {
            if !status(&mut conn, id, "begin").await?.same(old) {
                return Err("incumbent changed during drain".into());
            }
        } else {
            pause("retry", "before resealing Go")?;
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let sealed = status(&mut conn, id, "seal").await?;
            if !sealed.same(old) {
                return Err("incumbent changed during drain".into());
            }
            if sealed.ready() {
                break;
            }
            if Instant::now() >= deadline {
                return Err("incumbent did not drain; leaving its maintenance marker".into());
            }
            sleep(Duration::from_millis(200)).await;
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.data.join("maintenance"))?;
        if read_identity(&file, 128)? != id {
            return Err("maintenance marker belongs to another update".into());
        }
        file.sync_all()?;
        File::open(&self.data)?.sync_all()?;
        pause("sealed", "before bootout")?;
        if self.validate_job(&self.loaded()?.ok_or("incumbent unloaded")?, helper)? != old_pid {
            return Err("launchd incumbent changed before restart".into());
        }
        intent.verify_incumbent(self, helper, old_pid, old, token, &self.unit(Some(id))?)?;
        let confirmed = status(&mut conn, id, "confirm").await?;
        if !confirmed.same(old) || !confirmed.ready() {
            return Err("disposable incumbent is no longer sealed".into());
        }
        self.marker(id)?;
        // launchctl may outlive this coordinator. Never retry an armed bootout.
        intent.phase = Phase::Bootout;
        intent.persist(self)?;
        self.marker(id)?;
        checked(launch(&["bootout", &self.target()])?)?;
        drop(conn);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.loaded()?.is_none() && exited(old_pid)? {
                break;
            }
            if Instant::now() >= deadline {
                return Err("incumbent did not exit; leaving admission sealed".into());
            }
            sleep(Duration::from_millis(100)).await;
        }
        self.marker(id)?;
        intent.phase = Phase::Unloaded;
        intent.persist(self)?;
        pause("unloaded", "after bootout")?;
        self.start_candidate(helper, token, intent).await
    }

    async fn start_candidate(&self, helper: &Path, token: &str, mut intent: Intent) -> Result<()> {
        let id = intent.id.as_str();
        if intent.phase != Phase::Unloaded {
            return Err("disposable update did not confirm unload".into());
        }
        self.require_unloaded(intent.pid)?;
        self.marker(id)?;
        intent.verify_artifacts(helper, token, &self.unit(Some(id))?)?;
        if intent.publish_plist(self)? {
            pause("renamed", "after plist rename")?;
        }
        intent.sync_plist(self)?;
        self.require_unloaded(intent.pid)?;
        self.marker(id)?;
        let current = self.token()?;
        intent.verify_artifacts(helper, &current, &self.unit(Some(id))?)?;
        intent.phase = Phase::Bootstrap;
        intent.persist(self)?;
        self.require_unloaded(intent.pid)?;
        self.marker(id)?;
        checked(launch(&["bootstrap", &self.domain, text(&self.plist)?])?)?;
        let deadline = Instant::now() + Duration::from_secs(25);
        let (mut candidate, candidate_pid) = loop {
            let loaded = self.loaded()?.ok_or("candidate launchd job unloaded")?;
            if !self.owns(&loaded) || field(&loaded, "program") != Some(text(helper)?) {
                return Err("launchd candidate is not the disposable helper".into());
            }
            if let Some(pid) = pid(&loaded)
                && pid != intent.pid
                && let Ok(conn) = BoundConnection::connect(self.address, pid, token).await
            {
                break (conn, pid);
            }
            if Instant::now() >= deadline {
                return Err(
                    "candidate did not reach PID-bound readiness; leaving it sealed".into(),
                );
            }
            sleep(Duration::from_millis(200)).await;
        };
        let health = health(&mut candidate).await?;
        let ready = status(&mut candidate, id, "confirm").await?;
        if health.runtime != "Octet"
            || health.build != BUILD
            || ready.build != BUILD
            || ready.instance.is_empty()
            || ready.instance == intent.instance
            || !ready.ready()
            || self.validate_candidate(&self.loaded()?.ok_or("candidate unloaded")?, helper, id)?
                != candidate_pid
        {
            return Err("candidate identity or sealed readiness differs; leaving it sealed".into());
        }
        self.marker(id)?;
        intent.phase = Phase::CandidateReady;
        intent.ready = Some(Candidate {
            pid: candidate_pid,
            instance: ready.instance,
        });
        intent.persist(self)?;
        drop(candidate);
        pause("candidate", "with sealed candidate")?;
        self.activate_candidate(helper, token, &intent).await
    }

    async fn activate_candidate(&self, helper: &Path, token: &str, intent: &Intent) -> Result<()> {
        let ready = intent
            .ready
            .as_ref()
            .ok_or("disposable candidate has no verified activation checkpoint")?;
        let id = intent.id.as_str();
        intent.verify_artifacts(helper, token, &self.unit(Some(id))?)?;
        intent.verify_plist(self)?;
        let (mut candidate, current) = self.bound_candidate(helper, token, ready, id).await?;
        if current.state == "running" {
            return self.retire(id, ready.pid);
        }
        if !current.ready() {
            return Err("recorded disposable candidate is neither sealed nor running".into());
        }
        self.marker(id)
            .map_err(|_| "recorded disposable candidate no longer has its matching seal")?;
        let confirmed = status(&mut candidate, id, "confirm").await?;
        if !confirmed.same(&current) || !confirmed.ready() {
            return Err("recorded disposable candidate no longer confirms its seal".into());
        }
        self.marker(id)?;
        let activated: Result<Status> = call(
            &mut candidate,
            Method::POST,
            "/maintenance",
            Bytes::from(
                json!({"id":id,"action":"activate-fixture","instance":ready.instance}).to_string(),
            ),
        )
        .await;
        let running = match activated {
            Ok(status) => status,
            Err(error) => {
                // A lost reply isn't proof the seal survived. Observe, but never retry activation.
                self.bound_candidate(helper, token, ready, id)
                    .await
                    .map_err(|_| format!("activation state unknown: {error}"))?
                    .1
            }
        };
        if !running.same(&current) || running.state != "running" {
            return Err("could not verify activated admission".into());
        }
        self.verify_active(id)?;
        pause("activated", "after activation")?;
        let (_, current) = self.bound_candidate(helper, token, ready, id).await?;
        if current.state != "running" {
            return Err("recorded disposable candidate is no longer running unsealed".into());
        }
        self.retire(id, ready.pid)
    }

    async fn bound_candidate(
        &self,
        helper: &Path,
        token: &str,
        ready: &Candidate,
        id: &str,
    ) -> Result<(BoundConnection, Status)> {
        if self.validate_candidate(
            &self
                .loaded()?
                .ok_or("recorded disposable candidate unloaded")?,
            helper,
            id,
        )? != ready.pid
        {
            return Err("recorded disposable candidate PID changed".into());
        }
        let mut connection = BoundConnection::connect(self.address, ready.pid, token).await?;
        let health = health(&mut connection).await?;
        let current = status(&mut connection, "", "").await?;
        if health.runtime != "Octet"
            || health.build != BUILD
            || current.build != BUILD
            || current.instance != ready.instance
        {
            return Err("recorded disposable candidate build or instance changed".into());
        }
        Ok((connection, current))
    }

    fn validate_candidate(&self, output: &str, helper: &Path, id: &str) -> Result<u32> {
        if !output.lines().any(|line| {
            line.trim_start_matches('\t').split_once(" => ")
                == Some((crate::maintenance::UPDATE_ENV, id))
        }) {
            return Err("launchd candidate has the wrong update identity".into());
        }
        self.validate_job(output, helper)
    }

    fn verify_active(&self, id: &str) -> Result<()> {
        self.require_unsealed()?;
        Ok(crate::maintenance::verify_receipt(&self.data, id)?)
    }

    fn retire(&self, id: &str, expected: u32) -> Result<()> {
        self.verify_active(id)?;
        if self.loaded()?.as_deref().and_then(pid) != Some(expected) {
            return Err("recorded disposable candidate PID changed".into());
        }
        Intent::complete(self)
    }

    fn validate_job(&self, output: &str, helper: &Path) -> Result<u32> {
        if !self.owns(output)
            || field(output, "program") != Some(text(helper)?)
            || field(output, "stdout path") != Some(text(&self.logs.join("launchd.log"))?)
            || field(output, "stderr path") != Some(text(&self.logs.join("launchd.log"))?)
        {
            return Err("launchd job does not match the disposable app helper and logs".into());
        }
        let address = self.address.to_string();
        for (key, expected) in [
            ("POLYMUX_DATA_DIR", text(&self.data)?),
            ("POLYMUX_LOG_DIR", text(&self.logs)?),
            ("POLYMUX_LISTEN", address.as_str()),
            ("POLYMUX_NO_MDNS", "1"),
            ("POLYMUX_TUNNEL", "0"),
        ] {
            if !output.lines().any(|line| {
                line.trim_start_matches('\t').split_once(" => ") == Some((key, expected))
            }) {
                return Err(format!("loaded launchd job has the wrong {key}").into());
            }
        }
        let value = fs::symlink_metadata(&self.plist)?;
        if !value.is_file() {
            return Err("expected a regular disposable launchd plist".into());
        }
        for (key, expected) in [
            ("Label", self.label.as_str()),
            ("ProgramArguments.0", text(helper)?),
            ("ProgramArguments.1", "serve"),
        ] {
            let result = std::process::Command::new("/usr/bin/plutil")
                .args(["-extract", key, "raw", "-n", "-o", "-", text(&self.plist)?])
                .output()?;
            if !result.status.success() || result.stdout != expected.as_bytes() {
                return Err("disposable launchd plist differs from the expected job".into());
            }
        }
        pid(output).ok_or_else(|| "expected a running disposable launchd PID".into())
    }

    fn marker(&self, id: &str) -> Result<()> {
        if read_regular(&self.data.join("maintenance"), 128)? != id {
            return Err("maintenance marker belongs to another update".into());
        }
        Ok(())
    }

    fn require_unsealed(&self) -> Result<()> {
        match self.data.join("maintenance").symlink_metadata() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err("running fixture has an unexpected maintenance marker".into()),
        }
    }

    fn require_unloaded(&self, old_pid: u32) -> Result<()> {
        if self.loaded()?.is_some() || !exited(old_pid)? {
            return Err("launchd or incumbent state changed after confirmed unload".into());
        }
        Ok(())
    }
}

fn pause(checkpoint: &str, message: &str) -> Result<()> {
    if cfg!(debug_assertions)
        && std::env::var("POLYMUX_TEST_HOST_PAUSE").as_deref() == Ok(checkpoint)
    {
        eprintln!("fixture update paused {message}");
        if unsafe { libc::raise(libc::SIGSTOP) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

fn exited(pid: u32) -> io::Result<bool> {
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return Ok(false);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        return Ok(true);
    }
    Err(err)
}

pub(super) fn read_regular(path: &Path, limit: u64) -> Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    read_identity(&file, limit)
}

fn read_identity(file: &File, limit: u64) -> Result<String> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err("expected a small regular fixture identity file".into());
    }
    let mut value = String::new();
    file.take(limit + 1).read_to_string(&mut value)?;
    if value.len() as u64 > limit {
        return Err("fixture identity file exceeded its limit".into());
    }
    Ok(value)
}

pub(super) async fn health(conn: &mut BoundConnection) -> Result<Health> {
    let value = inspect_health(conn).await?;
    if value.status != "ok" {
        return Err("disposable server is not healthy".into());
    }
    Ok(value)
}

async fn inspect_health(conn: &mut BoundConnection) -> Result<Health> {
    call(conn, Method::GET, "/health", Bytes::new()).await
}

async fn status(conn: &mut BoundConnection, id: &str, action: &str) -> Result<Status> {
    if action.is_empty() {
        return call(conn, Method::GET, "/maintenance", Bytes::new()).await;
    }
    let body = Bytes::from(json!({"id": id, "action": action}).to_string());
    call(conn, Method::POST, "/maintenance", body).await
}

async fn call<T: DeserializeOwned>(
    conn: &mut BoundConnection,
    method: Method,
    path: &str,
    body: Bytes,
) -> Result<T> {
    let (code, data) = conn.request(method, path, body).await?;
    if code != StatusCode::OK {
        return Err(format!("disposable {path} returned {code}").into());
    }
    Ok(serde_json::from_slice(&data)?)
}
