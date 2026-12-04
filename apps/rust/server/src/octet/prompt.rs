use super::{Result, Run, Value, json};
use polymux_store::{PromptSettlement, Store};
use ring::digest;
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, CString},
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, ErrorKind, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path},
};

const NAME: &str = ".prompt-checkpoint";
const STAGE: &str = ".prompt-checkpoint.next";
const LIMIT: u64 = 2 << 20;

#[derive(Deserialize)]
pub(super) struct Checkpoint {
    bytes: u64,
    entry: String,
    host_run_id: String,
    writer_lock_dev: u64,
    writer_lock_ino: u64,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    version: u8,
    run: String,
    job: String,
    attempt: i64,
    journal: String,
    entry: String,
    bytes: u64,
    device: u64,
    inode: u64,
    sha256: String,
    writer_lock_dev: u64,
    writer_lock_ino: u64,
}

pub(crate) fn require_clear(data: &Path) -> Result<()> {
    for name in [NAME, STAGE] {
        match data.join(name).symlink_metadata() {
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
            Ok(_) => return Err("pending prompt checkpoint; refusing to reopen the profile".into()),
        }
    }
    Ok(())
}

// Caller holds the server and move locks, before any workers or listeners start.
pub(crate) fn recover_stopped(data: &Path) -> Result<()> {
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(data)?;
    if !owned(&root.metadata()?) {
        return Err("prompt recovery requires an owned profile directory".into());
    }
    if optional_at(&root, c".prompt-checkpoint.next")?.is_some() {
        return Err("staged prompt checkpoint; refusing automatic repair".into());
    }
    let Some(marker) = optional_at(&root, c".prompt-checkpoint")? else {
        return Ok(());
    };
    let receipt = decode_receipt(&marker)?;
    if receipt.version != 2 {
        return Err("unsupported prompt checkpoint version".into());
    }
    let name = Path::new(&receipt.journal);
    if name.components().count() != 1
        || !matches!(name.components().next(), Some(Component::Normal(_)))
        || name.extension().is_none_or(|ext| ext != "jsonl")
    {
        return Err("invalid prompt checkpoint journal name".into());
    }
    let dir = open_at(&root, c"octet", libc::O_RDONLY | libc::O_DIRECTORY)?;
    if !owned(&dir.metadata()?) {
        return Err("prompt recovery requires an owned, unlinked journal directory".into());
    }
    let journal = data.join("octet").join(name);
    let lock_name = CString::new(format!("{}.writer.lock", receipt.journal))?;
    let lock = open_at(&dir, &lock_name, libc::O_RDONLY)?;
    let info = lock.metadata()?;
    if !private(&info) || identity(&info) != (receipt.writer_lock_dev, receipt.writer_lock_ino) {
        return Err("prompt checkpoint writer lock changed".into());
    }
    lock.try_lock()?;

    let db = data.join("polymux.db");
    let db_file = open_at(&root, c"polymux.db", libc::O_RDONLY)?;
    let info = db_file.metadata()?;
    if !owned(&info)
        || !info.is_file()
        || info.nlink() != 1
        || identity(&info) != identity(&db.symlink_metadata()?)
    {
        return Err("prompt recovery requires an owned, unlinked database".into());
    }
    let store = Store::open_read_only(&db)?;
    let pointer = format!(
        "octet:{}",
        journal.to_str().ok_or("non-UTF-8 journal path")?
    );
    if store.prompt_settlement(&receipt.run, &receipt.job, receipt.attempt, &pointer)?
        != Some(PromptSettlement::Stopped)
    {
        return Err("pending prompt checkpoint is not a committed Stop".into());
    }
    let journal_name = CString::new(receipt.journal.as_str())?;
    let file = open_at(&dir, &journal_name, libc::O_RDWR)?;
    let info = file.metadata()?;
    if !private(&info) {
        return Err("prompt recovery requires a private, unlinked journal".into());
    }
    receipt.verify_file(&journal, &file)?;
    let mut owners = 0;
    for other in store.octet_pointers()? {
        let path = other.split_once(':').ok_or("invalid Octet pointer")?.1;
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err("relative Octet pointer during prompt repair".into());
        }
        if identity(&fs::metadata(path)?) == identity(&info) {
            owners += 1;
            if other != pointer || owners != 1 {
                return Err("another Octet pointer owns the prompt journal".into());
            }
        }
    }
    if owners != 1 {
        return Err("prompt checkpoint journal has no exact filesystem owner".into());
    }
    let partial_name = CString::new(format!("{}.partial-assistant-frames", receipt.journal))?;
    let partial = optional_at(&dir, &partial_name)?;
    if let Some(partial) = &partial {
        if !private(&partial.metadata()?) {
            return Err("prompt recovery requires private partial assistant frames".into());
        }
    }
    // Make the committed SQLite winner durable before discarding any assistant bytes.
    db_file.sync_all()?;
    if let Some(wal) = optional_at(&root, c"polymux.db-wal")? {
        let info = wal.metadata()?;
        if !owned(&info) || !info.is_file() || info.nlink() != 1 {
            return Err("prompt recovery refuses an unsafe database WAL".into());
        }
        wal.sync_all()?;
    }
    root.sync_all()?;
    if let Some(partial) = &partial {
        remove_at(&dir, &partial_name, partial)?;
    }
    repair_checkpoint("partial-unlinked")?;
    dir.sync_all()?;
    // A committed Stop wins even if Octet appended its final result before losing.
    file.set_len(receipt.bytes)?;
    repair_checkpoint("journal-truncated")?;
    file.sync_all()?;
    repair_checkpoint("journal-synced")?;
    remove_at(&root, c".prompt-checkpoint", &marker)?;
    root.sync_all()?;
    Ok(())
}

fn repair_checkpoint(point: &str) -> Result<()> {
    if std::env::var("POLYMUX_TEST_PROMPT_REPAIR_FAIL").as_deref() == Ok(point) {
        return Err(format!("injected prompt repair failure: {point}").into());
    }
    Ok(())
}

fn open_at(dir: &File, name: &CStr, flags: i32) -> io::Result<File> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn optional_at(dir: &File, name: &CStr) -> Result<Option<File>> {
    match open_at(dir, name, libc::O_RDONLY) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn remove_at(dir: &File, name: &CStr, file: &File) -> Result<()> {
    let current = open_at(dir, name, libc::O_RDONLY)?.metadata()?;
    if !private(&current) || identity(&current) != identity(&file.metadata()?) {
        return Err("prompt recovery file was replaced".into());
    }
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn identity(info: &fs::Metadata) -> (u64, u64) {
    (info.dev(), info.ino())
}

fn private(info: &fs::Metadata) -> bool {
    info.is_file() && owned(info) && info.mode() & 0o077 == 0 && info.nlink() == 1
}

fn owned(info: &fs::Metadata) -> bool {
    // Directories get the process umask; Debian's 0002 makes them
    // group-writable, which must not block recovery of our own profile.
    info.uid() == unsafe { libc::geteuid() } && (info.is_dir() || info.mode() & 0o022 == 0)
}

fn read_receipt(path: &Path) -> Result<Receipt> {
    decode_receipt(&open(path)?)
}

fn decode_receipt(file: &File) -> Result<Receipt> {
    let info = file.metadata()?;
    if !private(&info) || info.len() > 4096 {
        return Err("invalid prompt checkpoint receipt file".into());
    }
    Ok(serde_json::from_reader(file.take(4096))?)
}

impl Receipt {
    pub(super) fn record(
        data: &Path,
        journal: &Path,
        run: &Run,
        checkpoint: Checkpoint,
        parts: &Value,
    ) -> Result<Self> {
        if checkpoint.host_run_id != run.id || !(1..=LIMIT).contains(&checkpoint.bytes) {
            return Err("worker prompt checkpoint does not bind this run".into());
        }
        let lock = open(&journal.with_extension("jsonl.writer.lock"))?;
        let lock_info = lock.metadata()?;
        if !private(&lock_info)
            || identity(&lock_info) != (checkpoint.writer_lock_dev, checkpoint.writer_lock_ino)
            || !matches!(lock.try_lock(), Err(TryLockError::WouldBlock))
        {
            return Err("prompt checkpoint requires the worker-held journal lock".into());
        }
        match journal
            .with_extension("jsonl.partial-assistant-frames")
            .symlink_metadata()
        {
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
            Ok(_) => {
                return Err("partial assistant frames already exist at prompt checkpoint".into());
            }
        }
        let file = open(journal)?;
        let info = file.metadata()?;
        if info.len() != checkpoint.bytes {
            return Err("prompt checkpoint does not match journal length".into());
        }
        let mut raw = Vec::new();
        (&file).take(checkpoint.bytes + 1).read_to_end(&mut raw)?;
        if raw.len() as u64 != checkpoint.bytes || file.metadata()?.len() != checkpoint.bytes {
            return Err("journal length changed during prompt checkpoint".into());
        }
        let mut records = raw
            .strip_suffix(b"\n")
            .ok_or("unfinished prompt checkpoint")?
            .rsplit(|byte| *byte == b'\n');
        let head: Value = serde_json::from_slice(records.next().ok_or("missing prompt head")?)?;
        let entry: Value = serde_json::from_slice(records.next().ok_or("missing prompt entry")?)?;
        let content = parts
            .as_array()
            .ok_or("missing submitted prompt parts")?
            .iter()
            .map(|part| json!({"Text":part}))
            .collect::<Vec<_>>();
        if head["type"] != "head"
            || head["id"] != checkpoint.entry
            || entry["type"] != "entry"
            || entry["id"] != checkpoint.entry
            || entry["value"]["type"] != "message"
            || entry["value"]["User"]["content"] != json!(content)
        {
            return Err("journal head does not match submitted prompt".into());
        }
        let receipt = Self {
            version: 2,
            run: run.id.clone(),
            job: run.job_id.clone(),
            attempt: run.attempt,
            journal: journal
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("invalid prompt journal name")?
                .into(),
            entry: checkpoint.entry,
            bytes: checkpoint.bytes,
            device: info.dev(),
            inode: info.ino(),
            sha256: sha256(&raw),
            writer_lock_dev: lock_info.dev(),
            writer_lock_ino: lock_info.ino(),
        };
        File::open(journal.parent().ok_or("missing journal directory")?)?.sync_all()?;
        receipt.publish(data)?;
        Ok(receipt)
    }

    fn publish(&self, data: &Path) -> Result<()> {
        require_clear(data)?;
        let stage = data.join(STAGE);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&stage)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        fs::hard_link(&stage, data.join(NAME))?;
        fs::remove_file(stage)?;
        File::open(data)?.sync_all()?;
        Ok(())
    }

    pub(super) fn retire(self, data: &Path, journal: &Path) -> Result<()> {
        let path = data.join(NAME);
        let on_disk = read_receipt(&path)?;
        if on_disk != self {
            return Err("prompt checkpoint changed before settlement".into());
        }
        self.verify_file(journal, &open(journal)?)?;
        fs::remove_file(path)?;
        File::open(data)?.sync_all()?;
        Ok(())
    }

    fn verify_file(&self, journal: &Path, file: &File) -> Result<()> {
        let info = file.metadata()?;
        if journal.file_name().and_then(|name| name.to_str()) != Some(self.journal.as_str())
            || info.dev() != self.device
            || info.ino() != self.inode
            || !(1..=LIMIT).contains(&self.bytes)
        {
            return Err("prompt checkpoint journal identity changed".into());
        }
        let mut raw = Vec::new();
        file.take(self.bytes).read_to_end(&mut raw)?;
        if raw.len() as u64 != self.bytes || sha256(&raw) != self.sha256 {
            return Err("prompt checkpoint journal prefix changed".into());
        }
        Ok(())
    }
}

fn sha256(raw: &[u8]) -> String {
    digest::digest(&digest::SHA256, raw)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn open(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err("prompt checkpoint requires a regular file".into());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::{SecureRandom, SystemRandom};
    use std::{os::unix::fs::symlink, path::PathBuf};

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn receipt_binds_the_exact_prompt_and_cannot_be_replaced() {
        let mut id = [0; 8];
        SystemRandom::new().fill(&mut id).unwrap();
        let data = Scratch(
            std::env::temp_dir().join(format!("polymux-prompt-{:x}", u64::from_ne_bytes(id))),
        );
        fs::create_dir(&data.0).unwrap();
        let journal = data.0.join("session.jsonl");
        let raw = concat!(
            "{\"type\":\"entry\",\"id\":\"001\",\"value\":{\"type\":\"message\",\"User\":{\"content\":[{\"Text\":\"prompt\"}]}}}\n",
            "{\"type\":\"head\",\"id\":\"001\"}\n"
        );
        fs::write(&journal, raw).unwrap();
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(journal.with_extension("jsonl.writer.lock"))
            .unwrap();
        let info = lock.metadata().unwrap();
        let run = Run {
            id: "run:one".into(),
            job_id: "job".into(),
            attempt: 2,
            ..Default::default()
        };
        let checkpoint = || Checkpoint {
            bytes: raw.len() as u64,
            entry: "001".into(),
            host_run_id: run.id.clone(),
            writer_lock_dev: info.dev(),
            writer_lock_ino: info.ino(),
        };
        let parts = json!(["prompt"]);
        assert!(Receipt::record(&data.0, &journal, &run, checkpoint(), &parts).is_err());
        lock.try_lock().unwrap();
        let alias = data.0.join("lock-alias");
        fs::hard_link(journal.with_extension("jsonl.writer.lock"), &alias).unwrap();
        assert!(Receipt::record(&data.0, &journal, &run, checkpoint(), &parts).is_err());
        fs::remove_file(alias).unwrap();
        for bad in [
            Checkpoint {
                bytes: checkpoint().bytes - 1,
                ..checkpoint()
            },
            Checkpoint {
                entry: "wrong".into(),
                ..checkpoint()
            },
            Checkpoint {
                host_run_id: "run:other".into(),
                ..checkpoint()
            },
            Checkpoint {
                writer_lock_ino: 0,
                ..checkpoint()
            },
        ] {
            assert!(Receipt::record(&data.0, &journal, &run, bad, &parts).is_err());
        }
        assert!(Receipt::record(&data.0, &journal, &run, checkpoint(), &json!(["other"])).is_err());
        let linked = data.0.join("linked.jsonl");
        fs::rename(&journal, &linked).unwrap();
        symlink(&linked, &journal).unwrap();
        assert!(Receipt::record(&data.0, &journal, &run, checkpoint(), &parts).is_err());
        fs::rename(&linked, &journal).unwrap();
        let partial = journal.with_extension("jsonl.partial-assistant-frames");
        fs::write(&partial, b"stale frames").unwrap();
        assert!(Receipt::record(&data.0, &journal, &run, checkpoint(), &parts).is_err());
        fs::remove_file(partial).unwrap();
        require_clear(&data.0).unwrap();

        let receipt = Receipt::record(&data.0, &journal, &run, checkpoint(), &parts).unwrap();
        let path = data.0.join(NAME);
        let original = fs::read(&path).unwrap();
        assert!(require_clear(&data.0).is_err());
        assert!(Receipt::record(&data.0, &journal, &run, checkpoint(), &parts).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        let duplicate = serde_json::from_slice::<Receipt>(&original).unwrap();
        fs::write(&path, b"changed").unwrap();
        assert!(duplicate.retire(&data.0, &journal).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"changed");
        fs::write(&path, &original).unwrap();
        let duplicate = serde_json::from_slice::<Receipt>(&original).unwrap();
        fs::write(&journal, raw.replace("prompt", "edited")).unwrap();
        assert!(duplicate.retire(&data.0, &journal).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        let with_reply = format!("{raw}completed reply\n");
        fs::write(&journal, &with_reply).unwrap();
        receipt.retire(&data.0, &journal).unwrap();
        assert_eq!(fs::read_to_string(&journal).unwrap(), with_reply);
        require_clear(&data.0).unwrap();
    }
}
