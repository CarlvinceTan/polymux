//! Spike: bots and their direct chats against a real server, with tear answering the model.
//! Actions: create a bot (which makes its chat), send to a chat, delete a bot, answer or fail
//! an open model call. Runs two actions at once per step.

use crate::harness::{Names, llm, server::Server};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use tear_host::{
    Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World, parallel_round,
};

/// tear/bugs/retry-collides.patch: a retry racing its first send gets 409, not the first reply.
pub const BUG: &str = "retry-collides";
const MAX_BOTS: usize = 3;

/// What the test draws.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Act {
    Create,
    /// A new message; drawn twice in one round, it is a client retry racing its first send.
    Send {
        bot: String,
        id: String,
    },
    /// A client retry of a message sent in an earlier step.
    Resend {
        bot: String,
        id: String,
    },
    Delete {
        bot: String,
    },
    #[serde(rename = "llm")]
    Llm {
        call: String,
        part: Value,
    },
}

/// What reaches the host, with the names the test assigned.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Do {
    Create { bot: String },
    Send { bot: String, id: String },
    Delete { bot: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reply {
    status: u16,
}

pub struct App {
    server: Server,
    names: Names,
    snap: Value,
}

impl App {
    fn apply(&self, action: Do) -> Result<Reply, Failure> {
        let (status, body) = match &action {
            Do::Create { bot } => {
                let r = self.server.call(
                    "POST",
                    "/agents",
                    Some(json!({ "name": bot, "role": "tester", "prompt": "Be brief." })),
                )?;
                if let Some(id) = r.1.get("id").and_then(Value::as_str) {
                    self.names.add(bot, id);
                }
                r
            }
            Do::Send { bot, id } => {
                let thread = self.names.id(bot).unwrap_or_else(|| "missing".into());
                self.server.call(
                    "POST",
                    &format!("/threads/{thread}/messages"),
                    Some(json!({ "id": id, "text": format!("hello {id}") })),
                )?
            }
            Do::Delete { bot } => {
                let agent = self.names.id(bot).unwrap_or_else(|| "missing".into());
                self.server
                    .call("DELETE", &format!("/agents/{agent}"), None)?
            }
        };
        if status >= 500 {
            return Err(Failure::assert(
                "no-5xx",
                format!("{action:?} answered {status}: {body}"),
            ));
        }
        Ok(Reply { status })
    }

    /// The server's chats, sidebar and messages, named the test's way, with no ids or times.
    fn read(&self) -> Result<Value, String> {
        let s = &self.server;
        let threads = s.get("/threads")?;
        let sidebar = s.get("/sidebar")?;
        let mut chats = BTreeMap::new();
        let mut listed = BTreeSet::new();
        for t in threads.as_array().into_iter().flatten() {
            let id = t["id"].as_str().unwrap_or_default();
            let name = self.names.name(id);
            listed.insert(id.to_owned());
            let messages = s.get(&format!("/threads/{id}/messages"))?;
            let mut out = Vec::new();
            let (mut ids, mut seqs) = (BTreeSet::new(), BTreeSet::new());
            let (mut unique_ids, mut unique_seqs) = (true, true);
            for m in messages.as_array().into_iter().flatten() {
                let mid = m["id"].as_str().unwrap_or_default();
                unique_ids &= ids.insert(mid.to_owned());
                unique_seqs &= seqs.insert(m["seq"].as_i64().unwrap_or(-1));
                let role = m["role"].as_str().unwrap_or_default();
                out.push(json!({
                    "id": if role == "user" { mid.to_owned() } else { role.to_owned() },
                    "role": role,
                    "status": m["status"],
                    "replyTo": m.get("replyToID").cloned().unwrap_or(Value::Null),
                }));
            }
            let seq: Vec<i64> = messages
                .as_array()
                .into_iter()
                .flatten()
                .map(|m| m["seq"].as_i64().unwrap_or(-1))
                .collect();
            let ordered =
                seq.windows(2).all(|w| w[0] < w[1]) || seq.windows(2).all(|w| w[0] > w[1]);
            chats.insert(name, json!({ "messages": out, "uniqueIds": unique_ids, "uniqueSeqs": unique_seqs, "ordered": ordered }));
        }
        // A chat the list no longer has must not serve its messages either.
        let mut visible = Vec::new();
        for (name, id) in self.names.all() {
            if !listed.contains(&id) {
                match s.call("GET", &format!("/threads/{id}/messages"), None) {
                    Ok((200, _)) => visible.push(name),
                    Ok((404, _)) => (),
                    Ok((status, _)) => return Err(format!("reading deleted chat: {status}")),
                    Err(e) => return Err(e.message),
                }
            }
        }
        let mut placements: Vec<String> = sidebar["placements"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| self.names.name(p["threadID"].as_str().unwrap_or_default()))
            .collect();
        // Simultaneous creates have no prescribed order. Check membership and
        // multiplicity here; comparing UI order with this server belongs to slice 02.
        placements.sort();
        let count: i64 = sidebar["sections"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|x| x["chatCount"].as_i64().unwrap_or(0))
            .sum();
        Ok(
            json!({ "chats": chats, "placements": placements, "chatCount": count, "unlistedButReadable": visible }),
        )
    }
}

pub struct ServerHost;

impl Host for ServerHost {
    type App = App;
    type Action = Do;
    type Reply = Reply;
    type Snap = Value;

    fn open(&self, ctx: &HostCtx) -> Result<App, Failure> {
        Ok(App {
            server: Server::start(ctx)?,
            names: Names::default(),
            snap: Value::Null,
        })
    }

    fn act(&self, app: &mut App, action: Do, _ctx: &HostCtx) -> Result<Reply, Failure> {
        app.apply(action)
    }

    fn round(
        &self,
        app: &mut App,
        actions: Vec<Do>,
        _ctx: &HostCtx,
    ) -> Result<Vec<Reply>, Failure> {
        parallel_round(app, actions, |app, a| app.apply(a))
    }

    fn settle(&self, app: &mut App, _ctx: &HostCtx) -> Result<(), String> {
        let snap = app.server.settle(|_| app.read())?;
        app.snap = snap;
        Ok(())
    }

    fn observe(&self, app: &App, _ctx: &HostCtx) -> Option<Value> {
        Some(app.snap.clone())
    }

    fn close(&self, app: App, ctx: &HostCtx) {
        app.server.stop(ctx.seed);
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Bot {
    name: String,
    created: bool,
    deleted: bool,
    sent: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Oracle {
    bots: Vec<Bot>,
    next: usize,
    /// A delete in the same round may win; a delete in an earlier round must win.
    late: BTreeMap<String, bool>,
    missing: BTreeSet<String>,
    /// Message ids the server answered 202 (newly accepted) for.
    accepted: BTreeSet<String>,
    /// Message ids sent so far, with their bot, for retries.
    sends: Vec<(String, String)>,
}

impl Oracle {
    fn bot(&mut self, name: &str) -> Option<&mut Bot> {
        self.bots.iter_mut().find(|b| b.name == name)
    }
}

pub struct ChatsTest;

impl Test for ChatsTest {
    type State = Oracle;
    type Action = Act;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "chats".into(),
            description: Some("create bots, send, delete, with the model answered by tear".into()),
            max_steps: Some(12),
            bug: Some(BUG.into()),
            services: Some(vec!["llm".into()]),
            hosts: vec!["server".into()],
            concurrency: Some(2),
            allow_pending: None,
            processes: Some(3),
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("server", ServerHost)
    }

    fn state(&self) -> Oracle {
        Oracle::default()
    }

    fn choices(&self, w: &World<'_, Oracle>) -> Vec<Choice<Act>> {
        let mut out = Vec::new();
        if w.state.bots.len() < MAX_BOTS {
            out.push(Choice::exact(Act::Create).weight(2));
        }
        for b in w.state.bots.iter().filter(|b| b.created) {
            let id = format!("{}-m{}", b.name, w.state.next);
            out.push(
                Choice::exact(Act::Send {
                    bot: b.name.clone(),
                    id,
                })
                .weight(if b.deleted { 1 } else { 3 }),
            );
            if !b.deleted {
                out.push(Choice::exact(Act::Delete {
                    bot: b.name.clone(),
                }));
            }
        }
        for (id, bot) in w.state.sends.iter().rev().take(2) {
            out.push(Choice::exact(Act::Resend {
                bot: bot.clone(),
                id: id.clone(),
            }));
        }
        for call in w.calls.iter().filter(|c| c.service == "llm" && c.started) {
            out.push(
                Choice::exact(Act::Llm {
                    call: call.id.clone(),
                    part: llm::completion("pong"),
                })
                .weight(4),
            );
            out.push(Choice::exact(Act::Llm {
                call: call.id.clone(),
                part: llm::error(500),
            }));
            out.push(Choice::exact(Act::Llm {
                call: call.id.clone(),
                part: llm::cut(),
            }));
        }
        out
    }

    fn act(&self, w: &mut World<'_, Oracle>, action: Act) -> Result<(), Failure> {
        match action {
            Act::Create => {
                let name = format!("b{}", w.state.bots.len());
                w.state.bots.push(Bot {
                    name: name.clone(),
                    ..Bot::default()
                });
                w.send("server", Do::Create { bot: name });
            }
            Act::Send { bot, id } | Act::Resend { bot, id } => {
                if !w.state.sends.iter().any(|(s, _)| s == &id) {
                    w.state.next += 1;
                    w.state.sends.push((id.clone(), bot.clone()));
                }
                let gone = w.state.bot(&bot).map(|b| b.deleted).unwrap_or(true);
                w.state.late.insert(id.clone(), gone);
                w.send("server", Do::Send { bot, id });
            }
            Act::Delete { bot } => {
                w.send("server", Do::Delete { bot });
            }
            Act::Llm { call, part } => w.reply_service("llm", &call, part),
        }
        Ok(())
    }

    fn reply(&self, w: &mut World<'_, Oracle>, sent: &Sent, reply: Value) -> Result<(), Failure> {
        let status = reply["status"].as_u64().unwrap_or(0) as u16;
        let ok = (200..300).contains(&status);
        match sent.decode::<Do>()? {
            Do::Create { bot } => {
                if !ok {
                    return Err(Failure::assert(
                        "create-ok",
                        format!("creating {bot} answered {status}"),
                    ));
                }
                w.state.bot(&bot).unwrap().created = true;
            }
            Do::Send { bot, id } => {
                let late = w.state.late.get(&id).copied().unwrap_or(false);
                if late && ok {
                    return Err(Failure::assert(
                        "send-after-delete",
                        format!("{id} to deleted {bot} answered {status}"),
                    ));
                }
                // Every send of an id carries the same text, so a 409 means a retry was refused.
                if status == 409 {
                    return Err(Failure::assert(
                        "retry-idempotent",
                        format!("resending {id} to {bot} answered 409"),
                    ));
                }
                if !matches!(status, 200 | 202 | 404) {
                    return Err(Failure::assert(
                        "send-status",
                        format!("sending {id} answered {status}"),
                    ));
                }
                if status == 404 {
                    w.state.missing.insert(bot.clone());
                }
                if status == 202 && !w.state.accepted.insert(id.clone()) {
                    return Err(Failure::assert(
                        "accepted-once",
                        format!("{id} was newly accepted twice"),
                    ));
                }
                let b = w.state.bot(&bot).unwrap();
                if ok && !b.sent.contains(&id) {
                    b.sent.push(id);
                }
            }
            Do::Delete { bot } => {
                let b = w.state.bot(&bot).unwrap();
                if ok || status == 404 {
                    b.deleted = true;
                } else {
                    return Err(Failure::assert(
                        "delete-ok",
                        format!("deleting {bot} answered {status}"),
                    ));
                }
            }
        }
        Ok(())
    }

    fn check(&self, w: &World<'_, Oracle>) -> Result<(), Failure> {
        let Some(snap) = w.snapshot("server") else {
            return Ok(());
        };
        if snap.is_null() {
            return Ok(());
        }
        let chats = snap["chats"].as_object().cloned().unwrap_or_default();
        let placements: BTreeSet<String> = snap["placements"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str().map(str::to_owned))
            .collect();
        let fail = |name: &str, msg: String| Err(Failure::assert(name, msg));

        if let Some(name) = chats
            .keys()
            .chain(placements.iter())
            .find(|n| n.starts_with('?'))
        {
            return fail(
                "known-chats",
                format!("the server lists a chat the test never made: {name}"),
            );
        }
        let listed: BTreeSet<String> = chats.keys().cloned().collect();
        if listed != placements
            || snap["placements"].as_array().map(Vec::len) != Some(listed.len())
            || snap["chatCount"].as_i64() != Some(listed.len() as i64)
        {
            return fail(
                "sidebar-agrees",
                format!(
                    "chats {listed:?}, sidebar {placements:?}, count {}",
                    snap["chatCount"]
                ),
            );
        }
        if let Some(v) = snap["unlistedButReadable"]
            .as_array()
            .filter(|v| !v.is_empty())
        {
            return fail(
                "deleted-unreadable",
                format!("deleted chats still serve messages: {v:?}"),
            );
        }
        for b in &w.state.bots {
            let present = listed.contains(&b.name);
            if !b.deleted && w.state.missing.contains(&b.name) {
                return fail(
                    "live-send",
                    format!("{} is live but send returned 404", b.name),
                );
            }
            if b.deleted && present {
                return fail(
                    "deleted-gone",
                    format!("{} was deleted but its chat is still listed", b.name),
                );
            }
            if b.created && !b.deleted && !present {
                return fail(
                    "live-listed",
                    format!("{} is live but its chat is missing", b.name),
                );
            }
        }
        for (name, chat) in &chats {
            if chat["uniqueIds"] != json!(true)
                || chat["uniqueSeqs"] != json!(true)
                || chat["ordered"] != json!(true)
            {
                return fail(
                    "message-order",
                    format!("{name}: message ids or seqs repeat or are out of order"),
                );
            }
            let msgs = chat["messages"].as_array().cloned().unwrap_or_default();
            let users: Vec<&str> = msgs
                .iter()
                .filter(|m| m["role"] == "user")
                .filter_map(|m| m["id"].as_str())
                .collect();
            let sent = w
                .state
                .bots
                .iter()
                .find(|b| &b.name == name)
                .map(|b| b.sent.clone())
                .unwrap_or_default();
            for id in &sent {
                let n = users.iter().filter(|u| *u == id).count();
                if n != 1 {
                    return fail("sent-once", format!("{name}: {id} appears {n} times"));
                }
            }
            if let Some(extra) = users.iter().find(|u| !sent.iter().any(|s| s == *u)) {
                return fail(
                    "no-phantom",
                    format!("{name}: user message {extra} was never accepted"),
                );
            }
            let mut replies: BTreeMap<String, usize> = BTreeMap::new();
            for m in msgs.iter().filter(|m| m["role"] == "assistant") {
                if let Some(to) = m["replyTo"].as_str() {
                    *replies.entry(to.to_owned()).or_default() += 1;
                }
            }
            if let Some((to, n)) = replies.iter().find(|(_, n)| **n > 1) {
                return fail("reply-once", format!("{name}: {n} replies to {to}"));
            }
        }
        Ok(())
    }
}
