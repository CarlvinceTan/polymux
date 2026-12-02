use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

#[derive(Default)]
pub(crate) struct WakeHub(Mutex<HashMap<String, Arc<WakeState>>>);

#[derive(Default)]
struct WakeState {
    changed: Mutex<bool>,
    ready: Condvar,
}

/// A one-shot notification. Subscribe before reading or claiming work.
pub struct Wake(Arc<WakeState>);

impl Wake {
    pub fn wait(&self, timeout: Duration) -> bool {
        let changed = self.0.changed.lock().unwrap();
        *self
            .0
            .ready
            .wait_timeout_while(changed, timeout, |changed| !*changed)
            .unwrap()
            .0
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
            *state.changed.lock().unwrap() = true;
            state.ready.notify_all();
        }
    }
}

#[derive(Default)]
pub(crate) struct Wakes {
    pub(crate) events: WakeHub,
    pub(crate) jobs: WakeHub,
}
