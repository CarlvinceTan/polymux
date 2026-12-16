use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    env, fs,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    thread,
    time::{Duration, Instant},
};

use crate::{
    hub::{enc, home},
    matrix::Reader,
};

const API: &str = "/_matrix/client/v3";
const PAGE_LIMIT: usize = 8;

#[derive(Subcommand)]
pub enum Command {
    /// Register a one-shot wait after the exact event you sent.
    Start {
        room: String,
        #[arg(long)]
        after: String,
        /// The Matrix ID of your own bridged sender, if the bridge uses a separate ID.
        #[arg(long = "self", value_name = "MXID")]
        own: Vec<String>,
    },
    /// List this Matrix identity's waits without message bodies.
    List,
    /// Catch up and return the first reply, or report that the wait is still open.
    Next {
        id: i64,
        /// Stay in the foreground and check for this many seconds. Does not expire the wait.
        #[arg(long, default_value_t = 0)]
        wait: u64,
    },
    /// Acknowledge the exact reply after your consumer has handled it.
    Ack { id: i64, event: String },
    /// Stop a wait without delivering any more replies.
    Cancel { id: i64 },
}

pub fn run(command: Command) -> Result<Value> {
    let matrix = Reader::open()?;
    let account: Identity = matrix.get(&format!("{API}/account/whoami"))?;
    ensure!(
        valid_mxid(&account.user_id),
        "Matrix did not identify this account"
    );
    let db = Waits::open()?;
    let waits = Inbox {
        db,
        matrix,
        user: account.user_id,
    };
    Ok(match command {
        Command::Start { room, after, own } => waits.start(room, after, own)?,
        Command::List => waits.list()?,
        Command::Next { id, wait } => {
            let timeout = Duration::from_secs(wait);
            let start = Instant::now();
            loop {
                let item = waits.next(id)?;
                if !matches!(item.state, Phase::Watching) || start.elapsed() >= timeout {
                    break serde_json::to_value(item.view(true))?;
                }
                thread::sleep(Duration::from_secs(2).min(timeout.saturating_sub(start.elapsed())));
            }
        }
        Command::Ack { id, event } => waits.ack(id, &event)?,
        Command::Cancel { id } => waits.cancel(id)?,
    })
}

#[derive(Deserialize)]
struct Identity {
    user_id: String,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Watching,
    Pending,
    Acknowledged,
    Cancelled,
}

#[derive(Deserialize, Serialize)]
struct Reply {
    sender: String,
    body: String,
}

#[derive(Deserialize, Serialize)]
struct Wait {
    id: i64,
    room: String,
    anchor: String,
    own: Vec<String>,
    state: Phase,
    // An opaque Matrix cursor, or an exact event to resolve with /context.
    cursor: Option<String>,
    boundary: String,
    event: Option<String>,
    reply: Option<Reply>,
}

#[derive(Serialize)]
struct View<'a> {
    id: i64,
    room: &'a str,
    after: &'a str,
    state: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    event: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<&'a Reply>,
}

impl Wait {
    fn view(&self, include_body: bool) -> View<'_> {
        View {
            id: self.id,
            room: &self.room,
            after: &self.anchor,
            state: self.state,
            event: self.event.as_deref(),
            reply: if include_body {
                self.reply.as_ref()
            } else {
                None
            },
        }
    }
}

struct Waits(Connection);

impl Waits {
    fn open() -> Result<Self> {
        let data = env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map_or_else(|| home().join(".local/share"), std::path::PathBuf::from);
        let dir = data.join("hub/reply");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let meta = fs::symlink_metadata(&dir)?;
        ensure!(
            meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
            "Hub reply directory must be private"
        );
        let file = dir.join("waits.db");
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
        {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).context("create the Hub reply database"),
        }
        let meta = fs::symlink_metadata(&file)?;
        ensure!(
            meta.is_file() && meta.permissions().mode() & 0o077 == 0,
            "Hub reply database must be private"
        );
        let db = Connection::open(file).context("open the Hub reply database")?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "pragma synchronous = full;
             pragma secure_delete = on;
             create table if not exists waits (
                id integer primary key, server text not null, user text not null,
                room text not null, anchor text not null, revision integer not null default 0,
                state text not null, unique (server, user, room, anchor)
             );",
        )?;
        Ok(Self(db))
    }
}

struct Inbox {
    db: Waits,
    matrix: Reader,
    user: String,
}

impl Inbox {
    fn start(&self, room: String, anchor: String, mut own: Vec<String>) -> Result<Value> {
        ensure!(
            valid_id(&room, '!') && valid_id(&anchor, '$'),
            "use a Matrix room and event ID"
        );
        ensure!(
            own.iter().all(|id| valid_mxid(id)),
            "--self must be a Matrix user ID"
        );
        own.push(self.user.clone());
        own.sort();
        own.dedup();
        let mut item = Wait {
            id: 0,
            room,
            boundary: anchor.clone(),
            anchor,
            own,
            state: Phase::Watching,
            cursor: None,
            event: None,
            reply: None,
        };
        if let Some(existing) = self.existing(&item)? {
            return serde_json::to_value(existing.view(false)).map_err(Into::into);
        }
        let ctx = self.context(&item.room, &item.anchor, 0)?;
        ensure!(
            ctx.event.kind == "m.room.message" && item.own.contains(&ctx.event.sender),
            "the anchor must be a message you sent; use --self for your bridged Matrix sender ID"
        );
        // The wait exists before any reply can be emitted. Repeating a start returns the same wait.
        self.db.0.execute(
            "insert into waits (server, user, room, anchor, state) values (?1, ?2, ?3, ?4, ?5)
             on conflict (server, user, room, anchor) do nothing",
            params![
                self.matrix.base(),
                self.user,
                item.room,
                item.anchor,
                serde_json::to_string(&item)?
            ],
        )?;
        item = self.existing(&item)?.context("wait was not registered")?;
        Ok(serde_json::to_value(item.view(false))?)
    }

    fn existing(&self, item: &Wait) -> Result<Option<Wait>> {
        let row = self
            .db
            .0
            .query_row(
                "select id, state from waits where server=?1 and user=?2 and room=?3 and anchor=?4",
                params![self.matrix.base(), self.user, item.room, item.anchor],
                |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        row.map(|(id, state)| {
            let wait = decode_wait(id, &state)?;
            ensure!(
                wait.own == item.own,
                "that wait already exists with different self IDs"
            );
            Ok(wait)
        })
        .transpose()
    }

    fn list(&self) -> Result<Value> {
        let mut stmt = self
            .db
            .0
            .prepare("select id, state from waits where server=?1 and user=?2 order by id")?;
        let mut rows = stmt.query(params![self.matrix.base(), self.user])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let item = decode_wait(row.get(0)?, &row.get::<_, String>(1)?)?;
            out.push(serde_json::to_value(item.view(false))?);
        }
        Ok(Value::Array(out))
    }

    fn load(&self, id: i64) -> Result<(Wait, i64)> {
        let (state, version) = self
            .db
            .0
            .query_row(
                "select state, revision from waits where id=?1 and server=?2 and user=?3",
                params![id, self.matrix.base(), self.user],
                |row| Ok((row.get::<_, String>(0)?, row.get(1)?)),
            )
            .optional()?
            .context("no such reply wait for this account")?;
        Ok((decode_wait(id, &state)?, version))
    }

    fn save(&self, item: &Wait, version: i64) -> Result<bool> {
        Ok(self.db.0.execute(
            "update waits set state=?1, revision=revision+1
             where id=?2 and revision=?3 and server=?4 and user=?5",
            params![
                serde_json::to_string(item)?,
                item.id,
                version,
                self.matrix.base(),
                self.user
            ],
        )? == 1)
    }

    fn next(&self, id: i64) -> Result<Wait> {
        let mut traversed = HashSet::new();
        for _ in 0..PAGE_LIMIT {
            let (mut item, version) = self.load(id)?;
            if item.state != Phase::Watching {
                return Ok(item);
            }
            let page = if let Some(cursor) = &item.cursor {
                self.matrix.get::<Page>(&format!(
                    "{API}/rooms/{}/messages?dir=f&limit=50&from={}",
                    enc(&item.room),
                    enc(cursor)
                ))?
            } else {
                let ctx = self.context(&item.room, &item.boundary, 2)?;
                // Never use /context's end for an empty after-window: on Tuwunel it
                // can be one past the anchor and skip its immediate successor.
                if ctx.events_after.is_empty() {
                    return Ok(self.load(id)?.0);
                }
                Page {
                    chunk: ctx.events_after,
                    end: ctx.end,
                }
            };

            check_room(&item.room, &page.chunk)?;
            let old = item.boundary.clone();
            let next = page
                .end
                .filter(|end| !end.is_empty() && Some(end) != item.cursor.as_ref());
            if let Some(cursor) = &item.cursor {
                traversed.insert(cursor.clone());
            }
            ensure!(
                next.as_ref()
                    .is_none_or(|cursor| !traversed.contains(cursor)),
                "Matrix repeated a timeline cursor; the wait is still open"
            );
            for event in page
                .chunk
                .into_iter()
                .filter(|e| e.event_id != old && e.event_id != item.anchor)
            {
                item.boundary.clone_from(&event.event_id);
                if event.is_reply(&item.own) {
                    // Advancing the timeline and recording the pending delivery are one commit.
                    item.state = Phase::Pending;
                    let body = event.body();
                    item.event = Some(event.event_id);
                    item.reply = Some(Reply {
                        sender: event.sender,
                        body,
                    });
                    break;
                }
            }
            if item.state == Phase::Watching && item.boundary == old && next.is_none() {
                return Ok(self.load(id)?.0);
            }
            item.cursor = next;
            if self.save(&item, version)? && item.state == Phase::Pending {
                return Ok(self.load(id)?.0);
            }
        }
        Ok(self.load(id)?.0)
    }

    fn context(&self, room: &str, event: &str, limit: u32) -> Result<EventContext> {
        let ctx: EventContext = self.matrix.get(&format!(
            "{API}/rooms/{}/context/{}?limit={limit}",
            enc(room),
            enc(event)
        ))?;
        ensure!(
            ctx.event.event_id == event,
            "Matrix returned a different anchor"
        );
        check_room(room, std::slice::from_ref(&ctx.event))?;
        Ok(ctx)
    }

    fn ack(&self, id: i64, event: &str) -> Result<Value> {
        loop {
            let (mut item, version) = self.load(id)?;
            ensure!(
                item.event.as_deref() == Some(event),
                "that event is not this wait’s reply"
            );
            if item.state == Phase::Acknowledged {
                return Ok(serde_json::to_value(item.view(false))?);
            }
            ensure!(
                item.state == Phase::Pending,
                "this wait has no pending reply"
            );
            item.state = Phase::Acknowledged;
            item.cursor = None;
            item.reply = None;
            if self.save(&item, version)? {
                return Ok(serde_json::to_value(item.view(false))?);
            }
        }
    }

    fn cancel(&self, id: i64) -> Result<Value> {
        loop {
            let (mut item, version) = self.load(id)?;
            if matches!(item.state, Phase::Acknowledged | Phase::Cancelled) {
                return Ok(serde_json::to_value(item.view(false))?);
            }
            item.state = Phase::Cancelled;
            item.cursor = None;
            item.reply = None;
            if self.save(&item, version)? {
                return Ok(serde_json::to_value(item.view(false))?);
            }
        }
    }
}

fn decode_wait(id: i64, json: &str) -> Result<Wait> {
    let mut item: Wait = serde_json::from_str(json)?;
    item.id = id;
    Ok(item)
}

#[derive(Deserialize)]
struct EventContext {
    event: Event,
    #[serde(default)]
    events_after: Vec<Event>,
    end: Option<String>,
}

#[derive(Deserialize)]
struct Page {
    chunk: Vec<Event>,
    end: Option<String>,
}

#[derive(Deserialize)]
struct Event {
    event_id: String,
    room_id: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    sender: String,
    #[serde(default)]
    content: Value,
    #[serde(default)]
    unsigned: Value,
}

impl Event {
    fn body(&self) -> String {
        self.content["body"].as_str().unwrap_or_default().to_owned()
    }

    fn is_reply(&self, own: &[String]) -> bool {
        self.kind == "m.room.message"
            && valid_mxid(&self.sender)
            && !own.contains(&self.sender)
            && self.unsigned.get("redacted_because").is_none()
            && self
                .content
                .pointer("/m.relates_to/rel_type")
                .and_then(Value::as_str)
                != Some("m.replace")
            && self.content["msgtype"]
                .as_str()
                .is_some_and(|kind| kind != "m.notice")
            && self.content["body"]
                .as_str()
                .is_some_and(|body| !body.trim().is_empty())
    }
}

fn check_room(room: &str, events: &[Event]) -> Result<()> {
    if events
        .iter()
        .any(|e| e.room_id.as_deref().is_some_and(|id| id != room) || !valid_id(&e.event_id, '$'))
    {
        bail!("Matrix returned an event outside the requested timeline");
    }
    Ok(())
}

fn valid_id(value: &str, prefix: char) -> bool {
    (2..=1024).contains(&value.len())
        && value.starts_with(prefix)
        && !value.chars().any(char::is_whitespace)
}

fn valid_mxid(value: &str) -> bool {
    valid_id(value, '@')
        && value
            .split_once(':')
            .is_some_and(|(name, server)| name.len() > 1 && !server.is_empty())
}
