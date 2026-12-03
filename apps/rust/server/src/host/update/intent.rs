use super::{Job, Result, Status, read_identity, read_regular};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const MAX_PLIST: u64 = 128 << 10;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Sealing,
    Bootout,
    Unloaded,
    Bootstrap,
    CandidateReady,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Candidate {
    pub(super) pid: u32,
    pub(super) instance: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    version: u8,
    pub(super) id: String,
    pub(super) pid: u32,
    incumbent: String,
    pub(super) instance: String,
    owner: String,
    candidate: String,
    helper: String,
    worker: String,
    old_plist: String,
    new_plist: String,
    pub(super) phase: Phase,
    pub(super) ready: Option<Candidate>,
}

impl Intent {
    pub(super) fn load(job: &Job) -> Result<Option<Self>> {
        let path = job.intent_path();
        match path.symlink_metadata() {
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        let intent: Self = serde_json::from_str(&read_regular(&path, 4096)?)?;
        if intent.version != 4
            || intent.id.len() != 32
            || !intent.id.bytes().all(|byte| byte.is_ascii_hexdigit())
            || (intent.phase == Phase::CandidateReady) != intent.ready.is_some()
        {
            return Err("invalid disposable update intent".into());
        }
        Ok(Some(intent))
    }

    pub(super) fn new(
        job: &Job,
        helper: &Path,
        pid: u32,
        old: &Status,
        token: &str,
        id: String,
        unit: &str,
    ) -> Result<Self> {
        if unit.len() as u64 > MAX_PLIST {
            return Err("disposable candidate plist is too large".into());
        }
        let fresh = Self {
            version: 4,
            id,
            pid,
            incumbent: old.build.clone(),
            instance: old.instance.clone(),
            owner: hash(token.as_bytes()),
            candidate: super::BUILD.into(),
            helper: artifact(helper)?,
            worker: worker_hash()?,
            old_plist: hash(read_regular(&job.plist, MAX_PLIST)?.as_bytes()),
            new_plist: hash(unit.as_bytes()),
            phase: Phase::Sealing,
            ready: None,
        };
        if fresh.old_plist == fresh.new_plist {
            return Err("expected distinct incumbent and candidate plists".into());
        }
        write_new(&fresh.staged(job), unit.as_bytes())?;
        fresh.persist(job)?;
        Ok(fresh)
    }

    pub(super) fn staged(&self, job: &Job) -> PathBuf {
        job.plist.with_extension(format!("{}.staged", self.id))
    }

    pub(super) fn verify_incumbent(
        &self,
        job: &Job,
        helper: &Path,
        pid: u32,
        old: &Status,
        token: &str,
        unit: &str,
    ) -> Result<()> {
        if self.phase != Phase::Sealing
            || self.pid != pid
            || self.incumbent != old.build
            || self.instance != old.instance
            || self.old_plist != hash(read_regular(&job.plist, MAX_PLIST)?.as_bytes())
            || self.new_plist != hash(read_regular(&self.staged(job), MAX_PLIST)?.as_bytes())
        {
            return Err(
                "disposable update intent does not match the sealed incumbent and candidate".into(),
            );
        }
        self.verify_artifacts(helper, token, unit)
    }

    pub(super) fn verify_artifacts(&self, helper: &Path, token: &str, unit: &str) -> Result<()> {
        if self.candidate != super::BUILD
            || self.owner != hash(token.as_bytes())
            || self.helper != artifact(helper)?
            || self.worker != worker_hash()?
            || self.new_plist != hash(unit.as_bytes())
        {
            return Err(
                "disposable update intent does not match the owner or candidate artifacts".into(),
            );
        }
        Ok(())
    }

    pub(super) fn publish_plist(&self, job: &Job) -> Result<bool> {
        let installed = hash(read_regular(&job.plist, MAX_PLIST)?.as_bytes());
        if installed == self.old_plist {
            let staged = self.staged(job);
            if self.new_plist != hash(read_regular(&staged, MAX_PLIST)?.as_bytes()) {
                return Err("disposable update intent does not match the staged plist".into());
            }
            fs::rename(staged, &job.plist)?;
            return Ok(true);
        }
        self.check_installed(job, &installed)?;
        Ok(false)
    }

    pub(super) fn sync_plist(&self, job: &Job) -> Result<()> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&job.plist)?;
        self.check_installed(job, &hash(read_identity(&file, MAX_PLIST)?.as_bytes()))?;
        file.sync_all()?;
        sync_dir(&job.plist)
    }

    pub(super) fn verify_plist(&self, job: &Job) -> Result<()> {
        self.check_installed(job, &hash(read_regular(&job.plist, MAX_PLIST)?.as_bytes()))
    }

    fn check_installed(&self, job: &Job, installed: &str) -> Result<()> {
        if self.new_plist != installed
            || !matches!(self.staged(job).symlink_metadata(), Err(err) if err.kind() == ErrorKind::NotFound)
        {
            return Err("disposable update intent does not match the installed plist".into());
        }
        Ok(())
    }

    pub(super) fn persist(&self, job: &Job) -> Result<()> {
        let path = job.intent_path();
        let temp = path.with_extension(format!("{}.intent-next", nonce()?));
        let bytes = serde_json::to_vec(self)?;
        write_new(&temp, &bytes)?;
        let renamed = fs::rename(&temp, &path);
        if renamed.is_err() {
            let _ = fs::remove_file(&temp);
        }
        renamed?;
        sync_dir(&path)
    }

    pub(super) fn complete(job: &Job) -> Result<()> {
        let path = job.intent_path();
        fs::remove_file(&path)?;
        sync_dir(&path)
    }
}

fn write_new(path: &Path, data: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if let Err(err) = file.write_all(data).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(err.into());
    }
    Ok(())
}

fn sync_dir(path: &Path) -> Result<()> {
    File::open(path.parent().ok_or("expected fixture directory")?)?.sync_all()?;
    Ok(())
}

pub(super) fn nonce() -> Result<String> {
    let mut id = [0; 16];
    SystemRandom::new()
        .fill(&mut id)
        .map_err(|_| "could not generate update identity")?;
    Ok(polymux_providers::hex(&id))
}

fn hash(bytes: &[u8]) -> String {
    polymux_providers::hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

fn worker_hash() -> Result<String> {
    artifact(&super::super::worker_path()?)
}

fn artifact(path: &Path) -> Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    const MAX: u64 = 512 << 20;
    if !metadata.is_file() || metadata.len() > MAX {
        return Err("expected a bounded regular fixture executable".into());
    }
    let mut stream = file.take(MAX + 1);
    let mut digest = digest::Context::new(&digest::SHA256);
    let mut buf = [0; 16 << 10];
    let mut total = 0;
    loop {
        let len = stream.read(&mut buf)?;
        if len == 0 {
            break;
        }
        total += len as u64;
        if total > MAX {
            return Err("fixture executable exceeded its size limit".into());
        }
        digest.update(&buf[..len]);
    }
    Ok(polymux_providers::hex(digest.finish().as_ref()))
}
