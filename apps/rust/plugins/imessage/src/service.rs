//! The plugin's running parts: the reader thread that turns new rows into messages for Polymux, the routes Polymux
//! calls (`/send`, `/trigger`, `/status`), and the paced queue that sends replies.

use crate::client::Client;
use crate::config::{self, Allowlist, Watched};
use crate::macos::{self, Automation};
use crate::outbox::{self, Entry, Outbox};
use crate::reader::{self, Reader, Row, normalise};
use crate::send::{self, AppleScript, Cap, Item, Sender, Target};
use crate::Options;
use polymux_plugin_kit::{App, Incoming, Reply, Route, bytes_reply, log, read_body, status};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The most inbound messages remembered for routing a reply back to the chat it came from.
const ROUTES: usize = 500;
/// Files sent to Messages are kept this long, so Messages can finish with them.
const OUTBOX_DAYS: u64 = 1;

/// A linked handle, as the server last described it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Link {
    pub thread: String,
    pub role: String,
    pub bot_id: String,
    pub bot_name: String,
}

impl Link {
    fn owner(&self) -> bool {
        self.role == "owner"
    }

    fn from_reply(value: &serde_json::Value) -> Option<Self> {
        Some(Self {
            thread: value["threadID"].as_str()?.to_owned(),
            role: value["role"].as_str()?.to_owned(),
            bot_id: value["bot"]["id"].as_str()?.to_owned(),
            bot_name: value["bot"]["name"].as_str().unwrap_or_default().to_owned(),
        })
    }
}

/// An approval waiting for the owner's code: the codes for allowing once and for denying.
#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    allow: Option<String>,
    deny: Option<String>,
}

pub struct Plugin {
    data: PathBuf,
    client: Client,
    sender: Arc<dyn Sender>,
    stub: bool,
    automation: Mutex<Automation>,
    reading: bool,
    links: Mutex<BTreeMap<String, Link>>,
    allow: Mutex<Watched<Allowlist>>,
    settings: Mutex<Watched<u32>>,
    cards: Mutex<BTreeMap<String, Vec<Card>>>,
    /// Recent inbound messages by GUID: where a reply goes, and the row it holds until sent.
    routes: Mutex<VecDeque<(String, Target, i64)>>,
    outbox: Mutex<Outbox>,
    queued: tokio::sync::Notify,
    /// The row being handled and how many notes it has sent, so each note has a stable id.
    current: Mutex<Option<(String, i64, u32)>>,
    wake: std::sync::mpsc::SyncSender<()>,
}

/// The UTC day, for the daily cap.
fn today() -> String {
    let days = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() / 86_400) as i64;
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// A pairing code someone texted: eight letters from the server's alphabet, spaces and dashes ignored.
pub fn pair_code(text: &str) -> Option<String> {
    let code: String = text.chars().filter(|c| !c.is_whitespace() && *c != '-').flat_map(char::to_uppercase).collect();
    (code.len() == 8 && code.bytes().all(|b| b"ABCDEFGHJKMNPQRSTUVWXYZ23456789".contains(&b))).then_some(code)
}

/// An answer to an approval: `Y-ABC123` allows once, `N-ABC123` denies.
pub fn answer(text: &str) -> Option<(bool, String)> {
    let text = text.trim();
    let (letter, code) = text.split_once('-')?;
    let allow = match letter {
        "Y" | "y" => true,
        "N" | "n" => false,
        _ => return None,
    };
    let code = code.trim().to_uppercase();
    (code.len() == 6 && code.bytes().all(|b| b.is_ascii_alphanumeric())).then_some((allow, code))
}

/// Whether a group message is addressed to the bot: `@Name` anywhere, or the name leading the message.
pub fn mentions(text: &str, name: &str) -> bool {
    let name = name.trim().to_lowercase();
    if name.is_empty() {
        return false;
    }
    let text = text.trim().to_lowercase();
    let leads = text.strip_prefix(&name).is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_alphanumeric()));
    leads || text.contains(&format!("@{name}"))
}

/// The text of an approval card sent to the owner.
pub fn card_text(bot: &str, approval: &serde_json::Value) -> (String, Card) {
    let mut card = Card { allow: None, deny: None };
    let mut lines = vec![format!("{bot} asks: {}", approval["title"].as_str().unwrap_or("Approve this?"))];
    if let Some(detail) = approval["detail"].as_str().filter(|d| !d.is_empty()) {
        lines.push(detail.to_owned());
    }
    let mut choices = Vec::new();
    for option in approval["options"].as_array().into_iter().flatten() {
        let code = option["code"].as_str().unwrap_or_default().to_owned();
        match option["outcome"].as_str() {
            Some("allow_once") if card.allow.is_none() => {
                choices.push(format!("Y-{code} to allow once"));
                card.allow = Some(code);
            }
            Some("deny") if card.deny.is_none() => {
                choices.push(format!("N-{code} to deny"));
                card.deny = Some(code);
            }
            _ => {}
        }
    }
    if !choices.is_empty() {
        lines.push(format!("Reply {}.", choices.join(" or ")));
    }
    let in_app: Vec<&str> = approval["inApp"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).collect();
    if !in_app.is_empty() {
        lines.push(format!("Only in the app: {}.", in_app.join(", ")));
    }
    (lines.join("\n"), card)
}

impl Plugin {
    fn save_links(&self, links: &BTreeMap<String, Link>) {
        let _ = std::fs::write(self.data.join("links.json"), serde_json::to_vec_pretty(links).unwrap());
    }

    fn set_link(&self, handle: &str, link: Option<Link>) {
        let mut links = self.links.lock().unwrap();
        match link {
            Some(link) => links.insert(handle.to_owned(), link),
            None => links.remove(handle),
        };
        self.save_links(&links);
    }

    fn link(&self, handle: &str) -> Option<Link> {
        self.links.lock().unwrap().get(handle).cloned()
    }

    fn allowlist(&self) -> Allowlist {
        let mut allow = self.allow.lock().unwrap();
        if let Err(error) = allow.refresh() {
            log("WARN", "allowlist.json isn't valid, so no handle is read", &[("error", &error)]);
        }
        allow.value.clone()
    }

    /// A person must be listed; a group is answered only while someone is.
    fn may_reach(&self, target: &Target) -> bool {
        let allow = self.allowlist();
        match target {
            Target::Handle(handle) => allow.allows(handle),
            Target::Chat(_) => !allow.handles.is_empty(),
        }
    }

    fn queue(&self, id: String, target: Target, item: Item, row: Option<i64>) {
        if self.outbox.lock().unwrap().push(Entry { id, target, item, row, attempts: 0 }) {
            self.queued.notify_one();
        }
    }

    /// The plugin's own answer to the row being handled.
    fn note(&self, target: &Target, text: &str) {
        let (id, row) = match self.current.lock().unwrap().as_mut() {
            Some((guid, row, count)) => {
                *count += 1;
                (format!("{guid}:note:{count}"), Some(*row))
            }
            None => (format!("note:{}", polymux_plugin_kit::random_text()), None),
        };
        self.queue(id, target.clone(), Item::Text(format!("Polymux: {text}")), row);
    }

    /// Handles a row once: rows already passed to Polymux are skipped when read again after a restart.
    pub async fn handle(&self, row: Row) {
        if self.outbox.lock().unwrap().handled(&row.guid) {
            return;
        }
        let guid = row.guid.clone();
        *self.current.lock().unwrap() = Some((guid.clone(), row.rowid, 0));
        self.row(row).await;
        *self.current.lock().unwrap() = None;
        self.outbox.lock().unwrap().mark_handled(&guid);
    }

    /// One new row from an allowed handle.
    pub async fn row(&self, row: Row) {
        let handle = normalise(&row.handle);
        let allow = self.allowlist();
        if !allow.allows(&handle) {
            return;
        }
        let link = self.link(&handle);
        let target = match &row.chat {
            // In a group, only a linked handle's mention of its bot is answered, and only while the owner is there.
            Some(chat) if chat.group => {
                let Some(link) = &link else { return };
                if !chat.owner_present || !mentions(&row.text, &link.bot_name) {
                    return;
                }
                Target::Chat(chat.guid.clone())
            }
            _ => Target::Handle(row.handle.clone()),
        };
        let Some(link) = link else {
            if let (Some(code), Target::Handle(_)) = (pair_code(&row.text), &target) {
                self.pair(&handle, &code, &target).await;
            }
            return;
        };
        if !allow.allows_bot(&handle, &link.bot_id, &link.bot_name) {
            return;
        }
        let text = row.text.trim();
        if text.starts_with('/') && self.command(&handle, &link, text, &target).await {
            return;
        }
        if let Some((allowing, code)) = answer(text).filter(|_| link.owner() && matches!(target, Target::Handle(_))) {
            self.approve(&handle, allowing, &code, &target).await;
            return;
        }
        self.forward(&handle, &link, &row, target).await;
    }

    async fn pair(&self, handle: &str, code: &str, target: &Target) {
        let answer = match self.client.post("/threads/link", &serde_json::json!({ "handle": handle, "code": code })).await {
            Ok(answer) => answer,
            Err(error) => return log("WARN", "pairing failed", &[("error", &error)]),
        };
        let Some(link) = answer.ok().then(|| Link::from_reply(&answer.json())).flatten() else {
            return self.note(target, "That code is wrong, used or expired.");
        };
        // An owner's link waits for the owner to approve it in the app; `linked` on /send finishes it.
        if answer.json()["pending"] == true {
            return self.note(target, &format!("Approve linking this handle to {} in the Polymux app.", link.bot_name));
        }
        if !self.allowlist().allows_bot(handle, &link.bot_id, &link.bot_name) {
            return self.note(target, &format!("This handle isn't allowed to talk to {}.", link.bot_name));
        }
        let name = link.bot_name.clone();
        self.set_link(handle, Some(link));
        self.note(target, &format!("Linked to {name}."));
    }

    /// `/bots`, `/bot [name]`, `/new` and `/stop`, for the owner's own handle. False when the text isn't one.
    async fn command(&self, handle: &str, link: &Link, text: &str, target: &Target) -> bool {
        let (name, rest) = text.split_once(char::is_whitespace).map_or((text, ""), |(n, r)| (n, r.trim()));
        if !matches!(name, "/bots" | "/bot" | "/new" | "/stop") {
            return false;
        }
        if !link.owner() {
            self.note(target, "Only the owner can use commands.");
            return true;
        }
        let body = |extra: serde_json::Value| {
            let mut body = serde_json::json!({ "handle": handle });
            if let (Some(body), serde_json::Value::Object(extra)) = (body.as_object_mut(), extra) {
                body.extend(extra);
            }
            body
        };
        match (name, rest) {
            ("/bot", "") => self.note(target, &format!("You're talking to {}.", link.bot_name)),
            ("/bots", _) | ("/bot", _) => {
                let Ok(answer) = self.client.post("/threads/bots", &body(serde_json::json!({}))).await else {
                    return { self.note(target, "Polymux isn't reachable."); true };
                };
                let allow = self.allowlist();
                let mut bots: Vec<(String, String)> = answer.json()["bots"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| Some((b["id"].as_str()?.to_owned(), b["name"].as_str()?.to_owned())))
                    .filter(|(id, name)| allow.allows_bot(handle, id, name))
                    .collect();
                bots.sort_by_key(|(_, name)| name.to_lowercase());
                if name == "/bots" {
                    let list: Vec<String> = bots
                        .iter()
                        .map(|(id, bot)| if *id == link.bot_id { format!("{bot} (current)") } else { bot.clone() })
                        .collect();
                    self.note(target, &format!("Bots: {}.", list.join(", ")));
                    return true;
                }
                let wanted = rest.to_lowercase();
                let Some((id, _)) = bots.iter().find(|(id, bot)| bot.to_lowercase() == wanted || id.to_lowercase() == wanted) else {
                    self.note(target, &format!("No bot named {rest}."));
                    return true;
                };
                let moved = self.client.post("/threads/switch", &body(serde_json::json!({ "bot": id }))).await;
                match moved.ok().filter(|a| a.ok()).and_then(|a| Link::from_reply(&a.json())) {
                    Some(next) => {
                        let name = next.bot_name.clone();
                        self.set_link(handle, Some(next));
                        self.note(target, &format!("Now talking to {name}."));
                    }
                    None => self.note(target, "That didn't work."),
                }
            }
            ("/new", _) => {
                let made = self.client.post("/threads/new", &body(serde_json::json!({}))).await;
                match made.ok().filter(|a| a.ok()).and_then(|a| Link::from_reply(&a.json())) {
                    Some(next) => {
                        let name = next.bot_name.clone();
                        self.set_link(handle, Some(next));
                        self.note(target, &format!("New conversation with {name}. Send /bot {name} to go back."));
                    }
                    None => self.note(target, "That didn't work."),
                }
            }
            _ => {
                let stopped = self.client.post("/threads/stop", &body(serde_json::json!({}))).await;
                let done = stopped.is_ok_and(|a| a.ok());
                self.note(target, if done { "Stopped." } else { "That didn't work." });
            }
        }
        true
    }

    async fn approve(&self, handle: &str, allowing: bool, code: &str, target: &Target) {
        let matched = self.cards.lock().unwrap().get(handle).is_some_and(|cards| {
            cards.iter().any(|card| if allowing { card.allow.as_deref() == Some(code) } else { card.deny.as_deref() == Some(code) })
        });
        if !matched {
            return self.note(target, "That code is wrong, used or expired.");
        }
        let answer = self.client.post("/threads/approve", &serde_json::json!({ "handle": handle, "code": code })).await;
        if answer.is_ok_and(|a| a.ok()) {
            if let Some(cards) = self.cards.lock().unwrap().get_mut(handle) {
                cards.retain(|card| card.allow.as_deref() != Some(code) && card.deny.as_deref() != Some(code));
            }
            self.note(target, if allowing { "Allowed once." } else { "Denied." });
        } else {
            self.note(target, "That code is wrong, used or expired.");
        }
    }

    async fn forward(&self, handle: &str, link: &Link, row: &Row, target: Target) {
        let mut ids = Vec::new();
        for file in &row.files {
            if !file.path.is_file() || std::fs::metadata(&file.path).map_or(true, |m| m.len() > 100 << 20) {
                continue;
            }
            match self.client.upload(&file.path, &file.name, &file.mime).await {
                Ok(answer) if answer.ok() => ids.extend(answer.json()["id"].as_str().map(str::to_owned)),
                Ok(answer) => log("WARN", "upload refused", &[("status", &answer.status.to_string())]),
                Err(error) => log("WARN", "upload failed", &[("error", &error)]),
            }
        }
        if row.text.is_empty() && ids.is_empty() {
            return;
        }
        {
            let mut routes = self.routes.lock().unwrap();
            routes.push_back((row.guid.clone(), target, row.rowid));
            while routes.len() > ROUTES {
                routes.pop_front();
            }
            let _ = std::fs::write(self.data.join("routes.json"), serde_json::to_vec(&*routes).unwrap());
        }
        let body = serde_json::json!({ "handle": handle, "id": row.guid, "sender": handle, "text": row.text, "attachments": ids });
        match self.client.post("/threads/inbound", &body).await {
            Ok(answer) if answer.status == 404 => {
                log("INFO", "handle no longer linked", &[("bot", &link.bot_name)]);
                self.set_link(handle, None);
            }
            Ok(answer) if !answer.ok() => log("WARN", "inbound refused", &[("status", &answer.status.to_string())]),
            Ok(_) => {}
            Err(error) => log("WARN", "inbound failed", &[("error", &error)]),
        }
    }

    /// Polymux's `/send`: a reply or an approval for a linked handle.
    async fn outgoing(&self, body: serde_json::Value) -> u16 {
        let handle = normalise(body["handle"].as_str().unwrap_or_default());
        if body["type"] == "linked" {
            return self.linked(&handle, &body);
        }
        let Some(link) = self.link(&handle) else { return 404 };
        if !self.allowlist().allows_bot(&handle, &link.bot_id, &link.bot_name) {
            return 403;
        }
        let direct = Target::Handle(handle.clone());
        if body["type"] == "approval" {
            if !link.owner() {
                return 403;
            }
            let (text, card) = card_text(&link.bot_name, &body["approval"]);
            let id = format!("{}:approval:{}", body["messageID"].as_str().unwrap_or_default(), card.allow.clone().or(card.deny.clone()).unwrap_or_default());
            self.cards.lock().unwrap().entry(handle).or_default().push(card);
            self.queue(id, direct, Item::Text(text), None);
            return 200;
        }
        // A reply to a group message goes back to that group; everything else to the handle alone.
        let Some(message) = body["messageID"].as_str().filter(|id| !id.is_empty()) else { return 400 };
        // Keyed by recipient too, so one message sent to two handles is two sends; only a retry to the same one is not.
        let message = format!("{message}:{handle}");
        let route = body["replyTo"]
            .as_str()
            .and_then(|id| self.routes.lock().unwrap().iter().find(|(guid, ..)| guid == id).map(|(_, t, row)| (t.clone(), *row)));
        let (target, row) = route.map_or((direct, None), |(target, row)| (target, Some(row)));
        if let Some(text) = body["text"].as_str().filter(|t| !t.trim().is_empty()) {
            self.queue(format!("{message}:text"), target.clone(), Item::Text(format!("{}: {text}", link.bot_name)), row);
        }
        for file in body["attachments"].as_array().into_iter().flatten() {
            let (Some(id), Some(name)) = (file["id"].as_str(), file["name"].as_str()) else { continue };
            match self.fetch(id, name).await {
                Ok(path) => self.queue(format!("{message}:file:{id}"), target.clone(), Item::File(path), row),
                Err(error) => log("WARN", "attachment fetch failed", &[("error", &error)]),
            }
        }
        200
    }

    /// The owner approved linking `handle` in the app.
    fn linked(&self, handle: &str, body: &serde_json::Value) -> u16 {
        let Some(link) = Link::from_reply(body) else { return 400 };
        if !self.allowlist().allows_bot(handle, &link.bot_id, &link.bot_name) {
            return 403;
        }
        // Polymux repeats this only when the plugin didn't answer, so each one is its own note.
        let id = format!("linked:{}", polymux_plugin_kit::random_text());
        let name = link.bot_name.clone();
        self.set_link(handle, Some(link));
        self.queue(id, Target::Handle(handle.to_owned()), Item::Text(format!("Polymux: Linked to {name}.")), None);
        200
    }

    /// Saves an attachment the bot sent where Messages can read it.
    async fn fetch(&self, id: &str, name: &str) -> Result<PathBuf, String> {
        if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err("bad attachment id".into());
        }
        let answer = self.client.get(&format!("/attachments/{id}/content")).await?;
        if !answer.ok() {
            return Err(format!("status {}", answer.status));
        }
        let safe: String = name.chars().map(|c| if c == '/' || c == '\0' || c == ':' { '_' } else { c }).collect();
        let dir = self.data.join("outbox").join(id);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(if safe.trim().is_empty() || safe.starts_with('.') { "attachment".into() } else { safe });
        std::fs::write(&path, &answer.body).map_err(|e| e.to_string())?;
        Ok(path)
    }

    fn sweep_outbox(&self) {
        let Ok(entries) = std::fs::read_dir(self.data.join("outbox")) else { return };
        for entry in entries.flatten() {
            let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
            if old.is_some_and(|age| age > Duration::from_secs(OUTBOX_DAYS * 86_400)) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    fn status(&self) -> serde_json::Value {
        let cap = self.daily_cap();
        let used = Cap::new(&self.data.join("sent"), cap).used(&today());
        let allow_file = self.data.join("allowlist.json");
        let allow_error = {
            let mut allow = self.allow.lock().unwrap();
            let _ = allow.refresh();
            allow.error.clone()
        };
        serde_json::json!({
            "fullDiskAccess": self.reading,
            "automation": self.automation.lock().unwrap().name(),
            "reading": self.reading,
            "sending": self.automation.lock().unwrap().may_send(),
            "sentToday": used,
            "dailyCap": cap,
            "handles": self.allowlist().handles.len(),
            "links": self.links.lock().unwrap().len(),
            // The allowlist as written, for the page to show; it's edited in the file itself.
            "allowlist": {
                "path": allow_file.display().to_string(),
                "text": std::fs::read_to_string(&allow_file).ok(),
                "error": allow_error,
            },
        })
    }

    fn daily_cap(&self) -> u32 {
        let mut settings = self.settings.lock().unwrap();
        if let Err(error) = settings.refresh() {
            log("WARN", "daily-cap isn't valid, so the default applies", &[("error", &error)]);
        }
        settings.value
    }
}

impl App for Plugin {
    const ROUTES: &'static [Route] = &[
        Route { method: "GET", pattern: "/health" },
        Route { method: "GET", pattern: "/status" },
        Route { method: "POST", pattern: "/send" },
        Route { method: "POST", pattern: "/trigger" },
    ];

    async fn handle(&self, route: usize, _params: Vec<String>, body: Incoming) -> Reply {
        match route {
            0 => bytes_reply("{}"),
            1 => bytes_reply(&self.status().to_string()),
            2 => {
                let body: serde_json::Value = serde_json::from_slice(&read_body(body, 1 << 20).await).unwrap_or_default();
                status(self.outgoing(body).await)
            }
            _ => {
                // Once a minute: read anything FSEvents missed, recheck Automation without asking, sweep old files.
                let _ = self.wake.try_send(());
                if !self.stub {
                    *self.automation.lock().unwrap() = macos::automation();
                }
                self.sweep_outbox();
                bytes_reply("{}")
            }
        }
    }
}

/// Sends what's queued, one at a time, at a person's pace and within the daily cap.
async fn sending(plugin: Arc<Plugin>) {
    loop {
        let Some(Entry { id, target, item, .. }) = plugin.outbox.lock().unwrap().next() else {
            plugin.queued.notified().await;
            continue;
        };
        if !plugin.automation.lock().unwrap().may_send() {
            log("WARN", "not sent: Messages can't be automated", &[("id", &id)]);
            plugin.outbox.lock().unwrap().finish(&id);
            continue;
        }
        tokio::time::sleep(send::pause(&item)).await;
        // The allowlist is checked again as each send goes, so emptying or breaking it stops what's queued too.
        if !plugin.may_reach(&target) {
            log("WARN", "not sent: the recipient isn't in allowlist.json", &[("id", &id)]);
            plugin.outbox.lock().unwrap().finish(&id);
            continue;
        }
        let cap = Cap::new(&plugin.data.join("sent"), plugin.daily_cap());
        if !cap.take(&today()) {
            log("WARN", "not sent: the daily cap is reached", &[("cap", &cap.limit.to_string()), ("id", &id)]);
            plugin.outbox.lock().unwrap().finish(&id);
            continue;
        }
        plugin.outbox.lock().unwrap().start(&id);
        let sender = plugin.sender.clone();
        let sent = tokio::task::spawn_blocking(move || sender.send(&target, &item)).await;
        match sent.map_err(|e| e.to_string()) {
            Ok(Ok(())) => plugin.outbox.lock().unwrap().finish(&id),
            Ok(Err(error)) | Err(error) => {
                let dropped = plugin.outbox.lock().unwrap().failed(&id);
                let tries = outbox::TRIES.to_string();
                log("WARN", if dropped { "send failed and is dropped" } else { "send failed, trying again" },
                    &[("error", &error), ("id", &id), ("tries", &tries)]);
                if !dropped {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }
}

/// Reads new rows whenever Messages' folder changes, or every `poll` without FSEvents, and every minute anyway.
fn read_loop(plugin: Arc<Plugin>, db: PathBuf, poll: u64, wake: std::sync::mpsc::Receiver<()>, runtime: tokio::runtime::Handle) {
    let reader = match Reader::open(&db) {
        Ok(reader) => reader,
        Err(error) => return log("WARN", "chat.db can't be read", &[("error", &format!("{error:?}"))]),
    };
    let cursor_file = plugin.data.join("cursor");
    // A first start skips everything already there. The cursor stays before any row whose sends aren't done, and
    // rows read again are skipped once handled.
    let mut read: i64 = match std::fs::read_to_string(&cursor_file).ok().and_then(|t| t.trim().parse().ok()) {
        Some(cursor) => cursor,
        None => reader.newest().unwrap_or(0),
    };
    let _ = std::fs::write(&cursor_file, read.to_string());
    let watched = db.parent().is_some_and(|folder| macos::watch(folder, plugin.wake.clone()));
    let wait = Duration::from_millis(if watched { poll.max(30_000) } else { poll });
    let mut failing = String::new();
    loop {
        let _ = wake.recv_timeout(wait);
        let handles = plugin.allowlist().handles;
        let owners: Vec<String> =
            plugin.links.lock().unwrap().iter().filter(|(_, l)| l.owner()).map(|(h, _)| h.clone()).collect();
        let top = match reader.newest() {
            Ok(top) => top,
            Err(error) => {
                // Logged once per new failure, not on every wake.
                if error.to_string() != failing {
                    failing = error.to_string();
                    log("WARN", "chat.db can't be read", &[("error", &failing)]);
                }
                continue;
            }
        };
        failing.clear();
        loop {
            let rows = match reader.read(read, top, &handles, &owners) {
                Ok(rows) => rows,
                Err(error) => {
                    log("WARN", "read failed", &[("error", &error.to_string())]);
                    break;
                }
            };
            let full = rows.len() as i64 == reader::PAGE;
            let last = rows.last().map(|row| row.rowid);
            for row in rows {
                runtime.block_on(plugin.handle(row));
            }
            read = if full { last.unwrap_or(top) } else { top };
            let cursor = outbox::cursor(read, plugin.outbox.lock().unwrap().held());
            let _ = std::fs::write(&cursor_file, cursor.to_string());
            if !full {
                break;
            }
        }
    }
}

pub async fn run(options: Options) -> Result<(), String> {
    let port = std::env::var("POLYMUX_PLUGIN_PORT").unwrap_or_default();
    let token = std::env::var("POLYMUX_PLUGIN_TOKEN").unwrap_or_default();
    let data = PathBuf::from(std::env::var("POLYMUX_PLUGIN_DATA").map_err(|_| "not started by Polymux")?);
    let client = Client {
        address: std::env::var("POLYMUX_CLIENT_API").map_err(|_| "no channel client address")?,
        token: std::env::var("POLYMUX_CLIENT_TOKEN").map_err(|_| "no channel client token")?,
    };
    let major = options.major.unwrap_or_else(macos::major);
    let sender: Arc<dyn Sender> = Arc::new(AppleScript { major });
    // A test's stand-in for osascript never reaches Messages, so Messages' Automation consent doesn't apply.
    let stub = send::shim().is_some();
    let automation = if stub { Automation::Granted } else { macos::automation() };
    // Without Full Disk Access the plugin only sends; without Automation it only reads.
    let reading = reader::probe(&options.db).is_ok();
    let links: BTreeMap<String, Link> = std::fs::read(data.join("links.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let (wake, woken) = std::sync::mpsc::sync_channel(1);
    let queue_file = data.join("queue.json");
    let routes: VecDeque<(String, Target, i64)> = std::fs::read(data.join("routes.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let plugin = Arc::new(Plugin {
        allow: Mutex::new(Watched::new(&data.join("allowlist.json"), Allowlist::default(), config::parse_allowlist)),
        settings: Mutex::new(Watched::new(
            &std::env::var_os("POLYMUX_PLUGIN_SETTINGS").map_or_else(|| data.join("settings.json"), PathBuf::from),
            config::DAILY_CAP,
            config::parse_settings,
        )),
        data,
        client,
        sender,
        stub,
        automation: Mutex::new(automation),
        reading,
        links: Mutex::new(links),
        cards: Mutex::new(BTreeMap::new()),
        routes: Mutex::new(routes),
        outbox: Mutex::new(Outbox::open(&queue_file)),
        queued: tokio::sync::Notify::new(),
        current: Mutex::new(None),
        wake,
    });
    log(
        "INFO",
        "polymux-imessage started",
        &[("reading", &reading.to_string()), ("automation", automation.name()), ("macos", &major.to_string())],
    );
    tokio::spawn(sending(plugin.clone()));
    if reading {
        let (plugin, db, runtime) = (plugin.clone(), options.db.clone(), tokio::runtime::Handle::current());
        std::thread::spawn(move || read_loop(plugin, db, options.poll, woken, runtime));
    }
    if port.is_empty() || token.is_empty() {
        return Err("not started by Polymux".into());
    }
    let server = polymux_plugin_kit::bind(&port, &token).await?;
    server.serve(plugin, polymux_plugin_kit::shutdown()).await
}
