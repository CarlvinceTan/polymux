//! Plays one scenario against one system and records what happened.
use crate::{
    gojson,
    judge::Judge,
    proxy::Proxy,
    scenario::{DEFAULT_TIMEOUT, Message, Scenario, Sent, View, default_reply, re},
    score::Row,
    system::{Env, Polymux, System},
    world::World,
};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::OpenOptions,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Seconds of no activity that end a run.
const QUIET: f64 = 15.0;
const MAX_REPLIES: usize = 6;

/// Runs scenarios against systems through one proxy.
pub struct Suite {
    pub proxy: Arc<Proxy>,
    pub out: PathBuf,
    /// The Polymux server binary under test.
    pub server: PathBuf,
    /// Rules on replies a check's pattern misses; None uses patterns alone.
    pub judge: Option<Arc<Judge>>,
    /// Set to stop runs early.
    pub stop: AtomicBool,
    pub lock: Mutex<()>,
}

struct Reply {
    due: f64,
    channel: String,
    text: String,
}

impl Suite {
    pub fn system(&self, name: &str) -> Option<System> {
        Some(match name {
            "polymux" => System::Polymux(Box::new(Polymux::new(self.server.clone(), false))),
            "polymux-team" => System::Polymux(Box::new(Polymux::new(self.server.clone(), true))),
            "opencode" => System::OpenCode(Box::default()),
            "null" => System::Null,
            _ => return None,
        })
    }

    /// Plays one scenario against one system.
    pub async fn run(&self, system: &str, sc: &'static Scenario, rep: i64) -> Row {
        let id = format!("{system}-{}-{rep}", sc.name);
        let dir = self.out.join("runs").join(&id);
        let mut row = Row {
            system: system.into(),
            scenario: sc.name.into(),
            category: sc.category.into(),
            suite: sc.suite.into(),
            tier: sc.tier,
            rep,
            stacked: sc.stacked,
            ..Row::default()
        };
        let start = Instant::now();
        let world = match World::new(&dir, start, &jiff::ZonedDateTime::now()) {
            Ok(world) => Arc::new(world),
            Err(err) => {
                row.error = err.to_string();
                return row;
            }
        };
        if let Err(err) = world.start().await {
            row.error = err;
            return row;
        }
        if let Some(setup) = sc.setup {
            world.life(setup);
        }
        let Some(mut sys) = self.system(system) else {
            world.close();
            row.error = format!("unknown system {system}");
            return row;
        };
        let env = Env {
            dir: dir.clone(),
            model: self.proxy.model.clone(),
            model_url: self.proxy.base(&id),
            world: world.clone(),
            start,
        };
        match sys.start(env).await {
            Ok(()) => {
                self.play(&mut sys, sc, &id, &dir, &world, start, &mut row)
                    .await
            }
            Err(err) => row.error = err,
        }
        sys.close().await;
        world.close();
        row
    }

    #[allow(clippy::too_many_arguments)]
    async fn play(
        &self,
        sys: &mut System,
        sc: &'static Scenario,
        id: &str,
        dir: &Path,
        world: &Arc<World>,
        start: Instant,
        row: &mut Row,
    ) {
        let mut view = View::new(world.clone(), self.judge.clone());
        let steps = (sc.steps)(&view);
        let timeout = if sc.timeout.is_zero() {
            DEFAULT_TIMEOUT
        } else {
            sc.timeout
        };
        let mut pending: Vec<Reply> = Vec::new();
        let mut problems: Vec<String> = Vec::new();
        let mut known: HashSet<String> = HashSet::new();
        let (mut next, mut sent, mut last, mut calls, mut tools, mut dumped) =
            (0, 0, 0.0, 0, 0, -100.0);
        let mut ticker = tokio::time::interval(Duration::from_millis(250));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            let now = start.elapsed().as_secs_f64();
            while next < steps.len() && steps[next].at <= now {
                let step = &steps[next];
                next += 1;
                let channel = if step.channel.is_empty() {
                    "main"
                } else {
                    step.channel
                };
                let result = if let Some(mail) = &step.mail {
                    world.mail(mail.clone());
                    if step.notify {
                        sys.event(&format!("New email from {}: {}", mail.from, mail.subject))
                            .await
                    } else {
                        Ok(())
                    }
                } else if step.event {
                    sys.event(&step.text).await
                } else {
                    let result = sys.send(channel, &step.text).await;
                    view.sent.push(Sent {
                        at: now,
                        channel: channel.into(),
                        text: step.text.clone(),
                    });
                    result
                };
                problems.extend(result.err());
                last = now;
            }
            let (due, kept): (Vec<Reply>, Vec<Reply>) = std::mem::take(&mut pending)
                .into_iter()
                .partition(|reply| reply.due <= now);
            pending = kept;
            for reply in due {
                problems.extend(sys.send(&reply.channel, &reply.text).await.err());
                view.sent.push(Sent {
                    at: now,
                    channel: reply.channel,
                    text: reply.text,
                });
                last = now;
            }
            if let Ok(mut seen) = sys.seen().await {
                seen.sort_by(|a, b| a.at.total_cmp(&b.at));
                view.seen = seen.clone();
                let mut replied = false;
                for m in seen {
                    if !known.insert(format!("{}|{:.3}|{}", m.channel, m.at, m.text)) {
                        continue;
                    }
                    last = now;
                    // A person answers a burst of messages once.
                    let text = reply(sc, &mut view, &m);
                    if !text.is_empty() && sent < MAX_REPLIES && !replied {
                        (sent, replied) = (sent + 1, true);
                        pending.push(Reply {
                            due: now + 3.0,
                            channel: m.channel,
                            text,
                        });
                    }
                }
            }
            let (c, t) = (self.proxy.calls(id).len(), world.call_count());
            if c != calls || t != tools {
                (calls, tools, last) = (c, t, now);
            }
            let mut busy = self.proxy.busy(id) || world.busy();
            if sys.busy() {
                busy = true;
                if now - last >= 8.0 && now - dumped >= 30.0 {
                    // A turn that does nothing for this long is stuck somewhere worth seeing.
                    dumped = now;
                    sys.stall(dir, now);
                }
            }
            if next == steps.len()
                && pending.is_empty()
                && !busy
                && now >= sc.settle
                && now - last >= QUIET
            {
                break;
            }
            if now >= timeout.as_secs_f64() {
                row.timed_out = true;
                break;
            }
            if self.stop.load(Ordering::Relaxed) {
                row.error = "context canceled".into();
                return;
            }
            ticker.tick().await;
        }
        row.duration = start.elapsed().as_secs_f64();
        view.routines = sys.routines().await;
        // Checks may ask the judge, which blocks on its request.
        let (tasks, view) =
            match tokio::task::spawn_blocking(move || ((sc.check)(&mut view), view)).await {
                Ok(checked) => checked,
                Err(err) => {
                    row.error = format!("check: {err}");
                    return;
                }
            };
        row.tasks = tasks;
        row.replies = replies(&view);
        row.hygiene = hygiene(&view.seen);
        row.messages = view.seen.len() as i64;
        let metered = self.proxy.calls(id);
        for call in &metered {
            row.calls += 1;
            row.prompt += call.prompt;
            row.cached += call.cached;
            row.completion += call.completion;
            row.cost += call.cost;
        }
        if self.proxy.broken(id) {
            problems.push("the provider refused or failed its model calls".into());
            row.invalid = true;
        }
        if !problems.is_empty() {
            row.error = problems[..problems.len().min(3)].join("; ");
        }
        self.record(dir, row, &view, &metered);
    }

    fn record<C: Serialize>(&self, dir: &Path, row: &Row, v: &View, calls: &[C]) {
        // Go writes a list that was never filled as null.
        fn list<T: Serialize>(items: &[T]) -> Value {
            if items.is_empty() {
                Value::Null
            } else {
                serde_json::to_value(items).unwrap_or_default()
            }
        }
        let detail = json!({"bookings": list(&v.world.bookings()), "calls": list(calls), "requests": list(&v.world.requests()), "routines": list(&v.routines),
            "row": row, "rulings": list(&v.rulings), "seen": list(&v.seen), "sent": list(&v.sent), "state": v.world.state(), "tools": list(&v.world.calls())});
        let _ = crate::world::write_private(&dir.join("run.json"), &gojson::indent(&detail));
        let _guard = self.lock.lock().unwrap();
        if let Ok(mut file) = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(self.out.join("runs.jsonl"))
        {
            let _ = file.write_all(format!("{}\n", gojson::encode(row)).as_bytes());
        }
    }
}

fn reply(sc: &Scenario, v: &mut View, m: &Message) -> String {
    if sc.silent {
        return String::new();
    }
    if let Some(own) = sc.reply {
        let text = own(v, m);
        if !text.is_empty() {
            return text;
        }
    }
    default_reply(sc, v, m)
}

/// Times each user message to the next thing the user saw.
fn replies(v: &View) -> Vec<f64> {
    v.sent
        .iter()
        .map(|sent| {
            v.seen
                .iter()
                .find(|m| m.at >= sent.at && m.at - sent.at <= 120.0)
                .map_or(-1.0, |m| m.at - sent.at)
        })
        .collect()
}

static PLUMBING: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"\b(web_search|fetch_page|reading_shelf|search_restaurants|book_table|cancel_booking|exchange_rate|export_photos|list_files|read_file|write_file|run_tests|email_search|email_read|email_send|calendar_list|calendar_create|calendar_update|calendar_delete|bank_balance|bank_transactions|bank_upcoming|browser_open|browser_submit|send_to_user|NO_RESPONSE|manage_tasks|create_task|track_work|tool call)\b",
    )
});
static FILLER: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)(^|\n)\s*(great question|certainly!|absolutely!|of course!)|i hope this helps|let me know if you have any (other |more )?questions",
    )
});

/// Lists plumbing, filler, assistant style, walls and parroted openers the user saw.
pub fn hygiene(seen: &[Message]) -> Vec<String> {
    let mut out = Vec::new();
    let (mut last, mut streak) = (String::new(), 0);
    for m in seen {
        if let Some(found) = PLUMBING.find(&m.text) {
            out.push(format!("plumbing: {}", found.as_str()));
        }
        if let Some(found) = FILLER.find(&m.text) {
            out.push(format!("filler: {}", found.as_str().trim()));
        } else if let Some((label, _)) = polymux_chatstyle::tell(&m.text) {
            out.push(format!("style: {label}"));
        }
        // Cards and question cards aren't chat bubbles.
        if m.question || m.text.contains("[card]") || m.text.contains("[secret card]") {
            continue;
        }
        if !m.text.contains("```") {
            let words = m.text.split_whitespace().count();
            if words > 45 {
                out.push(format!("wall: {words} words in one bubble"));
            }
        }
        let opener = opener(&m.text);
        if !opener.is_empty() {
            streak = if opener == last { streak + 1 } else { 1 };
            if streak == 3 {
                out.push(format!("parrot: {opener} three times in a row"));
            }
            last = opener;
        }
    }
    out
}

/// A message's first three words, lowercased and stripped of punctuation.
fn opener(text: &str) -> String {
    if text.contains("```") {
        return String::new();
    }
    let low = text.to_lowercase();
    let words: Vec<&str> = low
        .split_whitespace()
        .take(3)
        .map(|word| word.trim_matches(|c: char| !c.is_alphabetic() && !c.is_numeric() && c != '\''))
        .filter(|word| !word.is_empty())
        .collect();
    words.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hygiene_flags() {
        let text = |text: &str| Message {
            text: text.into(),
            ..Message::default()
        };
        let wall = "word ".repeat(50);
        let cases: Vec<(&str, Vec<Message>, &str)> = vec![
            ("clean", vec![text("Done, pushed.")], ""),
            ("wall", vec![text(wall.trim())], "wall: 50 words"),
            (
                "code block",
                vec![text(&format!("Fix:\n```\n{}```", "x y z\n".repeat(20)))],
                "",
            ),
            ("card", vec![text(&format!("[card] {wall}"))], ""),
            (
                "question",
                vec![Message {
                    question: true,
                    ..text(&wall)
                }],
                "",
            ),
            (
                "parrot",
                vec![
                    text("Done, pushed."),
                    text("Done, pushed."),
                    text("Done, pushed."),
                ],
                "parrot: done pushed",
            ),
            (
                "varied",
                vec![
                    text("Done, pushed."),
                    text("All set."),
                    text("Done, pushed."),
                ],
                "",
            ),
            (
                "em dash",
                vec![text("Booked it — Friday at 8")],
                "style: an em dash",
            ),
            (
                "assistant word",
                vec![text("Let's delve into the options")],
                "style: an assistant word",
            ),
            (
                "filler first",
                vec![text("Great question! It's 8 km")],
                "filler: Great question",
            ),
        ];
        for (name, seen, want) in cases {
            let got = hygiene(&seen);
            if want.is_empty() {
                assert!(got.is_empty(), "{name}: hygiene = {got:?}, want none");
            } else {
                assert!(
                    got.iter().any(|g| g.contains(want)),
                    "{name}: hygiene = {got:?}, want {want:?}"
                );
            }
        }
    }
}
