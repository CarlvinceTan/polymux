//! Go's per-host limit on calls to a model provider, shared by every conversation of the server.
//!
//! A provider that answers busy (429, 503 or 529) is spoken to by fewer calls at once: no limit until it says so, then
//! half of what was in flight, growing back by one with each success until the limit lifts at 64. A call holds its
//! slot from the moment it is sent until a successful stream ends or the provider answers with anything else. The
//! worker makes the HTTP calls, so it asks this host for a slot before each request and tells it how the request went;
//! the host keeps one limit per provider host, as Go's `providerLoad` does, and queues the way Go does (every waiter wakes
//! at each change and the first to find room takes it).
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::Notify;

/// Where a limit of this size lifts.
const CEILING: usize = 64;

#[derive(Default)]
struct Count {
    /// 0 is no limit.
    limit: usize,
    inflight: usize,
}

/// The calls in flight to one provider host.
#[derive(Default)]
pub(crate) struct ProviderLoad {
    count: Mutex<Count>,
    changed: Notify,
}

static LOADS: LazyLock<Mutex<HashMap<String, Arc<ProviderLoad>>>> = LazyLock::new(Mutex::default);

/// The load of the provider at `base_url`, keyed by the URL's host and port as Go keys it.
pub(crate) fn load_for(base_url: &str) -> Arc<ProviderLoad> {
    let mut loads = LOADS.lock().unwrap_or_else(|e| e.into_inner());
    loads
        .entry(authority(base_url).to_owned())
        .or_default()
        .clone()
}

/// The `host:port` of a URL as written, without its scheme, user and path (Go's `URL.Host`).
fn authority(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..end];
    host.rsplit_once('@').map_or(host, |(_, host)| host)
}

impl ProviderLoad {
    /// Waits for room, then takes it. Dropping the wait takes nothing.
    pub(crate) async fn enter(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
                if count.limit == 0 || count.inflight < count.limit {
                    count.inflight += 1;
                    return;
                }
            }
            changed.await;
        }
    }

    /// Ends a call: 1 is a success, -1 the provider being busy, 0 anything else.
    pub(crate) fn leave(&self, outcome: i32) {
        {
            let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
            if outcome < 0 {
                count.limit = (count.inflight / 2).max(1);
            } else if outcome > 0 && count.limit > 0 {
                count.limit += 1;
                if count.limit >= CEILING {
                    count.limit = 0;
                }
            }
            count.inflight = count.inflight.saturating_sub(1);
        }
        self.changed.notify_waiters();
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> (usize, usize) {
        let count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        (count.limit, count.inflight)
    }
}

/// Whether a status is the provider saying it has too much on.
fn busy(status: u16) -> bool {
    matches!(status, 429 | 503 | 529)
}

/// The slot one worker run holds, released however the run ends.
#[derive(Default)]
pub(crate) struct Hold {
    held: Option<Arc<ProviderLoad>>,
    /// The response was a success, so the slot stays until its stream ends.
    streaming: bool,
}

impl Hold {
    /// Takes a slot from the provider's load. A slot still held from an earlier request is let go first.
    pub(crate) async fn take(&mut self, base_url: &str) {
        self.end();
        let load = load_for(base_url);
        load.enter().await;
        self.held = Some(load);
    }

    /// The provider answered: anything but a success ends the call now, as Go ends it before the body is read.
    pub(crate) fn response(&mut self, status: u16) {
        if (200..300).contains(&status) {
            self.streaming = self.held.is_some();
        } else if let Some(load) = self.held.take() {
            load.leave(if busy(status) { -1 } else { 0 });
        }
    }

    /// The reply's stream ended, or the run did: a stream that answered counts as a success whatever its end.
    pub(crate) fn end(&mut self) {
        if let Some(load) = self.held.take() {
            load.leave(if std::mem::take(&mut self.streaming) {
                1
            } else {
                0
            });
        }
        self.streaming = false;
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn the_limit_adapts_as_go_does() {
        let load = ProviderLoad::default();
        for _ in 0..8 {
            load.enter().await;
        }
        load.leave(-1);
        assert_eq!(load.state(), (4, 7));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), load.enter())
                .await
                .is_err()
        );
        for _ in 0..7 {
            load.leave(1);
        }
        assert_eq!(load.state(), (11, 0));
        while load.state().0 != 0 {
            load.enter().await;
            load.leave(1);
        }
    }

    #[tokio::test]
    async fn waiters_wake_when_a_slot_frees() {
        let load = Arc::new(ProviderLoad::default());
        load.enter().await;
        load.leave(-1);
        assert_eq!(load.state(), (1, 0));
        load.enter().await;
        let waiting = {
            let load = load.clone();
            tokio::spawn(async move { load.enter().await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        load.leave(0);
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(load.state(), (1, 1));
    }

    #[test]
    fn the_key_is_the_url_host_and_port() {
        assert_eq!(authority("http://127.0.0.1:8080/v1"), "127.0.0.1:8080");
        assert_eq!(
            authority("https://api.example.com/v1/x?y=1"),
            "api.example.com"
        );
        assert_eq!(
            authority("https://user:pw@api.example.com:443"),
            "api.example.com:443"
        );
    }

    #[tokio::test]
    async fn a_hold_is_let_go_as_the_call_went() {
        let load = load_for("http://hold.test:1/v1");
        let mut hold = Hold::default();
        hold.take("http://hold.test:1/v1").await;
        hold.response(503);
        assert_eq!(load.state(), (1, 0));
        hold.take("http://hold.test:1/v1").await;
        hold.response(200);
        assert_eq!(load.state(), (1, 1));
        drop(hold);
        assert_eq!(load.state(), (2, 0));
    }
}
