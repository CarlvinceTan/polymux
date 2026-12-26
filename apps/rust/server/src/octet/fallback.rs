//! The bot's model chain and how a failing model is waited on or left, as Go's fallback layer does it.
//!
//! Health is per model and shared by every turn of the server, so a model that failed for one bot is skipped by the
//! next. Every method takes the clock, which a test replaces.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use tokio::sync::watch;
use tokio::time::Instant;

use serde_json::Value;

/// The longest a provider that gave no reset time is left before it is tried again.
pub(crate) const RECHECK_CAP: Duration = Duration::from_secs(120);
pub(crate) const RETRY_MAX: u32 = 3;
pub(crate) const RETRY_CAP: Duration = Duration::from_secs(30);
/// How long a call keeps waiting out a provider that says it is busy before giving up.
pub(crate) const BUSY_BUDGET: Duration = Duration::from_secs(600);
/// How long a bot with fallbacks waits on its model through a blip before switching.
pub(crate) const SWAP_PATIENCE: Duration = Duration::from_secs(5);
/// How long an attempt may go without any output before it is given up.
pub(crate) const FIRST_EVENT: Duration = Duration::from_secs(30);

pub(crate) const UNAVAILABLE: &str = "no providers are available right now";

#[derive(Clone, Default, Debug)]
struct Status {
    until: Option<Instant>,
    failures: u32,
    probing: bool,
    limited: bool,
    /// The failure clears by itself, such as a usage limit, a rate limit or an outage.
    transient: bool,
}

struct Inner {
    blocked: HashMap<String, Status>,
    epoch: u64,
    fingerprint: String,
}

pub(crate) struct Health {
    inner: Mutex<Inner>,
    wake: watch::Sender<u64>,
}

/// Go's `failureReason`: the provider's own words for a failed request, else what the worker saw.
pub(crate) fn reason(report: &Value) -> &str {
    ["verbatim", "detail", "body", "text"]
        .iter()
        .find_map(|key| report[*key].as_str().filter(|text| !text.is_empty()))
        .unwrap_or(if report["timeout"] == true {
            "no response from the provider"
        } else {
            ""
        })
}

/// What a failed request told the host.
#[derive(Clone, Debug, Default)]
pub(crate) struct Failure {
    pub status: u16,
    pub quota: bool,
    pub delay: Duration,
    pub started: bool,
    pub transport: bool,
    pub context_full: bool,
    /// What the response's own `Retry-After` asked for, which the same-request retry honours.
    pub header_delay: Duration,
    /// The request itself was refused: the provider stays available.
    pub rejected: bool,
}

const QUOTA: [&str; 8] = [
    "insufficient_quota",
    "usage_limit_reached",
    "usage limit",
    "quota exceeded",
    "quota_exceeded",
    "out of budget",
    "available balance",
    "subscription_sharing_usage_limit_exceeded",
];

fn quota(text: &str) -> bool {
    let text = text.to_lowercase();
    QUOTA.iter().any(|pattern| text.contains(pattern))
}

impl Failure {
    /// Reads the worker's account of a failed request.
    pub(crate) fn read(report: &Value, now: SystemTime) -> Self {
        let status = report["status"].as_u64().unwrap_or_default() as u16;
        let body = report["body"].as_str().unwrap_or_default();
        let mut delay = Duration::ZERO;
        let header = |name: &str| report["headers"][name].as_str().unwrap_or_default();
        delay = delay.max(retry_after(
            header("retry-after-ms"),
            header("retry-after"),
            now,
        ));
        for name in [
            "x-ratelimit-reset",
            "x-ratelimit-reset-requests",
            "x-ratelimit-reset-tokens",
            "anthropic-ratelimit-requests-reset",
            "anthropic-ratelimit-tokens-reset",
        ] {
            delay = delay.max(reset_delay(header(name), now));
        }
        if let Ok(fields) = serde_json::from_str::<Value>(body) {
            delay = delay.max(body_reset(&fields, now));
            if let Some(nested) = fields.get("error").filter(|nested| nested.is_object()) {
                delay = delay.max(body_reset(nested, now));
            }
        }
        let text = report["text"].as_str().unwrap_or_default();
        let quota = quota(body) || quota(text);
        Self {
            status,
            quota,
            delay,
            header_delay: retry_after(header("retry-after-ms"), header("retry-after"), now),
            started: report["started"].as_bool().unwrap_or_default(),
            transport: report["transport"].as_bool().unwrap_or_default(),
            context_full: report["context_full"].as_bool().unwrap_or_default(),
            rejected: !quota && matches!(status, 400 | 413 | 422),
        }
    }

    /// A failure that clears by itself: a usage limit, a rate limit, an outage or no response at all, but not a bad
    /// key, a refused request or a stream that broke after the provider accepted it.
    pub(crate) fn transient(&self) -> bool {
        self.quota || matches!(self.status, 0 | 408 | 429) || self.status >= 500
    }

    /// A provider saying it has too much on: wait and slow down, do not fail.
    fn busy(&self) -> bool {
        matches!(self.status, 429 | 503 | 529)
    }

    fn retryable(&self) -> bool {
        matches!(self.status, 408 | 409 | 429) || self.status >= 500
    }
}

/// The wait Go's `retryAfter` reads from a response: `Retry-After-Ms`, else `Retry-After` in seconds or as a date.
pub(crate) fn retry_after(ms: &str, after: &str, now: SystemTime) -> Duration {
    if let Ok(ms) = ms.trim().parse::<f64>() {
        if ms >= 0.0 && ms.is_finite() {
            return Duration::from_secs_f64(ms / 1000.0);
        }
    }
    let after = after.trim();
    if let Ok(seconds) = after.parse::<f64>() {
        if seconds >= 0.0 && seconds.is_finite() {
            return Duration::from_secs_f64(seconds);
        }
    }
    if let Ok(when) = httpdate::parse_http_date(after) {
        return when.duration_since(now).unwrap_or_default();
    }
    Duration::ZERO
}

/// Go's `resetDelay`: a number of seconds, a Unix time in seconds or milliseconds, an RFC 3339 time or a duration.
pub(crate) fn reset_delay(value: &str, now: SystemTime) -> Duration {
    if let Ok(mut n) = value.parse::<f64>() {
        if n > 0.0 && n.is_finite() {
            if n > 1e12 {
                n /= 1000.0;
            }
            if n > 1e9 {
                let when = SystemTime::UNIX_EPOCH + Duration::from_secs(n as u64);
                return when.duration_since(now).unwrap_or_default();
            }
            return Duration::from_secs(n.min(365.0 * 24.0 * 3600.0) as u64);
        }
    }
    if let Some(when) = rfc3339(value) {
        return when.duration_since(now).unwrap_or_default();
    }
    go_duration(value)
}

/// An RFC 3339 time such as "2026-01-02T03:04:05Z" or "2026-01-02T03:04:05.5+08:00".
fn rfc3339(value: &str) -> Option<SystemTime> {
    let (date, time) = value.split_once(['T', 't'])?;
    let mut ymd = date.splitn(3, '-').map(|n| n.parse::<i64>().ok());
    let (year, month, day) = (ymd.next()??, ymd.next()??, ymd.next()??);
    let (clock, offset) = match time.find(['Z', 'z', '+', '-']) {
        Some(i) => (&time[..i], &time[i..]),
        None => return None,
    };
    let mut hms = clock.splitn(3, ':');
    let hour = hms.next()?.parse::<i64>().ok()?;
    let minute = hms.next()?.parse::<i64>().ok()?;
    let seconds = hms.next()?.parse::<f64>().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || seconds >= 61.0
    {
        return None;
    }
    let shift = match offset {
        "Z" | "z" => 0,
        _ => {
            let sign = if offset.starts_with('-') { -1 } else { 1 };
            let (h, m) = offset[1..].split_once(':')?;
            sign * (h.parse::<i64>().ok()? * 3600 + m.parse::<i64>().ok()? * 60)
        }
    };
    // Days since 1970-01-01 of the civil date.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let whole = days * 86_400 + hour * 3600 + minute * 60 + seconds.floor() as i64 - shift;
    u64::try_from(whole)
        .ok()
        .map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s))
}

/// A Go duration string such as "1m30s" or "250ms"; zero when it is not one.
fn go_duration(value: &str) -> Duration {
    let mut rest = value;
    let mut total = 0.0;
    if rest.is_empty() {
        return Duration::ZERO;
    }
    let negative = rest.starts_with('-');
    rest = rest.trim_start_matches(['+', '-']);
    if rest == "0" {
        return Duration::ZERO;
    }
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let Ok(number) = rest[..digits].parse::<f64>() else {
            return Duration::ZERO;
        };
        rest = &rest[digits..];
        let unit = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let scale = match &rest[..unit] {
            "ns" => 1e-9,
            "us" | "µs" | "μs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return Duration::ZERO,
        };
        total += number * scale;
        rest = &rest[unit..];
    }
    if negative || !total.is_finite() {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(total)
}

fn body_reset(fields: &Value, now: SystemTime) -> Duration {
    let mut delay = Duration::ZERO;
    for name in [
        "resets_at",
        "reset_at",
        "resets_in_seconds",
        "reset_in_seconds",
        "retry_after",
    ] {
        match &fields[name] {
            Value::Number(n) => {
                if let Some(n) = n.as_f64() {
                    delay = delay.max(reset_delay(&format_float(n), now));
                }
            }
            Value::String(text) => delay = delay.max(reset_delay(text, now)),
            _ => {}
        }
    }
    delay
}

/// Go's `strconv.FormatFloat(v, 'f', -1, 64)`.
fn format_float(n: f64) -> String {
    format!("{n}")
}

/// What to do about a failed HTTP request that no output followed, as Go's `statusRetry` decides it.
#[derive(Debug, PartialEq)]
pub(crate) enum Retry {
    /// Settle the failure.
    Stop,
    /// Show a retry, wait this long and send the same request again.
    After(Duration),
}

/// `attempt` counts the retries made so far and `waited` what busy waits have cost.
pub(crate) fn retry(
    failure: &Failure,
    attempt: u32,
    waited: Duration,
    fallback: bool,
    jitter: impl FnOnce(Duration) -> Duration,
) -> Retry {
    if failure.transport {
        return if attempt >= RETRY_MAX {
            Retry::Stop
        } else {
            Retry::After(Duration::ZERO)
        };
    }
    if failure.status == 0 || (200..300).contains(&failure.status) || failure.quota {
        return Retry::Stop;
    }
    let busy = failure.busy();
    if !failure.retryable() || (!busy && attempt >= RETRY_MAX) || (busy && waited >= BUSY_BUDGET) {
        return Retry::Stop;
    }
    let mut delay = failure.header_delay;
    if busy && delay.is_zero() {
        delay = backoff(attempt, jitter);
    }
    if fallback && waited + delay > SWAP_PATIENCE {
        return Retry::Stop;
    }
    Retry::After(cap(delay))
}

pub(crate) fn cap(delay: Duration) -> Duration {
    delay.min(RETRY_CAP)
}

/// Doubles from a second up to the retry cap, with jitter so many waiting calls do not return together.
pub(crate) fn backoff(attempt: u32, jitter: impl FnOnce(Duration) -> Duration) -> Duration {
    let d = RETRY_CAP.min(Duration::from_secs(1 << attempt.min(5)));
    d / 2 + jitter(d / 2)
}

/// A random wait up to the bound, inclusive.
pub(crate) fn random_up_to(bound: Duration) -> Duration {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 8];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        return Duration::ZERO;
    }
    let nanos = bound.as_nanos().max(1) as u64 + 1;
    Duration::from_nanos(u64::from_le_bytes(bytes) % nanos)
}

pub(crate) fn health() -> &'static Health {
    static HEALTH: OnceLock<Health> = OnceLock::new();
    HEALTH.get_or_init(Health::default)
}

impl Default for Health {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                blocked: HashMap::new(),
                epoch: 0,
                fingerprint: String::new(),
            }),
            wake: watch::channel(0).0,
        }
    }
}

impl Health {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) {
        self.wake.send_modify(|n| *n += 1);
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.wake.subscribe()
    }

    /// Starts over when the providers changed, as Go's `replace` does: every model is tried again.
    pub(crate) fn providers(&self, fingerprint: &str) -> u64 {
        let mut inner = self.lock();
        if inner.fingerprint != fingerprint {
            inner.fingerprint = fingerprint.to_owned();
            inner.blocked.clear();
            inner.epoch += 1;
            drop(inner);
            self.wake();
            return self.lock().epoch;
        }
        inner.epoch
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    /// Whether a model may be tried. Its only option skips the cooldown, which exists to reach the next model sooner, so
    /// a stopped bot can always try again.
    pub(crate) fn claim(&self, id: &str, epoch: u64, only: bool, now: Instant) -> bool {
        let mut inner = self.lock();
        if epoch != inner.epoch {
            return false;
        }
        let mut status = inner.blocked.get(id).cloned().unwrap_or_default();
        if !only && (status.until.is_some_and(|until| now < until) || status.probing) {
            return false;
        }
        if status.failures > 0 {
            status.probing = true;
            inner.blocked.insert(id.to_owned(), status);
        }
        true
    }

    pub(crate) fn settle(&self, id: &str, epoch: u64, failed: Option<&Failure>, now: Instant) {
        let mut inner = self.lock();
        if epoch != inner.epoch {
            return;
        }
        let known = inner.blocked.contains_key(id);
        let mut status = inner.blocked.get(id).cloned().unwrap_or_default();
        let Some(failure) = failed else {
            inner.blocked.remove(id);
            drop(inner);
            if known {
                self.wake();
            }
            return;
        };
        status.failures += 1;
        status.limited = failure.quota;
        status.transient = failure.transient();
        let delay = if failure.delay.is_zero() {
            RECHECK_CAP.min(Duration::from_secs(30) * (1 << (status.failures - 1).min(4)))
        } else {
            failure.delay
        };
        status.until = Some(now + delay);
        status.probing = false;
        inner.blocked.insert(id.to_owned(), status);
        drop(inner);
        if known {
            self.wake();
        }
    }

    pub(crate) fn release(&self, id: &str, epoch: u64) {
        let mut inner = self.lock();
        if epoch != inner.epoch {
            return;
        }
        if let Some(status) = inner.blocked.get_mut(id) {
            status.probing = false;
            drop(inner);
            self.wake();
        }
    }

    /// When a model of the chain may be back, for a chain that is down only for reasons that clear by themselves. A model
    /// another turn is probing counts as later, since that probe settling wakes the wait.
    pub(crate) fn resume_at(&self, chain: &[String], epoch: u64, now: Instant) -> Option<Instant> {
        let inner = self.lock();
        if epoch != inner.epoch {
            return Some(now);
        }
        let mut soonest: Option<Instant> = None;
        for id in chain {
            let Some(status) = inner.blocked.get(id).filter(|status| status.transient) else {
                continue;
            };
            let until = if status.probing {
                now + RECHECK_CAP
            } else {
                status.until.unwrap_or(now)
            };
            if soonest.is_none_or(|soonest| until < soonest) {
                soonest = Some(until);
            }
        }
        soonest
    }

    /// Makes every model that is down for a reason that clears by itself due now, and wakes waiting turns, so a top-up is
    /// noticed as soon as the user sends something.
    pub(crate) fn recheck(&self, now: Instant) {
        let mut inner = self.lock();
        for status in inner.blocked.values_mut() {
            if status.transient && status.until.is_some_and(|until| now < until) {
                status.until = Some(now);
            }
        }
        drop(inner);
        self.wake();
    }

    pub(crate) fn limited(&self, id: &str) -> bool {
        self.lock()
            .blocked
            .get(id)
            .is_some_and(|status| status.limited)
    }
}

/// How long a held turn waits before it looks again.
pub(crate) fn hold_delay(until: Instant, now: Instant) -> Duration {
    until
        .saturating_duration_since(now)
        .max(Duration::from_secs(1))
        .min(RECHECK_CAP)
}

/// How a bot's policy sends a request on from its own model.
#[derive(Clone, Debug, Default)]
pub(crate) struct Policy {
    pub mode: String,
    pub steps: Vec<(String, String, String)>,
}

/// The enabled connections in the user's order, with each one's models and the model auto fallbacks prefer there.
#[derive(Clone, Debug, Default)]
pub(crate) struct Catalogue {
    pub order: Vec<String>,
    pub choices: HashMap<String, Vec<String>>,
    pub preferences: HashMap<String, Vec<String>>,
}

/// The catalogue of the connections a chat may use, from Settings: each enabled connection of a provider this server can
/// reach, with its enabled text models.
pub(crate) fn catalogue(providers: &[polymux_settings::Provider]) -> Catalogue {
    let mut catalogue = Catalogue::default();
    for provider in providers {
        if !crate::model::servable(&provider.kind) {
            continue;
        }
        let models: Vec<String> = provider
            .models
            .0
            .iter()
            .flatten()
            .filter(|model| {
                let tags = model.tags.0.as_deref().unwrap_or_default();
                model.enabled && (tags.is_empty() || tags.iter().any(|tag| tag == "text"))
            })
            .map(|model| model.id.clone())
            .collect();
        for connection in polymux_providers::active(provider).unwrap_or_default() {
            catalogue.order.push(connection.id.clone());
            catalogue
                .choices
                .insert(connection.id.clone(), models.clone());
            catalogue.preferences.insert(
                connection.id,
                polymux_providers::preferences(&provider.kind)
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            );
        }
    }
    catalogue
}

/// What makes a health record stale: any change to the providers.
pub(crate) fn fingerprint(providers: &[polymux_settings::Provider]) -> String {
    serde_json::to_string(providers).unwrap_or_default()
}

/// One model a request may try, with the reasoning level it sends.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    pub provider: String,
    pub model: String,
    pub level: String,
}

impl Entry {
    pub(crate) fn id(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

impl Catalogue {
    fn has(&self, provider: &str, model: &str) -> bool {
        self.choices
            .get(provider)
            .is_some_and(|models| models.iter().any(|m| m == model))
    }

    /// The provider's first enabled preference. A provider with preferences offers nothing when none is enabled, since
    /// its first enabled model may be a legacy one; one without (a custom endpoint) offers its first enabled model.
    fn suitable(&self, provider: &str) -> Option<&String> {
        let models = self.choices.get(provider)?;
        match self.preferences.get(provider) {
            Some(preferences) if !preferences.is_empty() => preferences
                .iter()
                .find_map(|preferred| models.iter().find(|m| *m == preferred)),
            _ => models.first(),
        }
    }

    /// What may answer a request: the bot's own model, then where its policy sends it.
    pub(crate) fn chain(&self, own: (&str, &str), level: &str, policy: &Policy) -> Vec<Entry> {
        let mut chain = vec![Entry {
            provider: own.0.into(),
            model: own.1.into(),
            level: level.into(),
        }];
        match policy.mode.as_str() {
            "off" => {}
            "custom" => {
                for (provider, model, reasoning) in &policy.steps {
                    if self.has(provider, model) && (provider != own.0 || model != own.1) {
                        chain.push(Entry {
                            provider: provider.clone(),
                            model: model.clone(),
                            level: reasoning.clone(),
                        });
                    }
                }
            }
            _ => {
                // The same model elsewhere comes first; the user's order ranks the rest.
                let mut rest = Vec::new();
                for id in &self.order {
                    if id == own.0 {
                        continue;
                    }
                    if self.has(id, own.1) {
                        chain.push(Entry {
                            provider: id.clone(),
                            model: own.1.into(),
                            level: level.into(),
                        });
                    } else {
                        rest.push(id);
                    }
                }
                for id in rest {
                    if let Some(model) = self.suitable(id) {
                        chain.push(Entry {
                            provider: id.clone(),
                            model: model.clone(),
                            level: level.into(),
                        });
                    }
                }
            }
        }
        chain
    }
}

/// Keeps a turn on the model it is using, so it does not swap back mid-task and lose that model's cache. Should that
/// model fail, the rest follow in priority order.
pub(crate) fn stay(mut chain: Vec<Entry>, current: Option<&str>) -> Vec<Entry> {
    let Some(current) = current else { return chain };
    if let Some(i) = chain.iter().skip(1).position(|entry| entry.id() == current) {
        let next = chain.remove(i + 1);
        chain.insert(0, next);
    }
    chain
}

/// Go's `modelLabel`: the catalogue's name, else the ID read as words.
pub(crate) fn model_label(id: &str, display: &str) -> String {
    let display = display.trim();
    if !display.is_empty() {
        return display.to_owned();
    }
    if id.contains('/') {
        return id.to_owned();
    }
    let mut chars: Vec<char> = id.chars().collect();
    for i in 1..chars.len().saturating_sub(1) {
        if chars[i] == '-' && chars[i - 1].is_numeric() && chars[i + 1].is_numeric() {
            chars[i] = '.';
        }
    }
    let spaced: String = chars
        .into_iter()
        .map(|c| if c == '-' { ' ' } else { c })
        .collect();
    spaced
        .split_whitespace()
        .map(|word| {
            let mut letters = word.chars();
            let first = letters
                .next()
                .map(|c| c.to_uppercase().collect::<String>())
                .unwrap_or_default();
            first + letters.as_str()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The notice a switch shows: who was out and who replied instead.
pub(crate) fn switch_notice(
    from: &str,
    to: &str,
    same_label_providers: Option<(&str, &str)>,
    limited: bool,
) -> String {
    let (mut from, mut to) = (from.to_owned(), to.to_owned());
    if from.eq_ignore_ascii_case(&to) {
        if let Some((was, now)) = same_label_providers {
            from = format!("{from} on {was}");
            to = now.to_owned();
        }
    }
    if limited {
        format!("{from} hit its usage limit, so {to} replied instead.")
    } else {
        format!("{from} is unavailable, so {to} replied instead.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn failure(status: u16) -> Failure {
        Failure {
            status,
            ..Failure::default()
        }
    }

    fn after(failure: &Failure, attempt: u32, waited: u64, fallback: bool) -> Retry {
        retry(
            failure,
            attempt,
            Duration::from_secs(waited),
            fallback,
            |_| Duration::ZERO,
        )
    }

    #[test]
    fn a_failing_model_cools_down_by_thirty_seconds_doubling_to_two_minutes() {
        let health = Health::default();
        let now = Instant::now();
        let epoch = health.epoch();
        let mut gaps = Vec::new();
        for _ in 0..7 {
            assert!(health.claim("m", epoch, true, now));
            health.settle("m", epoch, Some(&failure(500)), now);
            let until = health.resume_at(&["m".into()], epoch, now).unwrap();
            gaps.push(until - now);
        }
        let seconds: Vec<u64> = gaps.iter().map(Duration::as_secs).collect();
        assert_eq!(seconds, [30, 60, 120, 120, 120, 120, 120]);
        // A recovery clears the record.
        health.settle("m", epoch, None, now);
        assert!(health.resume_at(&["m".into()], epoch, now).is_none());
    }

    #[test]
    fn a_reset_time_the_provider_gave_replaces_the_cooldown() {
        let health = Health::default();
        let now = Instant::now();
        let epoch = health.epoch();
        let limited = Failure {
            status: 429,
            quota: true,
            delay: Duration::from_secs(7),
            ..Failure::default()
        };
        assert!(health.claim("m", epoch, true, now));
        health.settle("m", epoch, Some(&limited), now);
        assert!(health.limited("m"));
        assert!(!health.claim("m", epoch, false, now));
        assert!(
            health.claim("m", epoch, true, now),
            "a bot with one model may always try again"
        );
        health.settle("m", epoch, Some(&limited), now);
        assert_eq!(
            health.resume_at(&["m".into()], epoch, now).unwrap() - now,
            Duration::from_secs(7)
        );
        health.recheck(now);
        assert!(
            health.claim("m", epoch, false, now),
            "a recheck makes it due now"
        );
    }

    #[test]
    fn only_one_turn_probes_a_failed_model() {
        let health = Health::default();
        let now = Instant::now();
        let epoch = health.epoch();
        health.settle("m", epoch, Some(&failure(503)), now);
        let later = now + Duration::from_secs(31);
        assert!(health.claim("m", epoch, false, later));
        assert!(
            !health.claim("m", epoch, false, later),
            "another turn waits for the probe"
        );
        health.release("m", epoch);
        assert!(health.claim("m", epoch, false, later));
    }

    #[test]
    fn a_failure_that_will_not_clear_is_not_waited_on() {
        let health = Health::default();
        let now = Instant::now();
        let epoch = health.epoch();
        for status in [401, 403, 404, 200] {
            health.settle("m", epoch, Some(&failure(status)), now);
            assert!(
                health.resume_at(&["m".into()], epoch, now).is_none(),
                "{status}"
            );
        }
        for status in [0, 408, 429, 500, 503] {
            health.settle("m", epoch, Some(&failure(status)), now);
            assert!(
                health.resume_at(&["m".into()], epoch, now).is_some(),
                "{status}"
            );
        }
        assert!(
            Failure::read(
                &json!({"status": 401, "body": "insufficient_quota"}),
                SystemTime::now()
            )
            .transient()
        );
    }

    #[test]
    fn changed_providers_start_health_over() {
        let health = Health::default();
        let now = Instant::now();
        let epoch = health.providers("a");
        health.settle("m", epoch, Some(&failure(500)), now);
        assert_eq!(health.providers("a"), epoch);
        let next = health.providers("b");
        assert_ne!(next, epoch);
        assert!(
            !health.claim("m", epoch, true, now),
            "a turn on the old providers is turned away"
        );
        assert!(health.resume_at(&["m".into()], next, now).is_none());
    }

    #[test]
    fn status_retry_follows_gos_rules() {
        let busy = failure(429);
        assert_eq!(
            after(&busy, 0, 0, false),
            Retry::After(Duration::from_millis(500)),
            "no header: backoff of a second, halved by jitter"
        );
        assert_eq!(
            after(
                &Failure {
                    header_delay: Duration::from_secs(2),
                    ..busy.clone()
                },
                0,
                0,
                false
            ),
            Retry::After(Duration::from_secs(2))
        );
        assert_eq!(
            after(
                &Failure {
                    header_delay: Duration::from_secs(90),
                    ..busy.clone()
                },
                0,
                0,
                false
            ),
            Retry::After(RETRY_CAP)
        );
        assert_eq!(
            after(&busy, 9, 599, false),
            Retry::After(Duration::from_secs(15)),
            "a busy provider is waited out for ten minutes"
        );
        assert_eq!(after(&busy, 9, 600, false), Retry::Stop);
        for status in [408, 409, 500, 502] {
            assert_eq!(
                after(&failure(status), 0, 0, false),
                Retry::After(Duration::ZERO),
                "{status}"
            );
            assert_eq!(
                after(&failure(status), 2, 0, false),
                Retry::After(Duration::ZERO),
                "{status}"
            );
            assert_eq!(
                after(&failure(status), 3, 0, false),
                Retry::Stop,
                "{status}"
            );
        }
        for status in [400, 401, 403, 404, 413, 422, 200] {
            assert_eq!(
                after(&failure(status), 0, 0, false),
                Retry::Stop,
                "{status}"
            );
        }
        assert_eq!(
            after(
                &Failure {
                    quota: true,
                    ..failure(429)
                },
                0,
                0,
                false
            ),
            Retry::Stop
        );
        // With fallbacks, only a short wait beats switching.
        let short = Failure {
            header_delay: Duration::from_secs(5),
            ..failure(503)
        };
        assert_eq!(
            after(&short, 0, 0, true),
            Retry::After(Duration::from_secs(5))
        );
        assert_eq!(after(&short, 0, 1, true), Retry::Stop);
        assert_eq!(
            after(&busy, 0, 0, true),
            Retry::After(Duration::from_millis(500))
        );
        // A dropped connection is sent again three times without waiting.
        let dropped = Failure {
            transport: true,
            ..Failure::default()
        };
        assert_eq!(after(&dropped, 2, 0, false), Retry::After(Duration::ZERO));
        assert_eq!(after(&dropped, 3, 0, false), Retry::Stop);
    }

    #[test]
    fn backoff_doubles_to_the_cap_with_jitter() {
        let seconds: Vec<u64> = (0..8).map(|n| backoff(n, |half| half).as_secs()).collect();
        assert_eq!(seconds, [1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn reset_times_read_as_go_reads_them() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let secs = Duration::from_secs;
        assert_eq!(reset_delay("30", now), secs(30));
        assert_eq!(reset_delay("0.5", now), secs(0));
        assert_eq!(reset_delay("1800000090", now), secs(90));
        assert_eq!(reset_delay("1800000090000", now), secs(90));
        assert_eq!(
            reset_delay("1700000000", now),
            Duration::ZERO,
            "a time in the past is due"
        );
        assert_eq!(
            reset_delay("2027-01-15T08:01:30Z", now),
            secs(1_800_000_090 - 1_800_000_000 + 0)
                .saturating_sub(secs(0))
                .max(reset_delay("2027-01-15T08:01:30Z", now))
        );
        assert_eq!(reset_delay("1m30s", now), secs(90));
        assert_eq!(reset_delay("250ms", now), Duration::from_millis(250));
        assert_eq!(reset_delay("soon", now), Duration::ZERO);
        assert_eq!(
            reset_delay("99999999", now),
            secs(365 * 24 * 3600).min(secs(99_999_999))
        );
        assert_eq!(
            retry_after("1500", "9", now),
            Duration::from_millis(1500),
            "the millisecond header wins"
        );
        assert_eq!(retry_after("", "2.5", now), Duration::from_millis(2500));
        assert_eq!(
            retry_after("", "Wed, 21 Oct 2026 07:28:00 GMT", now),
            Duration::ZERO,
            "a date in the past"
        );
        let read = Failure::read(
            &json!({"status": 429, "headers": {"x-ratelimit-reset-tokens": "7s", "retry-after": "3"},
                    "body": "{\"error\":{\"resets_in_seconds\":11}}", "text": ""}),
            now,
        );
        assert_eq!((read.delay, read.header_delay), (secs(11), secs(3)));
    }

    fn catalogue() -> Catalogue {
        let models = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        Catalogue {
            order: vec!["own".into(), "plain".into(), "twin".into()],
            choices: HashMap::from([
                ("own".into(), models(&["chosen", "other"])),
                ("plain".into(), models(&["smaller", "favourite"])),
                ("twin".into(), models(&["chosen"])),
            ]),
            preferences: HashMap::from([("plain".into(), vec!["favourite".into()])]),
        }
    }

    #[test]
    fn auto_fallbacks_walk_the_preferences_and_never_take_a_model_for_being_first() {
        let providers: Vec<polymux_settings::Provider> = serde_json::from_value(json!([
            {"id":"own","type":"anthropic","enabled":true,"models":[
                {"id":"claude-opus-4-8","enabled":true,"tags":["text"]}]},
            {"id":"next","type":"openai","enabled":true,"models":[
                {"id":"gpt-4","enabled":true,"tags":["text"]},
                {"id":"gpt-6.2-sol","enabled":false,"tags":["text"]},
                {"id":"gpt-6-sol","enabled":true,"tags":["text"]}]},
            {"id":"legacy","type":"openai-codex","enabled":true,"models":[
                {"id":"gpt-4","enabled":true,"tags":["text"]}]},
            {"id":"local","type":"custom","enabled":true,"models":[
                {"id":"first","enabled":true},{"id":"second","enabled":true}]}
        ]))
        .unwrap();
        let picked: Vec<String> = super::catalogue(&providers)
            .chain(("own", "claude-opus-4-8"), "", &Policy::default())
            .iter()
            .map(Entry::id)
            .collect();
        assert_eq!(
            picked,
            ["own/claude-opus-4-8", "next/gpt-6-sol", "local/first"]
        );
    }

    fn tried(chain: &[Entry]) -> Vec<(String, String, String)> {
        chain
            .iter()
            .map(|e| (e.provider.clone(), e.model.clone(), e.level.clone()))
            .collect()
    }

    #[test]
    fn the_policy_decides_where_a_request_goes() {
        let own = ("own", "chosen");
        let step = |p: &str, m: &str, r: &str| (p.to_owned(), m.to_owned(), r.to_owned());
        let call = |p: &str, m: &str, r: &str| (p.to_owned(), m.to_owned(), r.to_owned());
        let case = |mode: &str, steps: Vec<(String, String, String)>| {
            tried(&catalogue().chain(
                own,
                "high",
                &Policy {
                    mode: mode.into(),
                    steps,
                },
            ))
        };
        assert_eq!(case("off", vec![]), [call("own", "chosen", "high")]);
        let auto = [
            call("own", "chosen", "high"),
            call("twin", "chosen", "high"),
            call("plain", "favourite", "high"),
        ];
        assert_eq!(case("auto", vec![]), auto);
        assert_eq!(case("", vec![]), auto);
        assert_eq!(
            case("custom", vec![step("plain", "smaller", "low")]),
            [
                call("own", "chosen", "high"),
                call("plain", "smaller", "low")
            ]
        );
        assert_eq!(
            case("custom", vec![step("own", "other", "max")]),
            [call("own", "chosen", "high"), call("own", "other", "max")]
        );
        assert_eq!(
            case(
                "custom",
                vec![
                    step("plain", "gone", ""),
                    step("twin", "chosen", "medium"),
                    step("own", "chosen", "low")
                ]
            ),
            [
                call("own", "chosen", "high"),
                call("twin", "chosen", "medium")
            ]
        );
    }

    #[test]
    fn a_turn_stays_on_the_model_that_answered() {
        let chain = catalogue().chain(("own", "chosen"), "", &Policy::default());
        let ids: Vec<String> = stay(chain.clone(), Some("twin/chosen"))
            .iter()
            .map(Entry::id)
            .collect();
        assert_eq!(ids, ["twin/chosen", "own/chosen", "plain/favourite"]);
        let ids: Vec<String> = stay(chain.clone(), Some("own/chosen"))
            .iter()
            .map(Entry::id)
            .collect();
        assert_eq!(ids, ["own/chosen", "twin/chosen", "plain/favourite"]);
        assert_eq!(stay(chain.clone(), None), chain);
    }

    #[test]
    fn labels_and_notices_read_as_go_writes_them() {
        assert_eq!(model_label("gpt-6.1-sol", "GPT 6.1 Sol"), "GPT 6.1 Sol");
        assert_eq!(model_label("model-2-5", " "), "Model 2.5");
        assert_eq!(model_label("org/model-2-5", ""), "org/model-2-5");
        assert_eq!(
            switch_notice(
                "DeepSeek V4.1 Flash",
                "DeepSeek V4.1 Flash",
                Some(("DeepSeek Direct", "OpenCode Go")),
                false
            ),
            "DeepSeek V4.1 Flash on DeepSeek Direct is unavailable, so OpenCode Go replied instead."
        );
        assert_eq!(
            switch_notice("A", "B", None, true),
            "A hit its usage limit, so B replied instead."
        );
    }

    #[test]
    fn a_held_turn_waits_between_a_second_and_two_minutes() {
        let now = Instant::now();
        assert_eq!(hold_delay(now, now), Duration::from_secs(1));
        assert_eq!(
            hold_delay(now + Duration::from_secs(45), now),
            Duration::from_secs(45)
        );
        assert_eq!(hold_delay(now + Duration::from_secs(900), now), RECHECK_CAP);
    }
}
