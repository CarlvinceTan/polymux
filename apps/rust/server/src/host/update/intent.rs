use super::{Job, Result, Status, read_regular};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const MAX_PLIST: u64 = 128 << 10;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    version: u8,
    pub(super) id: String,
    pid: u32,
    incumbent: String,
    instance: String,
    candidate: String,
    helper: String,
    worker: String,
    old_plist: String,
    new_plist: String,
    pub(super) armed: bool,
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
        if intent.version != 1
            || intent.id.len() != 32
            || !intent.id.bytes().all(|byte| byte.is_ascii_hexdigit())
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
        unit: &str,
    ) -> Result<Self> {
        if unit.len() as u64 > MAX_PLIST {
            return Err("disposable candidate plist is too large".into());
        }
        let fresh = Self {
            version: 1,
            id: nonce()?,
            pid,
            incumbent: old.build.clone(),
            instance: old.instance.clone(),
            candidate: super::BUILD.into(),
            helper: artifact(helper)?,
            worker: worker_hash()?,
            old_plist: hash(read_regular(&job.plist, MAX_PLIST)?.as_bytes()),
            new_plist: hash(unit.as_bytes()),
            armed: false,
        };
        write_new(&fresh.staged(job), unit.as_bytes())?;
        fresh.persist(job)?;
        Ok(fresh)
    }

    pub(super) fn staged(&self, job: &Job) -> PathBuf {
        job.plist.with_extension(format!("{}.staged", self.id))
    }

    pub(super) fn verify(
        &self,
        job: &Job,
        helper: &Path,
        pid: u32,
        old: &Status,
        unit: &str,
    ) -> Result<()> {
        if self.armed
            || self.pid != pid
            || self.incumbent != old.build
            || self.instance != old.instance
            || self.candidate != super::BUILD
            || self.helper != artifact(helper)?
            || self.worker != worker_hash()?
            || self.old_plist != hash(read_regular(&job.plist, MAX_PLIST)?.as_bytes())
            || self.new_plist != hash(unit.as_bytes())
            || self.new_plist != hash(read_regular(&self.staged(job), MAX_PLIST)?.as_bytes())
        {
            return Err(
                "disposable update intent does not match the sealed incumbent and candidate".into(),
            );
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

fn nonce() -> Result<String> {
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
    artifact(&fs::canonicalize(
        env::var_os("POLYMUX_OCTET_HOST").ok_or("missing fixture worker")?,
    )?)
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
