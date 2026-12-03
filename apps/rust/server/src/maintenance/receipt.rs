use super::RECEIPT_FILE;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub(super) struct Receipt {
    id: String,
    file: PathBuf,
}

impl Receipt {
    pub(super) fn bind(marker: &Path, id: String, seal: Option<&[u8]>) -> io::Result<(Self, bool)> {
        if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(io::Error::other(
                "invalid fixture activation update identity",
            ));
        }
        let receipt = Self {
            id,
            file: marker.with_file_name(RECEIPT_FILE),
        };
        let committed = receipt.matches()?;
        if committed {
            // A receipt rename might have survived a failed directory sync.
            receipt.sync_parent()?;
        } else if seal != Some(receipt.id.as_bytes()) {
            return Err(io::Error::other(
                "fixture activation receipt is missing or belongs to another update",
            ));
        }
        Ok((receipt, !committed))
    }

    fn matches(&self) -> io::Result<bool> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.file)
        {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        let info = file.metadata()?;
        if !info.is_file()
            || info.len() != 32
            || info.nlink() != 1
            || info.mode() & 0o077 != 0
            || info.uid() != unsafe { libc::geteuid() }
        {
            return Err(io::Error::other("invalid fixture activation receipt file"));
        }
        let mut value = Vec::new();
        file.take(33).read_to_end(&mut value)?;
        if value.len() != 32 || !value.iter().all(u8::is_ascii_hexdigit) {
            return Err(io::Error::other(
                "invalid fixture activation receipt identity",
            ));
        }
        Ok(value == self.id.as_bytes())
    }

    pub(super) fn publish(&self, instance: &str) -> io::Result<()> {
        let temp = self.file.with_file_name(format!(".activation-{instance}"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&temp)?;
        let published = file
            .write_all(self.id.as_bytes())
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&temp, &self.file));
        if published.is_err() {
            let _ = fs::remove_file(temp);
        }
        published?;
        self.sync_parent()
    }

    fn sync_parent(&self) -> io::Result<()> {
        File::open(
            self.file
                .parent()
                .ok_or_else(|| io::Error::other("missing receipt directory"))?,
        )?
        .sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::Receipt;
    use crate::maintenance::Maintenance;
    use ring::rand::{SecureRandom, SystemRandom};
    use std::{fs, path::PathBuf};

    #[test]
    fn committed_receipt_does_not_override_a_later_seal() {
        let mut nonce = [0; 8];
        SystemRandom::new().fill(&mut nonce).unwrap();
        let dir =
            std::env::temp_dir().join(format!("polymux-receipt-{}", u64::from_ne_bytes(nonce)));
        fs::create_dir(&dir).unwrap();
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Temp(dir);
        let marker = root.0.join("maintenance");
        let id = "12345678123456781234567812345678".to_owned();
        assert!(Maintenance::open(marker.clone(), Some(id.clone())).is_err());
        let (receipt, pending) = Receipt::bind(&marker, id.clone(), Some(id.as_bytes())).unwrap();
        assert!(pending);
        receipt.publish("test").unwrap();
        assert!(
            !Maintenance::open(marker.clone(), Some(id.clone()))
                .unwrap()
                .sealed()
        );
        fs::write(&marker, b"new-maintenance-owner").unwrap();
        assert!(Maintenance::open(marker, Some(id)).unwrap().sealed());
    }
}
