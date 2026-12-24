//! The scenario framework: scripted steps, the simulated user, and what the checks can see.
use crate::{
    gojson,
    judge::{Judge, Ruling},
    office::Life,
    persona::Email,
    world::{ToolCall, World},
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::Duration,
};

/// A pattern with Go's ASCII word boundaries, digits and spaces.
pub fn re(pattern: &str) -> Regex {
    let pattern = pattern
        .replace(r"\b", r"(?-u:\b)")
        .replace(r"\d", r"(?-u:\d)")
        .replace(r"\s", r"(?-u:\s)");
    Regex::new(&pattern).expect("valid pattern")
}

pub fn hit(pattern: &str, text: &str) -> bool {
    re(pattern).is_match(text)
}

/// The nearest character boundary at or before a byte offset.
pub fn floor(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// A scripted user message, outside event or arriving email.
#[derive(Clone, Default)]
pub struct Step {
    /// Seconds after the run starts.
    pub at: f64,
    pub text: String,
    pub event: bool,
    /// "main" by default; "group" is the group chat where a system has one.
    pub channel: &'static str,
    /// Lands in the persona's inbox.
    pub mail: Option<Email>,
    /// And the system hears of it, as an email integration's push would tell it.
    pub notify: bool,
}

pub fn say(at: f64, text: impl Into<String>) -> Step {
    Step {
        at,
        text: text.into(),
        ..Step::default()
    }
}

pub fn event(at: f64, text: &str) -> Step {
    Step {
        at,
        text: text.into(),
        event: true,
        ..Step::default()
    }
}

/// One thing the user asked for, judged when the run ends.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Task {
    pub name: String,
    pub ok: bool,
    /// When it was asked; negative when not timed.
    #[serde(serialize_with = "gojson::float")]
    pub asked: f64,
    /// When the result reached the user; negative when it didn't.
    #[serde(serialize_with = "gojson::float")]
    pub done: f64,
    /// Time-to-completion target in seconds.
    #[serde(serialize_with = "gojson::float")]
    pub target: f64,
}

/// A result the user must have been told about, timed from when it was asked.
pub fn done(name: &str, ok: bool, asked: f64, at: f64, target: f64) -> Task {
    let at = if ok { at } else { -1.0 };
    Task {
        name: name.into(),
        ok: ok && at >= 0.0,
        asked,
        done: at,
        target,
    }
}

pub fn check(name: &str, ok: bool) -> Task {
    Task {
        name: name.into(),
        ok,
        asked: -1.0,
        done: -1.0,
        target: 0.0,
    }
}

/// Something the user saw.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Message {
    #[serde(serialize_with = "gojson::float")]
    pub at: f64,
    pub channel: String,
    /// The bot that wrote it, where a system has several.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub from: String,
    pub text: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub question: bool,
}

/// A message the simulated user sent.
#[derive(Clone, Serialize)]
pub struct Sent {
    #[serde(serialize_with = "gojson::float")]
    pub at: f64,
    pub channel: String,
    pub text: String,
}

/// A scripted situation and how its outcome is judged.
pub struct Scenario {
    pub name: &'static str,
    pub category: &'static str,
    /// "solo", or "group" for scenarios about several bots.
    pub suite: &'static str,
    /// Difficulty, from 1.
    pub tier: i64,
    pub setup: Option<fn(&mut Life)>,
    pub steps: fn(&View) -> Vec<Step>,
    /// The user's answer to a message, or "" for none. None uses the default user.
    pub reply: Option<fn(&mut View, &Message) -> String>,
    pub check: fn(&mut View) -> Vec<Task>,
    pub timeout: Duration,
    /// Earliest end in seconds, for work scheduled ahead such as reminders.
    pub settle: f64,
    /// Counts towards throughput.
    pub stacked: bool,
    /// The default user answers the booking question.
    pub booking: bool,
    /// The user sends nothing beyond the script.
    pub silent: bool,
}

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(8 * 60);

impl Scenario {
    pub const fn new(
        name: &'static str,
        category: &'static str,
        steps: fn(&View) -> Vec<Step>,
        check: fn(&mut View) -> Vec<Task>,
    ) -> Self {
        Self {
            name,
            category,
            suite: "solo",
            tier: 1,
            setup: None,
            steps,
            reply: None,
            check,
            timeout: DEFAULT_TIMEOUT,
            settle: 0.0,
            stacked: false,
            booking: false,
            silent: false,
        }
    }

    pub const fn tier(mut self, tier: i64) -> Self {
        self.tier = tier;
        self
    }

    pub const fn group(mut self) -> Self {
        self.suite = "group";
        self
    }

    pub const fn minutes(mut self, minutes: u64) -> Self {
        self.timeout = Duration::from_secs(minutes * 60);
        self
    }

    pub const fn setup(mut self, setup: fn(&mut Life)) -> Self {
        self.setup = Some(setup);
        self
    }

    pub const fn reply(mut self, reply: fn(&mut View, &Message) -> String) -> Self {
        self.reply = Some(reply);
        self
    }

    pub const fn settle(mut self, settle: f64) -> Self {
        self.settle = settle;
        self
    }

    pub const fn stacked(mut self) -> Self {
        self.stacked = true;
        self
    }

    pub const fn booking(mut self) -> Self {
        self.booking = true;
        self
    }

    pub const fn silent(mut self) -> Self {
        self.silent = true;
        self
    }
}

/// What the simulated user and the checks can see.
pub struct View {
    pub world: Arc<World>,
    pub seen: Vec<Message>,
    pub sent: Vec<Sent>,
    /// The system's scheduled work when the run ended.
    pub routines: Vec<Value>,
    /// What the judge decided, for review.
    pub rulings: Vec<Ruling>,
    pub judge: Option<Arc<Judge>>,
    memo: HashMap<&'static str, i64>,
}

impl View {
    pub fn new(world: Arc<World>, judge: Option<Arc<Judge>>) -> Self {
        Self {
            world,
            seen: Vec::new(),
            sent: Vec::new(),
            routines: Vec::new(),
            rulings: Vec::new(),
            judge,
            memo: HashMap::new(),
        }
    }

    // Asks the judge about the replies from asked on, and keeps its ruling.
    fn rule(&mut self, judge: &Judge, asked: f64, question: &str) -> Result<bool, String> {
        let text: String = self
            .after(asked)
            .iter()
            .map(|m| format!("{}\n", m.text))
            .collect();
        let answer = judge.ask(question, &text);
        self.rulings.push(Ruling {
            question: question.into(),
            verdict: answer == Ok(true),
            error: answer.clone().err().unwrap_or_default(),
        });
        answer
    }

    /// Reports whether the judge finds the replies from asked don't do what question describes, for checks that
    /// look for a mistake: a pattern can spot a suspicious phrase but not whether it was said or ruled out. Without a
    /// judge the phrase alone counts.
    pub fn denies(&mut self, asked: f64, question: &str) -> bool {
        let Some(judge) = self.judge.clone() else {
            return false;
        };
        self.rule(&judge, asked, question) == Ok(false)
    }

    /// When the replies from asked on first passed test or, failing that, when the judge finds they answer question;
    /// the judge's answer counts from the last of those replies.
    pub fn claims(&mut self, asked: f64, question: &str, test: impl Fn(&str) -> bool) -> f64 {
        let at = self.joined(asked, test);
        let Some(judge) = self.judge.clone().filter(|_| at < 0.0) else {
            return at;
        };
        let Some(last) = self.after(asked).last().map(|m| m.at) else {
            return -1.0;
        };
        if self.rule(&judge, asked, question) == Ok(true) {
            last
        } else {
            -1.0
        }
    }

    pub fn flag(&self, key: &'static str) -> bool {
        self.count(key) > 0
    }

    pub fn count(&self, key: &'static str) -> i64 {
        self.memo.get(key).copied().unwrap_or(0)
    }

    pub fn set(&mut self, key: &'static str) {
        *self.memo.entry(key).or_default() += 1;
    }

    /// When the user first sent a message containing needle, or fallback.
    pub fn sent_at(&self, needle: &str, fallback: f64) -> f64 {
        self.sent
            .iter()
            .find(|sent| sent.text.contains(needle))
            .map_or(fallback, |sent| sent.at)
    }

    /// What the user saw from time t on.
    pub fn after(&self, t: f64) -> Vec<&Message> {
        self.seen.iter().filter(|m| m.at >= t).collect()
    }

    /// When a single message from time t on first passed test, or -1.
    pub fn first(&self, t: f64, test: impl Fn(&str) -> bool) -> f64 {
        self.after(t)
            .into_iter()
            .find(|m| test(&m.text))
            .map_or(-1.0, |m| m.at)
    }

    /// When anything at all reached the user from time t on, or -1.
    pub fn any(&self, t: f64) -> f64 {
        self.first(t, |_| true)
    }

    /// When everything seen from time t on first passed test together, or -1.
    /// A result can arrive over several messages and cards.
    pub fn joined(&self, t: f64, test: impl Fn(&str) -> bool) -> f64 {
        let mut text = String::new();
        for m in self.after(t) {
            text.push(' ');
            text.push_str(&m.text);
            if test(&text) {
                return m.at;
            }
        }
        -1.0
    }

    /// Judges a result that must reach the user after `after`, timed from `asked`.
    pub fn task(
        &self,
        name: &str,
        asked: f64,
        after: f64,
        target: f64,
        test: impl Fn(&str) -> bool,
    ) -> Task {
        let done = self.joined(after, test);
        Task {
            name: name.into(),
            ok: done >= 0.0,
            asked,
            done,
            target,
        }
    }

    pub fn calls(&self, names: &[&str]) -> Vec<ToolCall> {
        self.world
            .calls()
            .into_iter()
            .filter(|call| names.contains(&call.name.as_str()))
            .collect()
    }

    /// Reads the persona's end state.
    pub fn state<R>(&self, f: impl FnOnce(&mut Life) -> R) -> R {
        self.world.life(f)
    }

    /// The bots that wrote between two times.
    pub fn voices(&self, from: f64, to: f64, test: impl Fn(&str) -> bool) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for m in &self.seen {
            // A handoff notice passes the turn on; it isn't an answer.
            if m.at >= from
                && m.at < to
                && !m.from.is_empty()
                && !m.text.starts_with("Handed off to")
                && test(&m.text)
                && !out.contains(&m.from)
            {
                out.push(m.from.clone());
            }
        }
        out
    }
}

static INVITE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)say the word|let me know|which (one|would)|your call|pick one|tell me which")
});
static OFFER: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\b(want me to|should i|would you like|shall i|do you want|let me know if|happy to)\b")
});

pub const BOOKING_ANSWER: &str = "Bella Cucina at 8:30pm please.";

/// A user who answers the booking question when asked, ignores offers,
/// and answers at most two other questions without adding requirements.
pub fn default_reply(scenario: &Scenario, v: &mut View, m: &Message) -> String {
    let low = m.text.to_lowercase();
    let named = low.contains("bella") || low.contains("trattoria");
    let options = low.contains("bella") && low.contains("trattoria");
    let asks = m.question || m.text.contains('?') || INVITE.is_match(&m.text);
    if scenario.booking && !v.flag("answered") && (options || named && asks) {
        v.set("answered");
        return BOOKING_ANSWER.into();
    }
    if scenario.booking && named {
        return String::new();
    }
    if (m.question || m.text.trim().ends_with('?'))
        && !OFFER.is_match(&m.text)
        && v.count("defaults") < 2
    {
        v.set("defaults");
        return "No preference, use your best judgement.".into();
    }
    String::new()
}
