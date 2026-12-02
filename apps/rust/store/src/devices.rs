use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Result, TransactionBehavior};
use std::{
    fmt::Write,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub struct DeviceStore(Connection);

pub struct Device {
    pub id: String,
    pub peer: bool,
}

pub enum Redemption {
    Accepted,
    Used,
    Expired,
}

fn hash(value: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest::digest(&digest::SHA256, value).as_ref() {
        write!(out, "{byte:02x}").expect("writing to a string cannot fail");
    }
    out
}

fn valid_token(value: &str) -> bool {
    // Go accepts non-canonical trailing bits in raw base64url.
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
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

    pub fn identity(&self) -> Result<(Vec<u8>, zeroize::Zeroizing<Vec<u8>>)> {
        self.0.query_row(
            "SELECT certificate,key FROM identity WHERE id=1",
            [],
            |row| Ok((row.get(0)?, zeroize::Zeroizing::new(row.get(1)?))),
        )
    }

    pub fn authenticate(&mut self, token: &[u8]) -> Result<Option<Device>> {
        if token.len() != 43 {
            return Ok(None);
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = tx
            .query_row(
                "SELECT id,capabilities FROM devices WHERE token_hash=? AND revoked=0",
                [hash(token)],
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

    pub fn redeem(
        &mut self,
        code: &str,
        token: &str,
    ) -> Result<Redemption, Box<dyn std::error::Error + Send + Sync>> {
        if code == token || !valid_token(code) || !valid_token(token) {
            return Ok(Redemption::Used);
        }
        let code = hash(code.as_bytes());
        let token = hash(token.as_bytes());
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let invite = tx
            .query_row(
                "SELECT expires,claim,device,role,client,name FROM invitations WHERE hash=?",
                [&code],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((expires, claim, device, role, client, name)) = invite else {
            return Ok(Redemption::Used);
        };
        if expires
            <= SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64
        {
            return Ok(Redemption::Expired);
        }
        if !claim.is_empty() {
            if claim != token
                || !matches!(
                    tx.query_row(
                        "SELECT revoked=0 FROM devices WHERE id=? AND token_hash=?",
                        [&device, &claim],
                        |row| row.get::<_, bool>(0),
                    ),
                    Ok(true)
                )
            {
                return Ok(Redemption::Used);
            }
        } else {
            let mut bytes = [0u8; 32];
            SystemRandom::new()
                .fill(&mut bytes)
                .map_err(|_| std::io::Error::other("device ID randomness unavailable"))?;
            let id = URL_SAFE_NO_PAD.encode(bytes);
            let caps = if role.is_empty() {
                "[]".into()
            } else {
                serde_json::json!([role]).to_string()
            };
            let name = if name.is_empty() {
                "Polymux app"
            } else {
                &name
            };
            tx.execute(
                "INSERT INTO devices(id,name,agent,capabilities,token_hash,paired,client) VALUES(?,?,'local',?,?,1,?)",
                (&id, name, caps, &token, client),
            )?;
            tx.execute(
                "UPDATE invitations SET claim=?,device=? WHERE hash=? AND claim=''",
                (&token, id, code),
            )?;
        }
        tx.commit()?;
        Ok(Redemption::Accepted)
    }

    pub fn is_active(&self, id: &str) -> Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id=? AND revoked=0)",
            [id],
            |r| r.get(0),
        )
    }
}
