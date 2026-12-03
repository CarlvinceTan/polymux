use super::{Result, Run, Value, json};
use ring::digest;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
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
        if lock_info.uid() != unsafe { libc::geteuid() }
            || lock_info.mode() & 0o077 != 0
            || lock_info.nlink() != 1
            || lock_info.dev() != checkpoint.writer_lock_dev
            || lock_info.ino() != checkpoint.writer_lock_ino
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
        let file = open(&path)?;
        if file.metadata()?.len() > 4096 {
            return Err("prompt checkpoint exceeds receipt budget".into());
        }
        let on_disk: Receipt = serde_json::from_reader(file.take(4096))?;
        if on_disk != self {
            return Err("prompt checkpoint changed before settlement".into());
        }
        self.verify_prefix(journal)?;
        fs::remove_file(path)?;
        File::open(data)?.sync_all()?;
        Ok(())
    }

    fn verify_prefix(&self, journal: &Path) -> Result<()> {
        let file = open(journal)?;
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
