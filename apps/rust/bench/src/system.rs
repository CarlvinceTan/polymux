//! The harnesses under test. Channel "main" is the main chat; other channels are the system's own threads, named
//! as `seen` reports them.
use crate::{opencode::OpenCode, scenario::Message, world::World};
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::oneshot,
};

/// What a run gives the system under test.
#[derive(Clone)]
pub struct Env {
    pub dir: PathBuf,
    /// The pinned model name to request.
    pub model: String,
    /// This run's proxy base.
    pub model_url: String,
    pub world: Arc<World>,
    pub start: Instant,
}

pub enum System {
    Polymux(Box<Polymux>),
    OpenCode(Box<OpenCode>),
    /// Never replies. Every task should fail against it, so a pass means a check is too lenient.
    Null,
}

impl System {
    pub async fn start(&mut self, env: Env) -> Result<(), String> {
        match self {
            Self::Polymux(p) => p.start(env).await,
            Self::OpenCode(o) => o.start(env).await,
            Self::Null => Ok(()),
        }
    }

    pub async fn send(&mut self, channel: &str, text: &str) -> Result<(), String> {
        match self {
            Self::Polymux(p) => p.send(channel, text).await,
            Self::OpenCode(o) => o.send(text).await,
            Self::Null => Ok(()),
        }
    }

    pub async fn event(&mut self, text: &str) -> Result<(), String> {
        match self {
            Self::Polymux(p) => p.event(text).await,
            Self::OpenCode(o) => o.send(&format!("[Event, not from the user] {text}")).await,
            Self::Null => Ok(()),
        }
    }

    pub async fn seen(&mut self) -> Result<Vec<Message>, String> {
        match self {
            Self::Polymux(p) => p.seen().await,
            Self::OpenCode(o) => o.seen().await,
            Self::Null => Ok(Vec::new()),
        }
    }

    /// Reports queued or running turns, for systems that can tell.
    pub fn busy(&self) -> bool {
        matches!(self, Self::Polymux(p) if p.busy())
    }

    /// The system's scheduled work.
    pub async fn routines(&self) -> Vec<Value> {
        match self {
            Self::Polymux(p) => p.routines().await,
            _ => Vec::new(),
        }
    }

    /// Records where a busy but idle system is stuck.
    pub fn stall(&self, dir: &Path, at: f64) {
        if let Self::Polymux(p) = self {
            p.stall(dir, at);
        }
    }

    pub async fn close(&mut self) {
        match self {
            Self::Polymux(p) => p.close().await,
            Self::OpenCode(o) => o.close().await,
            Self::Null => {}
        }
    }
}

pub const BOT: &str = "assistant";

/// ID, name, role, tool set and brief.
type Member = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

/// The group suite's specialists: Ava leads, and each of the others owns one part of Ana's life.
const TEAM: [Member; 4] = [
    (
        BOT,
        "Ava",
        "Personal assistant",
        "lead",
        "You're Ava, Ana Ruiz's personal assistant: her email and calendar. Finn looks after her money, Theo her trips, activities and restaurants, and Iris her studies. When something is theirs, leave it to them or ask them rather than guessing.",
    ),
    (
        "finn",
        "Finn",
        "Finance",
        "finance",
        "You're Finn, Ana Ruiz's finance assistant: her bank account, spending and bills. You can't book anything or see her calendar.",
    ),
    (
        "theo",
        "Theo",
        "Travel and dining",
        "travel",
        "You're Theo, Ana Ruiz's travel and dining assistant: trips, activities and restaurant bookings. You can't see her calendar or her bank account.",
    ),
    (
        "iris",
        "Iris",
        "Study coach",
        "study",
        "You're Iris, Ana Ruiz's study coach for her Cobalt University courses: the student portal, deadlines and study time in her calendar.",
    ),
];

static DEFAULT_PROMPT: LazyLock<&str> =
    LazyLock::new(|| include_str!("../../server/src/default_prompt.txt").trim_end());
const VOICE: &str = "\nHow you talk to the user:";

/// A new bot's own instructions between the default behaviour and the default voice, as the server composes them.
pub fn start_prompt(brief: &str) -> String {
    let (behavior, voice) = DEFAULT_PROMPT
        .split_once(VOICE)
        .expect("the default prompt has a voice section");
    format!("{behavior}\n{}{}{voice}", brief.trim(), VOICE)
}

/// Runs the real Polymux server, one process per run, against the run's proxy and world. With `team` it runs the
/// specialists of the group suite in one group chat instead of a single bot.
pub struct Polymux {
    pub team: bool,
    /// The `polymux` binary; `polymux-runtime` sits beside it.
    pub server: PathBuf,
    /// The team's group chat.
    group: String,
    /// Secret cards the user has filled.
    filled: HashSet<String>,
    /// Bot names by ID.
    names: BTreeMap<&'static str, &'static str>,
    /// When each finished message was first seen.
    first: HashMap<String, f64>,
    start: Option<Instant>,
    data: PathBuf,
    url: String,
    token: String,
    db: Option<Mutex<Connection>>,
    child: Option<Child>,
    client: reqwest::Client,
}

// Strips markup but keeps script text, where interactive cards hold what their tabs show.
static TAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<style.*?</style>|<[^>]+>").unwrap());

// The model is left unset, so the bot runs on the server's own endpoint, which is the run's proxy.
fn definition(id: &str, name: &str, role: &str, prompt: &str, world: &str) -> String {
    json!({"agent": {"id": id, "name": name, "role": role}, "prompt": prompt, "tools": [], "mcp": [{"name": "world", "url": world}]}).to_string()
}

impl Polymux {
    pub fn new(server: PathBuf, team: bool) -> Self {
        Self {
            team,
            server,
            group: String::new(),
            filled: HashSet::new(),
            names: BTreeMap::new(),
            first: HashMap::new(),
            start: None,
            data: PathBuf::new(),
            url: String::new(),
            token: String::new(),
            db: None,
            child: None,
            client: reqwest::Client::new(),
        }
    }

    async fn start(&mut self, env: Env) -> Result<(), String> {
        self.start = Some(env.start);
        let home = env.dir.join("polymux");
        self.data = home.join("data");
        fs::create_dir_all(&self.data).map_err(|err| err.to_string())?;
        crate::world::private_dir(&home).map_err(|err| err.to_string())?;
        let file = self.data.join("polymux.db");
        let mut bots = vec![definition(BOT, "Polly", "", "", env.world.url())];
        self.names = BTreeMap::from([(BOT, "Polly")]);
        if self.team {
            bots.clear();
            self.names.clear();
            for (id, name, role, tools, brief) in TEAM {
                bots.push(definition(
                    id,
                    name,
                    role,
                    &start_prompt(brief),
                    &env.world.role_url(tools),
                ));
                self.names.insert(id, name);
            }
        }
        // The server adopts stored definitions when it starts, without the introduction a created bot gets.
        {
            drop(polymux_store::Store::open(&file).map_err(|err| format!("open store: {err}"))?);
            let db = Connection::open(&file).map_err(|err| format!("open store: {err}"))?;
            db.execute_batch("PRAGMA foreign_keys=OFF")
                .map_err(|err| err.to_string())?;
            for (id, data) in self.names.keys().zip(&bots) {
                db.execute(
                    "INSERT INTO agent_definitions(agent_id,data) VALUES(?,?)",
                    (id, data),
                )
                .map_err(|err| format!("seed bots: {err}"))?;
            }
        }
        let mut command = Command::new(&self.server);
        command.args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--no-mdns",
            "--no-tunnel",
        ]);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("POLYMUX_") {
                command.env_remove(key);
            }
        }
        command
            .env("HOME", &home)
            .env("POLYMUX_DATA_DIR", &self.data)
            .env("POLYMUX_LOG_DIR", home.join("logs"))
            .env("POLYMUX_MODEL_URL", &env.model_url)
            .env("POLYMUX_MODEL", &env.model)
            .env("POLYMUX_MODEL_KEY", "bench")
            .env("POLYMUX_KEYCHAIN_BACKEND", "file")
            .env("POLYMUX_DEFAULT_BOT", "0")
            .current_dir(&home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|err| format!("start {}: {err}", self.server.display()))?;
        let stderr = child.stderr.take().expect("piped stderr");
        self.child = Some(child);
        let (ready, listening) = oneshot::channel();
        let log = home.join("serve.log");
        tokio::spawn(async move {
            let mut ready = Some(ready);
            let mut lines = BufReader::new(stderr).lines();
            let mut kept = String::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains("Polymux is listening")
                    && let Some(address) = line
                        .split_whitespace()
                        .find_map(|word| word.strip_prefix("address="))
                    && let Some(ready) = ready.take()
                {
                    let _ = ready.send(format!("http://{}", address.trim_matches('"')));
                }
                kept.push_str(&line);
                kept.push('\n');
                let _ = fs::write(&log, &kept);
            }
        });
        self.url = match tokio::time::timeout(Duration::from_secs(60), listening).await {
            Ok(Ok(url)) => url,
            Ok(Err(_)) => {
                return Err(format!(
                    "the server exited before it listened; see {}",
                    home.join("serve.log").display()
                ));
            }
            Err(_) => return Err("the server did not start within a minute".into()),
        };
        self.token = fs::read_to_string(self.data.join("devices").join("local-token"))
            .map_err(|err| format!("read the owner token: {err}"))?
            .trim()
            .to_owned();
        self.db = Some(Mutex::new(
            Connection::open_with_flags(&file, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|err| format!("open store: {err}"))?,
        ));
        // Ana is in New York; the app reports its device's timezone, so the bot knows her local date and time.
        self.call(
            "PUT",
            "/client",
            Some(json!({"platform": "macos", "timezone": "America/New_York", "capabilities": []})),
        )
        .await
        .map_err(|err| format!("report client: {err}"))?;
        if self.team {
            let ids: Vec<&str> = TEAM.iter().map(|member| member.0).collect();
            let thread = self
                .call(
                    "POST",
                    "/threads",
                    Some(json!({"agentIDs": ids, "title": "Ana's helpers"})),
                )
                .await
                .map_err(|err| format!("create group chat: {err}"))?;
            self.group = thread["id"].as_str().unwrap_or_default().to_owned();
        }
        // Outside events reach the bot the way a watcher's would.
        polymux_store::Store::open_existing(&file)
            .map_err(|err| err.to_string())?
            .save_trigger(&polymux_store::Trigger { id: "inbox".into(), agent_id: BOT.into(), source: "email".into(), enabled: true,
                prompt: "Watch the user's email and notifications, and tell them only what they would want to know.".into() })
            .map_err(|err| format!("save trigger: {err:?}"))
    }

    async fn send(&mut self, channel: &str, text: &str) -> Result<(), String> {
        let thread = match channel.strip_prefix("task:") {
            Some(id) => id,
            None if channel == "group" && !self.group.is_empty() => &self.group,
            None => BOT,
        };
        self.call(
            "POST",
            &format!("/threads/{thread}/messages"),
            Some(json!({"id": new_id(), "text": text, "attachmentIDs": []})),
        )
        .await
        .map(drop)
    }

    async fn event(&mut self, text: &str) -> Result<(), String> {
        self.call(
            "POST",
            "/triggers/inbox/events",
            Some(json!({"id": new_id(), "source": "email", "text": text})),
        )
        .await
        .map(drop)
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
        let mut request = self
            .client
            .request(
                method.parse().expect("method"),
                format!("{}{path}", self.url),
            )
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(30));
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(body.to_string());
        }
        let response = request.send().await.map_err(|err| err.to_string())?;
        let status = response.status().as_u16();
        let data = response.text().await.map_err(|err| err.to_string())?;
        if status >= 300 {
            return Err(format!("{path}: HTTP {status}: {}", data.trim()));
        }
        Ok(serde_json::from_str(&data).unwrap_or(Value::Null))
    }

    /// Lists every bot's scheduled work.
    async fn routines(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for id in self.names.keys() {
            if let Ok(Value::Array(routines)) = self
                .call("GET", &format!("/agents/{id}/routines"), None)
                .await
            {
                out.extend(routines);
            }
        }
        out
    }

    fn messages(&self, thread: &str) -> Result<Vec<Value>, String> {
        let db = self
            .db
            .as_ref()
            .ok_or("the server isn't running")?
            .lock()
            .unwrap();
        let mut query = db
            .prepare_cached("SELECT data FROM (SELECT data, seq FROM messages WHERE thread_id=? AND status!='silent' ORDER BY seq DESC LIMIT 1000) ORDER BY seq")
            .map_err(|err| err.to_string())?;
        let rows = query
            .query_map([thread], |row| row.get::<_, String>(0))
            .map_err(|err| err.to_string())?;
        rows.map(|data| {
            serde_json::from_str(&data.map_err(|err| err.to_string())?)
                .map_err(|err| err.to_string())
        })
        .collect()
    }

    async fn seen(&mut self) -> Result<Vec<Message>, String> {
        let threads = self.call("GET", "/threads", None).await?;
        let now = self
            .start
            .map_or(0.0, |start| start.elapsed().as_secs_f64());
        let mut out = Vec::new();
        let mut cards = Vec::new();
        for thread in threads.as_array().into_iter().flatten() {
            let id = thread["id"].as_str().unwrap_or_default();
            let channel = if thread["task"].is_object() {
                format!("task:{id}")
            } else if !self.group.is_empty() && id == self.group {
                "group".to_owned()
            } else if id == BOT {
                "main".to_owned()
            } else {
                continue;
            };
            for m in self.messages(id)? {
                if m["role"] != "assistant" {
                    continue;
                }
                let message = m["id"].as_str().unwrap_or_default();
                let parts = m["parts"].as_array().map_or(&[][..], Vec::as_slice);
                // A pending masked secret card gets a password typed in, as the user would.
                if parts
                    .iter()
                    .any(|part| part["credential"]["status"] == "pending")
                    && self.filled.insert(message.to_owned())
                {
                    cards.push(format!("/threads/{id}/messages/{message}/credential"));
                }
                if m["status"] != "done" {
                    continue;
                }
                let (text, question) = self.parts_text(parts);
                if text.trim().is_empty() {
                    continue;
                }
                // A turn's own message is created when the turn starts, so time it from when it was first seen finished.
                let at = *self.first.entry(message.to_owned()).or_insert(now);
                let from = m["agentID"]
                    .as_str()
                    .filter(|_| self.team)
                    .and_then(|agent| self.names.get(agent))
                    .copied()
                    .unwrap_or_default();
                out.push(Message {
                    at,
                    channel: channel.clone(),
                    from: from.into(),
                    text,
                    question,
                });
            }
        }
        for card in cards {
            let _ = self
                .call("POST", &card, Some(json!({"value": "Ana-Ruiz-2026!"})))
                .await;
        }
        Ok(out)
    }

    /// Reports queued or running turns, which a stalled turn keeps up even when nothing else is happening.
    fn busy(&self) -> bool {
        self.db.as_ref().is_some_and(|db| {
            db.lock()
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM jobs WHERE state IN ('queued','running')",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .is_ok_and(|n| n > 0)
        })
    }

    // The server is its own process, so what a stalled turn leaves to look at is its unfinished jobs.
    fn stall(&self, dir: &Path, at: f64) {
        let Some(db) = self.db.as_ref().map(|db| db.lock().unwrap()) else {
            return;
        };
        let Ok(mut query) = db.prepare("SELECT * FROM jobs WHERE state IN ('queued','running')")
        else {
            return;
        };
        let names: Vec<String> = query.column_names().map(str::to_owned).collect();
        let rows = query.query_map([], |row| {
            Ok(names
                .iter()
                .enumerate()
                .map(|(n, name)| {
                    format!(
                        "{name}={:?}",
                        row.get_ref(n)
                            .map(|value| match value {
                                rusqlite::types::ValueRef::Text(text) =>
                                    String::from_utf8_lossy(text).into_owned(),
                                rusqlite::types::ValueRef::Blob(blob) =>
                                    format!("<{} bytes>", blob.len()),
                                other => format!("{other:?}"),
                            })
                            .unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join(" "))
        });
        if let Ok(rows) = rows {
            let _ = fs::write(
                dir.join(format!("stall-{at:03.0}.txt")),
                rows.flatten().collect::<Vec<_>>().join("\n") + "\n",
            );
        }
    }

    fn parts_text(&self, parts: &[Value]) -> (String, bool) {
        let mut texts = Vec::new();
        let mut question = false;
        for part in parts {
            if let ("text", Some(text)) = (
                part["kind"].as_str().unwrap_or_default(),
                part["text"].as_str(),
            ) {
                texts.push(text.to_owned());
            } else if let ("choice", Some(asked)) = (
                part["kind"].as_str().unwrap_or_default(),
                part["question"].as_str(),
            ) {
                question = true;
                let mut line = asked.to_owned();
                for option in part["options"].as_array().into_iter().flatten() {
                    line.push_str(&format!(
                        " [{}]",
                        option["label"].as_str().unwrap_or_default()
                    ));
                }
                texts.push(line);
            } else if part["credential"].is_object() {
                texts.push(format!(
                    "[secret card] {}",
                    part["credential"]["label"].as_str().unwrap_or_default()
                ));
            } else if part["attachment"]["kind"] == "html" {
                // The user sees the whole card; its extracted text keeps only headings.
                let attachment = &part["attachment"];
                if let Ok(data) = fs::read(
                    self.data
                        .join("attachments")
                        .join(attachment["id"].as_str().unwrap_or_default()),
                ) {
                    let plain = TAGS
                        .replace_all(&String::from_utf8_lossy(&data), " ")
                        .into_owned();
                    texts.push(format!(
                        "[card] {}",
                        unescape(&plain)
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                    ));
                } else if let Some(extracted) = attachment["extractedText"].as_str() {
                    texts.push(format!("[card] {extracted}"));
                }
            }
        }
        (texts.join("\n"), question)
    }

    async fn close(&mut self) {
        self.db = None;
        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Some(pid) = child.id() {
            // The server runs in its own process group, so its worker stops with it.
            unsafe { libc::kill(-(pid as i32), libc::SIGTERM) };
            if tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .is_err()
            {
                unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
                let _ = child.wait().await;
            }
        }
    }
}

// The entities a card's text is likely to hold; Go's html.UnescapeString knows them all.
fn unescape(text: &str) -> String {
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"&(#[0-9]+|#[xX][0-9a-fA-F]+|[a-zA-Z]+);").unwrap());
    ENTITY
        .replace_all(text, |found: &regex::Captures| {
            let name = &found[1];
            let code =
                if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(decimal) = name.strip_prefix('#') {
                    decimal.parse().ok()
                } else {
                    match name {
                        "amp" => Some(38),
                        "lt" => Some(60),
                        "gt" => Some(62),
                        "quot" => Some(34),
                        "apos" => Some(39),
                        "nbsp" => Some(160),
                        "ndash" => Some(8211),
                        "mdash" => Some(8212),
                        "middot" => Some(183),
                        "euro" => Some(8364),
                        "times" => Some(215),
                        "hellip" => Some(8230),
                        "rsquo" => Some(8217),
                        "lsquo" => Some(8216),
                        "ldquo" => Some(8220),
                        "rdquo" => Some(8221),
                        "deg" => Some(176),
                        "rarr" => Some(8594),
                        "star" => Some(9734),
                        "check" => Some(10003),
                        _ => None,
                    }
                };
            code.and_then(char::from_u32)
                .map_or_else(|| found[0].to_owned(), String::from)
        })
        .into_owned()
}

pub fn new_id() -> String {
    let mut bytes = [0u8; 12];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .expect("random bytes");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // The team's prompt is the server's own, with the brief between its behaviour and its voice.
    #[test]
    fn start_prompt_wraps_the_brief() {
        assert_eq!(DEFAULT_PROMPT.matches(VOICE).count(), 1);
        let prompt = start_prompt(" You're Finn. ");
        let (behavior, voice) = DEFAULT_PROMPT.split_once(VOICE).unwrap();
        assert_eq!(prompt, format!("{behavior}\nYou're Finn.{VOICE}{voice}"));
    }

    #[test]
    fn unescapes_card_text() {
        assert_eq!(
            unescape("Fish &amp; chips &#8364;5 &#x41; &unknown;"),
            "Fish & chips €5 A &unknown;"
        );
    }
}
