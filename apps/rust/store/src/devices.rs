use ring::digest;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Result};
use std::{fmt::Write, path::Path, time::Duration};

pub struct DeviceStore(Connection);

pub struct Device {
    pub id: String,
    pub peer: bool,
}

impl DeviceStore {
    /// Opens the Go-created pairing database; a missing store is never created.
    pub fn open(file: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(
            file,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.prepare("SELECT id,capabilities,token_hash,revoked,paired FROM devices")?;
        Ok(Self(db))
    }

    pub fn authenticate(&mut self, token: &[u8]) -> Result<Option<Device>> {
        if token.len() != 43 {
            return Ok(None);
        }
        let mut hash = String::with_capacity(64);
        for byte in digest::digest(&digest::SHA256, token).as_ref() {
            write!(hash, "{byte:02x}").expect("writing to a string cannot fail");
        }
        let tx = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row = tx
            .query_row(
                "SELECT id,capabilities FROM devices WHERE token_hash=? AND revoked=0",
                [hash],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((id, raw)) = row else {
            return Ok(None);
        };
        let Ok(caps) = serde_json::from_str::<Option<Vec<Option<String>>>>(&raw) else {
            return Ok(None);
        };
        let peer = caps
            .into_iter()
            .flatten()
            .flatten()
            .any(|cap| cap == "peer");
        tx.execute("UPDATE devices SET paired=1 WHERE id=? AND paired=0", [&id])?;
        tx.commit()?;
        Ok(Some(Device { id, peer }))
    }

    pub fn is_active(&self, id: &str) -> Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id=? AND revoked=0)",
            [id],
            |r| r.get(0),
        )
    }
}
