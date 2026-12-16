use event_listener::{Event, Listener};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Default)]
pub(crate) struct WakeHub(Mutex<HashMap<String, Arc<WakeState>>>);

#[derive(Default)]
struct WakeState {
    changed: AtomicBool,
    ready: Event,
}

/// A one-shot notification. Subscribe before reading or claiming work.
pub struct Wake(Arc<WakeState>);

impl Wake {
    pub fn wait(&self, timeout: Duration) -> bool {
        let listener = self.0.ready.listen();
        self.0.changed.load(Ordering::Acquire) || listener.wait_timeout(timeout).is_some()
    }

    pub async fn notified(&self) {
        let listener = self.0.ready.listen();
        if !self.0.changed.load(Ordering::Acquire) {
            listener.await;
        }
    }
}

impl WakeHub {
    pub(crate) fn watch(&self, thread: &str) -> Wake {
        Wake(Arc::clone(
            self.0.lock().unwrap().entry(thread.to_owned()).or_default(),
        ))
    }

    pub(crate) fn notify(&self, thread: &str) {
        if let Some(state) = self.0.lock().unwrap().remove(thread) {
            state.changed.store(true, Ordering::Release);
            state.ready.notify(usize::MAX);
        }
    }
}

#[derive(Default)]
pub(crate) struct Wakes {
    pub(crate) events: WakeHub,
    pub(crate) jobs: WakeHub,
}
