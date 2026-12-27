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
    /// The kind of a restricted channel client (`client:<kind>`), which reaches only chats and attachments.
    pub client: Option<String>,
}

/// A channel client's device id, one per kind.
pub fn client_device(kind: &str) -> String {
    format!("client-{kind}")
}

/// device.Pairing: one row of the pairing table.
pub struct Pairing {
    pub id: String,
    pub name: String,
    pub label: String,
    pub agent: String,
    pub capabilities: Option<Vec<String>>,
    pub revoked: bool,
    pub paired: bool,
    pub client: String,
    pub system: String,
    pub fill_locked: bool,
}

impl Pairing {
    /// device.Pairing.IsPeer.
    pub fn is_peer(&self) -> bool {
        self.capabilities
            .as_deref()
            .is_some_and(|caps| caps.iter().any(|cap| cap == "peer"))
    }
}

/// device.Peer: a linked server. Its token stays in the database.
pub struct Peer {
    pub id: String,
    pub name: String,
    pub url: String,
    pub ticket: String,
}

/// device.Peer with its stored bearer token for outbound peer calls.
pub struct PeerRecord {
    pub id: String,
    pub name: String,
    pub url: String,
    pub ticket: String,
    pub token: String,
}

/// Generates a 32-byte base64url credential matching Go's device.NewToken.
pub fn new_token() -> Result<String, DeviceError> {
    let mut bytes = zeroize::Zeroizing::new([0u8; 32]);
    SystemRandom::new()
        .fill(bytes.as_mut())
        .map_err(|_| std::io::Error::other("token randomness unavailable"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes.as_slice()))
}

/// The outcome of asking to fill from the vault.
pub enum Fill {
    Begun(i64),
    /// True when this request tripped the limit.
    Locked(bool),
    Denied,
}

pub enum Redemption {
    Accepted,
    Used,
    Expired,
}

#[derive(serde::Serialize)]
pub struct Enrollment {
    id: String,
    name: &'static str,
    label: &'static str,
    agent: String,
    capabilities: [String; 0],
    revoked: bool,
    paired: bool,
    token: String,
}

pub type Identity = (Vec<u8>, zeroize::Zeroizing<Vec<u8>>);
type DeviceError = Box<dyn std::error::Error + Send + Sync>;

// Windows has no Unix modes: the user profile's permissions keep these private.
#[cfg(unix)]
fn private_file(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600)
}

#[cfg(windows)]
fn private_file(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    options
}

#[cfg(unix)]
fn private_dir(builder: &mut std::fs::DirBuilder) -> &mut std::fs::DirBuilder {
    std::os::unix::fs::DirBuilderExt::mode(builder, 0o700)
}

#[cfg(windows)]
fn private_dir(builder: &mut std::fs::DirBuilder) -> &mut std::fs::DirBuilder {
    builder
}

#[cfg(unix)]
fn mode(meta: &std::fs::Metadata) -> u32 {
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions())
}

#[cfg(windows)]
fn mode(_meta: &std::fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(windows)]
fn set_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

const DEVICE_SCHEMA: &str = "
CREATE TABLE identity(id INTEGER PRIMARY KEY CHECK(id=1), certificate BLOB NOT NULL, key BLOB NOT NULL);
CREATE TABLE tickets(hash TEXT PRIMARY KEY, agent TEXT NOT NULL, capabilities TEXT NOT NULL, expires INTEGER NOT NULL);
CREATE TABLE devices(
    id TEXT PRIMARY KEY, name TEXT NOT NULL, agent TEXT NOT NULL, capabilities TEXT NOT NULL,
    token_hash TEXT UNIQUE NOT NULL, revoked INTEGER NOT NULL DEFAULT 0, label TEXT NOT NULL DEFAULT '',
    paired INTEGER NOT NULL DEFAULT 0, client TEXT NOT NULL DEFAULT '', system TEXT NOT NULL DEFAULT '',
    fill_since INTEGER NOT NULL DEFAULT 0, fill_locked INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE app_lock(caller TEXT PRIMARY KEY, fails INTEGER NOT NULL, until INTEGER NOT NULL);
CREATE TABLE invitations(
    hash TEXT PRIMARY KEY, expires INTEGER NOT NULL, claim TEXT NOT NULL DEFAULT '', device TEXT NOT NULL DEFAULT '',
    role TEXT NOT NULL DEFAULT '', client TEXT NOT NULL DEFAULT '', name TEXT NOT NULL DEFAULT ''
);
CREATE TABLE peers(id TEXT PRIMARY KEY, name TEXT NOT NULL, url TEXT NOT NULL, ticket TEXT NOT NULL, token TEXT NOT NULL);
CREATE TABLE merged(id TEXT PRIMARY KEY);
CREATE TABLE network_name(id INTEGER PRIMARY KEY CHECK(id=1), name TEXT NOT NULL);
CREATE TABLE network_icon(id INTEGER PRIMARY KEY CHECK(id=1), icon TEXT NOT NULL);
CREATE TABLE vault_fills(
    id INTEGER PRIMARY KEY, device TEXT NOT NULL, at INTEGER NOT NULL, item TEXT NOT NULL,
    origin TEXT NOT NULL, fields TEXT NOT NULL, outcome TEXT NOT NULL
);
CREATE INDEX vault_fills_device ON vault_fills(device, at);
";

// Go's ContainsAny for the characters no device text may carry.
fn bad_text(value: &str) -> bool {
    value
        .chars()
        .any(|c| c == '\u{0}' || c == '\r' || c == '\n')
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
    pub fn issue_invite(&mut self, role: &str) -> Result<zeroize::Zeroizing<String>, DeviceError> {
        self.issue_grant(role, "", "")
    }

    /// IssueGrant creates an expiring invitation carrying a known role, client ID and name.
    pub fn issue_grant(
        &mut self,
        role: &str,
        client: &str,
        name: &str,
    ) -> Result<zeroize::Zeroizing<String>, DeviceError> {
        if !matches!(role, "" | "peer") {
            return Err("invitations cannot carry that role".into());
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM invitations WHERE expires<=?", [now])?;
        let count: i64 = tx.query_row("SELECT count(*) FROM invitations", [], |row| row.get(0))?;
        if count >= 128 {
            return Err("too many active invitations".into());
        }
        let mut bytes = zeroize::Zeroizing::new([0u8; 32]);
        SystemRandom::new()
            .fill(bytes.as_mut())
            .map_err(|_| std::io::Error::other("invitation randomness unavailable"))?;
        let code = zeroize::Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes.as_slice()));
        tx.execute(
            "INSERT INTO invitations(hash,expires,role,client,name) VALUES(?,?,?,?,?)",
            (hash(code.as_bytes()), now + 180, role, client, name),
        )?;
        tx.commit()?;
        Ok(code)
    }

    pub fn enroll_app(
        &mut self,
        caller: &str,
        code: &str,
    ) -> Result<Option<Enrollment>, DeviceError> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (fails, until) = tx
            .query_row(
                "SELECT fails,until FROM app_lock WHERE caller=?",
                [caller],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
            .unwrap_or_default();
        if until > now {
            return Ok(None);
        }
        let agent: Option<String> = if code.len() == 43 {
            tx.query_row(
                r#"DELETE FROM tickets WHERE hash=? AND capabilities='{"kind":"app"}' AND expires>?
                   RETURNING agent"#,
                (hash(code.as_bytes()), now),
                |row| row.get(0),
            )
            .optional()?
        } else {
            None
        };
        let (enrollment, fails, until) = if let Some(agent) = agent {
            let random = || {
                let mut bytes = zeroize::Zeroizing::new([0u8; 32]);
                SystemRandom::new()
                    .fill(bytes.as_mut())
                    .map_err(|_| std::io::Error::other("enrollment randomness unavailable"))?;
                Ok::<_, std::io::Error>(URL_SAFE_NO_PAD.encode(bytes.as_slice()))
            };
            let id = random()?;
            let token = random()?;
            tx.execute(
                "INSERT INTO devices(id,name,agent,capabilities,token_hash) VALUES(?,'App',?,'[]',?)",
                (&id, &agent, hash(token.as_bytes())),
            )?;
            (
                Some(Enrollment {
                    id,
                    name: "App",
                    label: "",
                    agent,
                    capabilities: [],
                    revoked: false,
                    paired: false,
                    token,
                }),
                0,
                0,
            )
        } else {
            tx.execute("DELETE FROM tickets WHERE expires<=?", [now])?;
            let fails = if until == 0 { fails + 1 } else { 1 };
            if fails >= 5 {
                (None, 0, now + 15 * 60)
            } else {
                (None, fails, 0)
            }
        };
        tx.execute(
            "INSERT INTO app_lock(caller,fails,until) VALUES(?,?,?)
             ON CONFLICT(caller) DO UPDATE SET fails=excluded.fails,until=excluded.until",
            (caller, fails, until),
        )?;
        tx.commit()?;
        Ok(enrollment)
    }

    /// Reuse a valid Go owner credential or replace a missing or revoked one.
    /// The caller holds the server data lock.
    pub fn local_token(&mut self, dir: &Path) -> Result<zeroize::Zeroizing<String>, DeviceError> {
        use std::{
            fs,
            io::{ErrorKind, Write},
        };
        let file = dir.join("local-token");
        match fs::symlink_metadata(&file) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err("owner credential is not a regular file".into());
                }
                let data = zeroize::Zeroizing::new(fs::read(&file)?);
                if self.authenticate(&data)?.is_some_and(|device| !device.peer) {
                    set_mode(&file, 0o600)?;
                    return Ok(zeroize::Zeroizing::new(String::from_utf8(data.to_vec())?));
                }
                let active = self.0.query_row(
                    "SELECT EXISTS(SELECT 1 FROM devices WHERE token_hash=? AND agent='local' AND revoked=0)",
                    [hash(&data)], |row| row.get::<_, bool>(0),
                )?;
                if active {
                    return Err("invalid owner credential".into());
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let random = || {
            let mut bytes = zeroize::Zeroizing::new([0u8; 32]);
            SystemRandom::new()
                .fill(bytes.as_mut())
                .map_err(|_| std::io::Error::other("owner credential randomness unavailable"))?;
            Ok::<_, std::io::Error>(URL_SAFE_NO_PAD.encode(bytes.as_slice()))
        };
        let token = zeroize::Zeroizing::new(random()?);
        let id = random()?;
        let tmp = dir.join(format!(".local-token-{id}"));
        let mut output =
            private_file(fs::OpenOptions::new().write(true).create_new(true)).open(&tmp)?;
        let publish = (|| {
            output.write_all(token.as_bytes())?;
            output.sync_all()?;
            let tx = self.0.transaction()?;
            tx.execute("INSERT INTO devices(id,name,agent,capabilities,token_hash) VALUES(?,'Local Mac app','local','[]',?)", (&id, hash(token.as_bytes())))?;
            tx.commit()?;
            fs::rename(&tmp, &file)?;
            Ok::<(), DeviceError>(())
        })();
        if publish.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        publish?;
        Ok(token)
    }

    pub fn device_name(&self, id: &str) -> Result<Option<String>> {
        self.0
            .query_row(
                "SELECT COALESCE(NULLIF(label,''),name) FROM devices WHERE id=? AND revoked=0",
                [id],
                |row| row.get(0),
            )
            .optional()
    }

    /// Renames a live device by its own credential's ID.
    pub fn rename(&mut self, id: &str, name: &str) -> Result<(), DeviceError> {
        if name.is_empty() || name.len() > 128 || bad_text(name) {
            return Err("invalid device name".into());
        }
        let changed = self.0.execute(
            "UPDATE devices SET name=? WHERE id=? AND revoked=0",
            [name, id],
        )?;
        (changed == 1)
            .then_some(())
            .ok_or("device not found".into())
    }

    /// Records what a device runs, such as "macOS 26.1". The caller ignores
    /// refusals, exactly as Go does.
    pub fn set_system(&mut self, id: &str, system: &str) -> Result<(), DeviceError> {
        if system.len() > 64 || bad_text(system) {
            return Err("invalid system".into());
        }
        self.0.execute(
            "UPDATE devices SET system=? WHERE id=? AND revoked=0",
            [system, id],
        )?;
        Ok(())
    }

    /// Sets the name a person chose for a device; empty falls back to the reported one.
    pub fn relabel(&mut self, id: &str, label: &str) -> Result<(), DeviceError> {
        if label.len() > 128 || bad_text(label) {
            return Err("invalid device name".into());
        }
        let changed = self.0.execute(
            "UPDATE devices SET label=? WHERE id=? AND revoked=0",
            [label, id],
        )?;
        (changed == 1)
            .then_some(())
            .ok_or("device not found".into())
    }

    /// Revokes a device; its tokens stop working at the next request.
    pub fn revoke(&mut self, id: &str) -> Result<(), DeviceError> {
        let changed = self
            .0
            .execute("UPDATE devices SET revoked=1 WHERE id=?", [id])?;
        (changed == 1)
            .then_some(())
            .ok_or("device not found".into())
    }

    /// Records a device's stable ID the first time it reports one. Pairing
    /// again after a removal or restriction is a person's decision, so a
    /// revoked device sharing the ID gives it up.
    pub fn claim(&mut self, id: &str, client: &str) -> Result<(), DeviceError> {
        if client.is_empty() || client.len() > 128 {
            return Ok(());
        }
        let changed = self.0.execute(
            "UPDATE devices SET client=? WHERE id=? AND client='' AND revoked=0",
            [client, id],
        )?;
        if changed == 0 {
            return Ok(());
        }
        self.0.execute(
            "UPDATE devices SET client='' WHERE client=? AND revoked=1",
            [client],
        )?;
        Ok(())
    }

    /// device.BeginFill: checks the grant and limits and records the request
    /// before anything is released. Going past a limit removes the grant.
    pub fn begin_fill(
        &mut self,
        id: &str,
        item: &str,
        origin: &str,
        fields: &[String],
    ) -> Result<Fill, DeviceError> {
        const GRANT: &str = "vault-fill";
        let tx = self.0.transaction()?;
        let found: Option<(String, i64, bool)> = tx
            .query_row(
                "SELECT capabilities, fill_since, fill_locked FROM devices WHERE id=? AND revoked=0",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((raw, since, locked)) = found else {
            return Ok(Fill::Denied);
        };
        let caps: Option<Vec<String>> = serde_json::from_str(&raw)?;
        let mut caps = caps.unwrap_or_default();
        if !caps.iter().any(|cap| cap == GRANT) {
            return Ok(if locked {
                Fill::Locked(false)
            } else {
                Fill::Denied
            });
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let count = |window: i64| {
            tx.query_row(
                "SELECT count(*) FROM vault_fills WHERE device=?1 AND id>?2 AND at>?3 AND outcome!='locked'",
                rusqlite::params![id, since, now - window],
                |row| row.get::<_, i64>(0),
            )
        };
        let over = count(60)? >= 10 || count(86400)? >= 100;
        if over {
            caps.retain(|cap| cap != GRANT);
            tx.execute(
                "UPDATE devices SET capabilities=?, fill_locked=1 WHERE id=?",
                [serde_json::to_string(&caps)?, id.to_owned()],
            )?;
        }
        tx.execute(
            "INSERT INTO vault_fills(device,at,item,origin,fields,outcome) VALUES(?,?,?,?,?,?)",
            rusqlite::params![
                id,
                now,
                item,
                origin,
                fields.join(","),
                if over { "locked" } else { "pending" }
            ],
        )?;
        let row = tx.last_insert_rowid();
        tx.commit()?;
        Ok(if over {
            Fill::Locked(true)
        } else {
            Fill::Begun(row)
        })
    }

    /// Records whether a begun request released values.
    pub fn end_fill(&mut self, row: i64, released: bool) -> Result<(), DeviceError> {
        self.0.execute(
            "UPDATE vault_fills SET outcome=? WHERE id=? AND outcome='pending'",
            rusqlite::params![if released { "released" } else { "refused" }, row],
        )?;
        Ok(())
    }

    /// Turns a device's vault-fill grant on or off. Turning it on restarts the
    /// limits from the last audited fill.
    pub fn set_vault_fill(&mut self, id: &str, on: bool) -> Result<(), DeviceError> {
        const GRANT: &str = "vault-fill";
        let tx = self.0.transaction()?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT capabilities FROM devices WHERE id=? AND revoked=0",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Err("device not found".into());
        };
        let caps: Option<Vec<String>> = serde_json::from_str(&raw)?;
        if caps
            .as_ref()
            .is_some_and(|list| list.iter().any(|cap| cap == "peer"))
        {
            return Err("a linked server can't fill from the vault".into());
        }
        let mut kept: Vec<String> = caps
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|cap| cap != GRANT)
            .collect();
        if on {
            kept.push(GRANT.to_owned());
        }
        // Go keeps a null capability list null when nothing is granted.
        let encoded = if caps.is_none() && !on {
            "null".to_owned()
        } else {
            serde_json::to_string(&kept)?
        };
        if on {
            // Limits count only requests after the last audited one, so they start afresh.
            tx.execute(
                "UPDATE devices SET capabilities=?, fill_locked=0,
                 fill_since=(SELECT coalesce(max(id),0) FROM vault_fills) WHERE id=?",
                [encoded, id.to_owned()],
            )?;
        } else {
            tx.execute(
                "UPDATE devices SET capabilities=? WHERE id=?",
                [encoded, id.to_owned()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The device on the server's own machine, found by its owner credential.
    pub fn host(&mut self, data: &Path) -> String {
        let Ok(token) = std::fs::read(data.join("devices").join("local-token")) else {
            return String::new();
        };
        self.authenticate(&token)
            .ok()
            .flatten()
            .map(|device| device.id)
            .unwrap_or_default()
    }

    /// Lists every pairing, Go's store.List: an undecodable capability column
    /// fails the whole read, exactly as Go's unmarshal does.
    pub fn list(&self) -> Result<Vec<Pairing>> {
        let mut stmt = self.0.prepare(
            "SELECT id,name,label,agent,capabilities,revoked,paired,client,system,fill_locked \
             FROM devices ORDER BY id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                Pairing {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    label: row.get(2)?,
                    agent: row.get(3)?,
                    capabilities: None,
                    revoked: row.get(5)?,
                    paired: row.get(6)?,
                    client: row.get(7)?,
                    system: row.get(8)?,
                    fill_locked: row.get(9)?,
                },
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (mut pairing, caps) = row?;
            pairing.capabilities = serde_json::from_str::<Option<Vec<String>>>(&caps)
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            out.push(pairing);
        }
        Ok(out)
    }

    /// Lists the linked servers, Go's store.Peers.
    pub fn peers(&self) -> Result<Vec<Peer>> {
        let mut stmt = self
            .0
            .prepare("SELECT id,name,url,ticket FROM peers ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            Ok(Peer {
                id: row.get(0)?,
                name: row.get(1)?,
                url: row.get(2)?,
                ticket: row.get(3)?,
            })
        })?;
        rows.collect()
    }

    /// Lists the servers already absorbed, Go's store.Merged.
    pub fn merged(&self) -> Result<Vec<String>> {
        self.0
            .prepare("SELECT id FROM merged ORDER BY id")?
            .query_map([], |row| row.get(0))?
            .collect()
    }

    /// Writes what SQLite still holds in its journal into the database file, so
    /// a copy taken while this store is open is consistent.
    pub fn checkpoint(&self) -> Result<()> {
        crate::checkpoint(&self.0)
    }

    /// Transfer the local pairing to this machine, retiring its redundant pairings.
    pub fn rehome(&mut self, data: &Path, owner: &str, previous: &str) -> Result<(), DeviceError> {
        let host = self.host(data);
        if host.is_empty() || previous.is_empty() || owner == previous {
            return Err("invalid move identity".into());
        }
        let tx = self.0.transaction()?;
        tx.execute(
            "UPDATE devices SET revoked=1,client='' WHERE id<>? AND client<>'' AND client IN (?,?)",
            (&host, owner, previous),
        )?;
        tx.execute("UPDATE devices SET client=? WHERE id=?", (owner, host))?;
        tx.execute("DELETE FROM peers WHERE id=?", [previous])?;
        tx.commit()?;
        Ok(())
    }

    /// Records a server this one has taken in, and cuts its devices' access, as
    /// Go's store.Absorb does.
    pub fn absorb(&mut self, client: &str) -> Result<(), DeviceError> {
        self.0
            .execute("INSERT OR IGNORE INTO merged VALUES(?)", [client])?;
        let ids = self
            .list()?
            .into_iter()
            .filter(|pair| pair.client == client && !pair.revoked)
            .map(|pair| pair.id)
            .collect::<Vec<_>>();
        for id in ids {
            self.revoke(&id)?;
        }
        self.0
            .execute("UPDATE devices SET client='' WHERE client=?", [client])?;
        Ok(())
    }

    /// The network's name, empty when it has none, as Go's NetworkName answers.
    pub fn network_name(&self) -> Result<String> {
        Ok(self
            .0
            .query_row("SELECT name FROM network_name WHERE id=1", [], |row| {
                row.get(0)
            })
            .optional()?
            .unwrap_or_default())
    }

    /// The network's icon, empty when it has none.
    pub fn network_icon(&self) -> Result<String> {
        Ok(self
            .0
            .query_row("SELECT icon FROM network_icon WHERE id=1", [], |row| {
                row.get(0)
            })
            .optional()?
            .unwrap_or_default())
    }

    /// Saves the network's name; with first set, only names an unnamed network.
    pub fn name_network(&mut self, name: &str, first: bool) -> Result<()> {
        let query = if first {
            "INSERT OR IGNORE INTO network_name VALUES(1,?)"
        } else {
            "INSERT INTO network_name VALUES(1,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name"
        };
        self.0.execute(query, [name])?;
        Ok(())
    }

    /// Saves the network's icon; empty clears it.
    pub fn set_network_icon(&mut self, icon: &str) -> Result<()> {
        if icon.is_empty() {
            self.0.execute("DELETE FROM network_icon WHERE id=1", [])?;
        } else {
            self.0.execute(
                "INSERT INTO network_icon VALUES(1,?) ON CONFLICT(id) DO UPDATE SET icon=excluded.icon",
                [icon],
            )?;
        }
        Ok(())
    }

    /// Re-admits a revoked device that kept a stable client ID.
    pub fn allow(&mut self, id: &str) -> Result<(), DeviceError> {
        let changed = self.0.execute(
            "UPDATE devices SET revoked=0 WHERE id=? AND revoked=1 AND client!=''",
            [id],
        )?;
        (changed == 1)
            .then_some(())
            .ok_or("device not found".into())
    }

    /// Returns one pairing row by ID, revoked or not, matching Go's store.Device.
    pub fn device(&self, id: &str) -> Result<Option<Pairing>> {
        Ok(self.list()?.into_iter().find(|item| item.id == id))
    }

    /// Issues an independent local device credential ahead of a move.
    pub fn own(&mut self, host: &Pairing) -> Result<String, DeviceError> {
        let id = new_token()?;
        let token = new_token()?;
        self.0.execute(
            "INSERT INTO devices(id,name,label,agent,capabilities,token_hash,paired,client) VALUES(?,?,?,'local','[]',?,1,?)",
            (id, &host.name, &host.label, hash(token.as_bytes()), &host.client),
        )?;
        Ok(token)
    }

    /// Looks up one linked peer with its outbound token.
    pub fn peer(&self, id: &str) -> Result<Option<PeerRecord>> {
        self.0
            .query_row(
                "SELECT id,name,url,ticket,token FROM peers WHERE id=?",
                [id],
                |row| {
                    Ok(PeerRecord {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        url: row.get(2)?,
                        ticket: row.get(3)?,
                        token: row.get(4)?,
                    })
                },
            )
            .optional()
    }

    /// Saves or updates a linked peer.
    pub fn save_peer(&mut self, peer: &PeerRecord) -> Result<()> {
        self.0.execute(
            "INSERT INTO peers VALUES(?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,url=excluded.url,ticket=excluded.ticket,token=excluded.token",
            (&peer.id, &peer.name, &peer.url, &peer.ticket, &peer.token),
        )?;
        Ok(())
    }

    /// Records where a peer moved.
    pub fn relocate(&mut self, id: &str, url: &str, ticket: &str) -> Result<()> {
        self.0.execute(
            "UPDATE peers SET url=?,ticket=? WHERE id=?",
            (url, ticket, id),
        )?;
        Ok(())
    }

    /// Opens an existing pairing database without creating it.
    pub fn open(file: &Path) -> Result<Self> {
        let store = Self::connect(file)?;
        store
            .0
            .prepare("SELECT id,capabilities,token_hash,revoked,paired FROM devices")?;
        Ok(store)
    }

    fn connect(file: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(
            file,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        crate::wal::durable_sync(&db)?;
        Ok(Self(db))
    }

    /// Initialize the schema and its first issuer in one transaction. A nonempty
    /// database is never given a replacement issuer.
    pub fn provision(
        dir: &Path,
        issue: impl FnOnce() -> Result<Identity, DeviceError>,
    ) -> Result<Self, DeviceError> {
        use std::{
            fs::{self, DirBuilder, OpenOptions},
            io::ErrorKind,
        };
        match private_dir(&mut DirBuilder::new()).create(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || mode(&meta) & 0o077 != 0 {
            return Err("pairing directory must be private and not a symlink".into());
        }
        let file = dir.join("pairing.db");
        match private_file(OpenOptions::new().write(true).create_new(true)).open(&file) {
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        let meta = fs::symlink_metadata(&file)?;
        if !meta.is_file() || mode(&meta) & 0o077 != 0 {
            return Err("pairing database must be private and not a symlink".into());
        }
        let mut store = Self::connect(&file)?;
        let tx = store
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let fresh = !tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
            row.get::<_, bool>(0)
        })?;
        if fresh {
            let (cert, key) = issue()?;
            tx.execute_batch(DEVICE_SCHEMA)?;
            tx.execute(
                "INSERT INTO identity VALUES(1,?,?)",
                (&cert, key.as_slice()),
            )?;
        }
        tx.commit()?;
        let journal = crate::wal::enable_wal(&store.0)?;
        if journal != "wal" {
            return Err("pairing database could not enable WAL".into());
        }
        store
            .0
            .prepare("SELECT id,capabilities,token_hash,revoked,paired FROM devices")?;
        Ok(store)
    }

    pub fn identity(&self) -> Result<Identity> {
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
        let caps: Vec<String> = caps.into_iter().flatten().flatten().collect();
        let peer = caps.iter().any(|cap| cap == "peer");
        let client = caps
            .iter()
            .find_map(|cap| cap.strip_prefix("client:"))
            .map(str::to_owned);
        tx.execute("UPDATE devices SET paired=1 WHERE id=? AND paired=0", [&id])?;
        tx.commit()?;
        Ok(Some(Device { id, peer, client }))
    }

    pub fn redeem(&mut self, code: &str, token: &str) -> Result<Redemption, DeviceError> {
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

    /// A fresh token for a restricted channel client of `kind`. It replaces the kind's earlier token, so a token from
    /// before a restart or reinstall stops working.
    pub fn issue_client(&mut self, kind: &str) -> Result<zeroize::Zeroizing<String>, DeviceError> {
        if kind.is_empty()
            || kind.len() > 40
            || !kind
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("invalid client kind".into());
        }
        let mut bytes = zeroize::Zeroizing::new([0u8; 32]);
        SystemRandom::new()
            .fill(bytes.as_mut())
            .map_err(|_| std::io::Error::other("client token randomness unavailable"))?;
        let token = zeroize::Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes.as_slice()));
        let caps = serde_json::json!([format!("client:{kind}")]).to_string();
        self.0.execute(
            "INSERT INTO devices(id,name,agent,capabilities,token_hash,paired) VALUES(?1,?2,'local',?3,?4,1)
             ON CONFLICT(id) DO UPDATE SET capabilities=excluded.capabilities,token_hash=excluded.token_hash,revoked=0",
            (client_device(kind), format!("{kind} channel"), caps, hash(token.as_bytes())),
        )?;
        Ok(token)
    }

    /// Removes a channel client, so its token stops working.
    pub fn remove_client(&mut self, kind: &str) -> Result<()> {
        self.0
            .execute("DELETE FROM devices WHERE id=?", [client_device(kind)])?;
        Ok(())
    }

    pub fn is_active(&self, id: &str) -> Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id=? AND revoked=0)",
            [id],
            |r| r.get(0),
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };

    #[cfg(target_os = "macos")]
    #[test]
    fn pairing_database_flushes_the_drive() {
        let dir = std::env::temp_dir().join(format!("polymux-pairing-sync-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        // open and provision both connect here, without following symlinks such as macOS' /var.
        let file = dir.canonicalize().unwrap().join("pairing.db");
        fs::write(&file, b"").unwrap();
        let store = DeviceStore::connect(&file).unwrap();
        let synced: i64 = store
            .0
            .query_row("PRAGMA fullfsync", [], |row| row.get(0))
            .unwrap();
        drop(store);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(synced, 1);
    }

    #[test]
    fn busy_checkpoint_preserves_writes_until_retry() {
        let dir = std::env::temp_dir().join(format!("polymux-wal-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        for file in ["polymux.db", "pairing.db"] {
            let path = dir.join(file);
            let db = Connection::open(&path).unwrap();
            db.busy_timeout(Duration::ZERO).unwrap();
            db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE items(id INTEGER);")
                .unwrap();
            let reader = Connection::open(&path).unwrap();
            reader.execute_batch("BEGIN; SELECT * FROM items;").unwrap();
            db.execute_batch("INSERT INTO items VALUES(42)").unwrap();
            let check: Box<dyn Fn() -> Result<()>> = if file == "polymux.db" {
                let store = crate::Store::new(db);
                Box::new(move || store.checkpoint())
            } else {
                let store = DeviceStore(db);
                Box::new(move || store.checkpoint())
            };
            assert_eq!(
                check().unwrap_err().sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            reader.execute_batch("ROLLBACK").unwrap();
            check().unwrap();
            let copy = dir.join(format!("copy-{file}"));
            fs::copy(&path, &copy).unwrap();
            let saved = Connection::open(copy).unwrap();
            let id: i32 = saved
                .query_row("SELECT id FROM items", [], |r| r.get(0))
                .unwrap();
            assert_eq!(id, 42);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invitation_issuance_expires_old_rows_and_preserves_go_limits() {
        let mut store = DeviceStore(Connection::open_in_memory().unwrap());
        store.0.execute_batch(DEVICE_SCHEMA).unwrap();
        store
            .0
            .execute(
                "INSERT INTO invitations(hash,expires) VALUES('expired',0)",
                [],
            )
            .unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let code = store.issue_invite("peer").unwrap();
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(valid_token(&code));
        let (count, expires, role): (i64, i64, String) = store.0.query_row(
            "SELECT (SELECT count(*) FROM invitations),expires,role FROM invitations WHERE hash=?",
            [hash(code.as_bytes())],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(count, 1);
        assert_eq!(role, "peer");
        assert!((now + 180..=after + 180).contains(&expires));
        for _ in 1..128 {
            store.issue_invite("").unwrap();
        }
        assert!(store.issue_invite("").is_err());
        assert!(store.issue_invite("vault-fill").is_err());
    }

    #[test]
    fn app_ticket_is_single_use_and_failed_attempts_lock_only_the_caller() {
        let mut store = DeviceStore(Connection::open_in_memory().unwrap());
        store.0.execute_batch(DEVICE_SCHEMA).unwrap();
        let code = "a".repeat(43);
        let expires = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 180;
        store
            .0
            .execute(
                r#"INSERT INTO tickets VALUES(?,'local','{"kind":"app"}',?)"#,
                (hash(code.as_bytes()), expires),
            )
            .unwrap();
        for expected in 1..=5 {
            assert!(store.enroll_app("one", "invalid").unwrap().is_none());
            let (fails, until): (i64, i64) = store
                .0
                .query_row(
                    "SELECT fails,until FROM app_lock WHERE caller='one'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(fails, if expected == 5 { 0 } else { expected });
            assert_eq!(until != 0, expected == 5);
        }
        assert!(store.enroll_app("one", &code).unwrap().is_none());
        let enrolled = store.enroll_app("two", &code).unwrap().unwrap();
        assert!(!enrolled.paired);
        assert_eq!(
            store
                .authenticate(enrolled.token.as_bytes())
                .unwrap()
                .unwrap()
                .id,
            enrolled.id
        );
        assert!(store.enroll_app("two", &code).unwrap().is_none());
    }

    #[test]
    fn concurrent_provisioning_issues_one_identity() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let mut suffix = [0u8; 16];
        SystemRandom::new().fill(&mut suffix).unwrap();
        let root = Scratch(
            std::env::temp_dir().join(format!("polymux-issuer-{}", URL_SAFE_NO_PAD.encode(suffix))),
        );
        fs::create_dir(&root.0).unwrap();
        let dir = root.0.canonicalize().unwrap().join("devices");
        let start = Barrier::new(2);
        let issued = AtomicUsize::new(0);
        let connect = || {
            start.wait();
            let db = DeviceStore::provision(&dir, || {
                issued.fetch_add(1, Ordering::Relaxed);
                Ok((vec![1], zeroize::Zeroizing::new(vec![2])))
            })
            .unwrap();
            assert_eq!(db.identity().unwrap().0, vec![1]);
        };
        thread::scope(|scope| {
            scope.spawn(connect);
            scope.spawn(connect);
        });
        assert_eq!(issued.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_client_token_is_restricted_replaced_on_reissue_and_revoked_on_removal() {
        let mut suffix = [0u8; 9];
        SystemRandom::new().fill(&mut suffix).unwrap();
        let root = std::env::temp_dir().join(format!("polymux-client-{}", URL_SAFE_NO_PAD.encode(suffix)));
        fs::create_dir(&root).unwrap();
        let dir = root.canonicalize().unwrap().join("devices");
        let mut db = DeviceStore::provision(&dir, || Ok((vec![1], zeroize::Zeroizing::new(vec![2])))).unwrap();
        assert!(db.issue_client("Bad Kind").is_err());
        let first = db.issue_client("mail").unwrap();
        let device = db.authenticate(first.as_bytes()).unwrap().expect("a client token works");
        assert_eq!((device.id.as_str(), device.client.as_deref(), device.peer), ("client-mail", Some("mail"), false));
        let second = db.issue_client("mail").unwrap();
        assert!(db.authenticate(first.as_bytes()).unwrap().is_none(), "a reissue replaces the old token");
        assert!(db.authenticate(second.as_bytes()).unwrap().is_some());
        db.remove_client("mail").unwrap();
        assert!(db.authenticate(second.as_bytes()).unwrap().is_none(), "removal revokes it");
        drop(db);
        let _ = fs::remove_dir_all(root);
    }
}
