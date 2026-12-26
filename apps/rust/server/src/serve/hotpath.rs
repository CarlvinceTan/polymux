//! What every tool call reads on its way to the gates: the plugin rows, cached by the store's plugin revision, and one
//! HTTP client for plugin services. Kept free of server types so the benches can include it.

use polymux_store::Store;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// One plugin row, with its record parsed once. `info` is `None` when the record didn't parse.
pub(crate) struct Row<T> {
    pub(crate) name: String,
    pub(crate) chats: Vec<String>,
    pub(crate) info: Option<T>,
}

/// The plugin rows as of one revision. Readers hold the store's lock, so rows and revision agree.
pub(crate) struct Rows<T> {
    slot: Mutex<Option<(u64, Arc<Vec<Row<T>>>)>>,
}

impl<T> Rows<T> {
    pub(crate) const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }

    /// The rows at the store's current revision, and that revision. A store without one is read every time.
    pub(crate) fn read(
        &self,
        store: &Store,
        parse: impl Fn(&str) -> Option<T>,
    ) -> rusqlite::Result<(Option<u64>, Arc<Vec<Row<T>>>)> {
        let Ok(rev) = store.plugin_rev() else {
            return Ok((None, Arc::new(load(store, &parse)?)));
        };
        let mut slot = self.slot.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some((cached, rows)) = slot.as_ref()
            && *cached == rev
        {
            return Ok((Some(rev), rows.clone()));
        }
        let rows = Arc::new(load(store, &parse)?);
        *slot = Some((rev, rows.clone()));
        Ok((Some(rev), rows))
    }
}

pub(crate) fn load<T>(
    store: &Store,
    parse: &impl Fn(&str) -> Option<T>,
) -> rusqlite::Result<Vec<Row<T>>> {
    Ok(store
        .plugins()?
        .into_iter()
        .map(|saved| Row {
            info: parse(&saved.data),
            name: saved.name,
            chats: saved.chats,
        })
        .collect())
}

/// The client every plugin request shares, so loopback connections are reused. Each request sets its own timeout.
pub(crate) fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("plugin client")
    })
}

/// POSTs `body` to a plugin service and returns at most `limit` bytes of a 200 answer, or nothing.
pub(crate) async fn post(
    address: &str,
    token: &str,
    path: &str,
    body: String,
    wait: Duration,
    limit: usize,
) -> Option<bytes::Bytes> {
    let response = client()
        .post(format!("http://{address}{path}"))
        .timeout(wait)
        .header("Authorization", format!("Bearer {token}"))
        .body(body)
        .send()
        .await
        .ok()?;
    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    Some(bytes.slice(..bytes.len().min(limit)))
}

/// Moves whenever a plugin's own rules may have changed outside its row: a request into its API, its settings, an
/// answered approval, a service starting or stopping. Bumped before and after a change, so a decision asked while one
/// is in flight never lands under the version that follows it.
static POLICY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn policy() -> u64 {
    POLICY.load(std::sync::atomic::Ordering::SeqCst)
}

pub(crate) fn policy_changed() {
    POLICY.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// What the gate chain settled about a call. A question is never kept.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Settled {
    Allow,
    Deny(String),
}

/// One call's place in the decision cache: the key, and the versions it was asked under.
pub(crate) struct Ticket {
    key: [u8; 32],
    rev: u64,
    policy: u64,
}

/// Gate decisions that every answering gate marked cacheable, keyed by the plugin rows' revision, the policy version,
/// the chain of gates in order and the call. A changed row or policy only ever misses.
pub(crate) struct Decisions {
    map: Mutex<std::collections::HashMap<[u8; 32], Settled>>,
}

const DECISIONS_LIMIT: usize = 4096;

impl Decisions {
    pub(crate) fn new() -> Self {
        Self {
            map: Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// The ticket for a call asked now, at row revision `rev`, of `chain`'s (plugin, chat) gates in order.
    pub(crate) fn ticket(rev: u64, chain: &[(&str, &str)], call: &[&str]) -> Ticket {
        use sha2::Digest;
        let policy = policy();
        let mut hash = sha2::Sha256::new();
        hash.update(rev.to_le_bytes());
        hash.update(policy.to_le_bytes());
        let mut field = |text: &str| {
            hash.update((text.len() as u64).to_le_bytes());
            hash.update(text.as_bytes());
        };
        for (plugin, chat) in chain {
            field(plugin);
            field(chat);
        }
        field("");
        for part in call {
            field(part);
        }
        Ticket {
            key: hash.finalize().into(),
            rev,
            policy,
        }
    }

    pub(crate) fn get(&self, ticket: &Ticket) -> Option<Settled> {
        self.map.lock().unwrap().get(&ticket.key).cloned()
    }

    /// Keeps what the gates settled, unless the rows (now at `rev`) or the policy moved since the ticket was cut.
    pub(crate) fn settle(&self, ticket: Ticket, settled: Settled, rev: u64) {
        if rev != ticket.rev || policy() != ticket.policy {
            return;
        }
        let mut map = self.map.lock().unwrap();
        if map.len() >= DECISIONS_LIMIT {
            map.clear();
        }
        map.insert(ticket.key, settled);
    }
}

/// An event for plugins that subscribe to it. It names what happened and never carries text, arguments, tool output
/// or secrets.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct Event {
    pub(crate) event: &'static str,
    pub(crate) chat: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) agent: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) run: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) role: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) status: String,
}

pub(crate) const EVENTS_LIMIT: usize = 1024;

/// Where events wait for delivery. Delivery is best effort: a full queue drops the event rather than slow the server.
pub(crate) struct Events {
    queue: tokio::sync::mpsc::Sender<Event>,
}

impl Events {
    pub(crate) fn new() -> (Self, tokio::sync::mpsc::Receiver<Event>) {
        let (queue, rx) = tokio::sync::mpsc::channel(EVENTS_LIMIT);
        (Self { queue }, rx)
    }

    pub(crate) fn enqueue(&self, event: Event) -> bool {
        self.queue.try_send(event).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    fn verdict(allowing: bool) -> Settled {
        if allowing {
            Settled::Allow
        } else {
            Settled::Deny("no".into())
        }
    }

    /// A gate whose verdict flips with every change, made the way the server makes them: a row write moves the
    /// revision before and after (two statements), a request into the plugin's API moves the policy before and after.
    /// Readers decide through the cache meanwhile, as `check` does. Every settled (revision, policy) pair has one
    /// verdict, and a cached decision read at that pair must be it: a deny kept under old rules never reads as an allow
    /// under new ones.
    #[test]
    fn a_change_during_a_decision_never_turns_a_cached_deny_into_an_allow() {
        let decisions = Arc::new(Decisions::new());
        let allowing = Arc::new(AtomicBool::new(false));
        let rev = Arc::new(AtomicU64::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let settled = Arc::new(Mutex::new(HashMap::from([((0, policy()), false)])));
        let writer = {
            let (allowing, rev, done, settled) =
                (allowing.clone(), rev.clone(), done.clone(), settled.clone());
            std::thread::spawn(move || {
                for round in 0..3000 {
                    if round % 3 == 0 {
                        rev.fetch_add(1, Ordering::SeqCst);
                        allowing.fetch_xor(true, Ordering::SeqCst);
                        rev.fetch_add(1, Ordering::SeqCst);
                    } else {
                        policy_changed();
                        allowing.fetch_xor(true, Ordering::SeqCst);
                        policy_changed();
                    }
                    let now = (rev.load(Ordering::SeqCst), policy());
                    settled
                        .lock()
                        .unwrap()
                        .insert(now, allowing.load(Ordering::SeqCst));
                    std::thread::yield_now();
                }
                done.store(true, Ordering::SeqCst);
            })
        };
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (decisions, allowing, rev, done) =
                    (decisions.clone(), allowing.clone(), rev.clone(), done.clone());
                std::thread::spawn(move || {
                    let mut hits = Vec::new();
                    while !done.load(Ordering::SeqCst) {
                        let ticket = Decisions::ticket(
                            rev.load(Ordering::SeqCst),
                            &[("gate", "chat")],
                            &["bot", "/", "bash", "{}"],
                        );
                        let at = (ticket.rev, ticket.policy);
                        match decisions.get(&ticket) {
                            Some(hit) => hits.push((at, hit)),
                            None => {
                                let said = verdict(allowing.load(Ordering::SeqCst));
                                decisions.settle(ticket, said, rev.load(Ordering::SeqCst));
                            }
                        }
                    }
                    hits
                })
            })
            .collect();
        writer.join().unwrap();
        let settled = settled.lock().unwrap();
        let mut checked = 0;
        for reader in readers {
            for (at, hit) in reader.join().unwrap() {
                // A pair cut in the middle of a change has no single answer and is never one a reader settles under
                // once the change completes.
                if let Some(allowing) = settled.get(&at) {
                    assert_eq!(hit, verdict(*allowing), "revision {}, policy {}", at.0, at.1);
                    checked += 1;
                }
            }
        }
        assert!(checked > 100, "only {checked} cached decisions were read back");
    }

    #[test]
    fn a_ticket_names_the_whole_call() {
        let base = Decisions::ticket(1, &[("gate", "chat")], &["bot", "/", "bash", "{}"]);
        for other in [
            Decisions::ticket(2, &[("gate", "chat")], &["bot", "/", "bash", "{}"]),
            Decisions::ticket(1, &[("gate", "other")], &["bot", "/", "bash", "{}"]),
            Decisions::ticket(1, &[("gate", "chat"), ("more", "chat")], &["bot", "/", "bash", "{}"]),
            Decisions::ticket(1, &[("more", "chat"), ("gate", "chat")], &["bot", "/", "bash", "{}"]),
            Decisions::ticket(1, &[("gate", "chat")], &["bot", "/", "bash", "{\"a\":1}"]),
            Decisions::ticket(1, &[("gate", "chat")], &["bo", "t/", "bash", "{}"]),
        ] {
            assert_ne!(base.key, other.key);
        }
    }
}
