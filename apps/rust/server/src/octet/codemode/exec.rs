//! The host side of one script run: nested calls, output, the deadline and the decoding of what the VM reports,
//! ported from PiG's codemode/execution.go. Where the VM runs is engine.rs.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};

use super::engine::{self, CallResult, Output, StartData, VmMsg};
use super::js;

/// Stops a run or a nested call; the reason is the message of an abort.
#[derive(Clone)]
pub(crate) struct Cancel {
    rx: watch::Receiver<Option<String>>,
}

pub(crate) struct Canceller {
    tx: watch::Sender<Option<String>>,
}

pub(crate) const PLAIN_ABORT: &str = "This operation was aborted";

pub(crate) fn cancel_pair() -> (Canceller, Cancel) {
    let (tx, rx) = watch::channel(None);
    (Canceller { tx }, Cancel { rx })
}

impl Canceller {
    pub(crate) fn cancel(&self, reason: &str) {
        self.tx.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(reason.to_owned());
                true
            } else {
                false
            }
        });
    }
}

impl Cancel {
    pub(crate) fn reason(&self) -> Option<String> {
        self.rx.borrow().clone()
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.rx.borrow().is_some()
    }

    /// Resolves with the reason once cancelled; a dropped canceller never cancels.
    pub(crate) async fn cancelled(&self) -> String {
        let mut rx = self.rx.clone();
        loop {
            if let Some(reason) = rx.borrow_and_update().clone() {
                return reason;
            }
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// A nested call as the script made it.
pub(crate) struct Call {
    pub(crate) is_tool: bool,
    pub(crate) name: String,
    pub(crate) args: Option<String>,
    pub(crate) cancel: Cancel,
}

pub(crate) type Pending = Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send>>;

pub(crate) trait Calls: Send + Sync {
    /// Runs the synchronous prefix of a call, in the order the script made its calls, and returns the rest.
    fn start(&self, call: Call) -> Pending;
}

#[derive(Debug, PartialEq)]
pub(crate) enum Kind {
    Script,
    Timeout,
    Aborted,
    Sandbox,
}

#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) kind: Kind,
    pub(crate) name: String,
    pub(crate) message: String,
    pub(crate) stack: String,
}

impl Failure {
    fn of(kind: Kind, message: impl Into<String>) -> Failure {
        Failure {
            kind,
            name: String::new(),
            message: message.into(),
            stack: String::new(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct RunResult {
    pub(crate) failure: Option<Failure>,
    pub(crate) value: Option<String>,
    pub(crate) output: Vec<Output>,
}

pub(crate) struct Script {
    pub(crate) code: String,
    /// None is no deadline.
    pub(crate) timeout_ms: Option<f64>,
    pub(crate) tools: Vec<(String, String, String)>,
    pub(crate) globals: Vec<(String, bool)>,
    pub(crate) memory_limit: u32,
}

fn bridge_broken(reason: &str) -> Failure {
    Failure::of(
        Kind::Sandbox,
        format!(
            "Sandbox bridge broken: {reason}. The script may have modified built-ins such as a prototype's toJSON."
        ),
    )
}

fn valid_json(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

/// Decodes the prelude's description of a thrown error.
fn parse_script_error(text: &str) -> Result<Failure, String> {
    if !valid_json(text) {
        return Err("script error is not valid JSON".into());
    }
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let serde_json::Value::Object(fields) = value else {
        return Err(if value_is_array(text) {
            "script error is malformed".into()
        } else {
            "script error is not an object".into()
        });
    };
    let string = |key: &str| match fields.get(key) {
        None => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err("script error is malformed".to_owned()),
    };
    let message = match fields.get("message") {
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => return Err("script error is malformed".into()),
    };
    let name = string("name")?;
    let stack = string("stack")?;
    Ok(Failure {
        kind: Kind::Script,
        name: name.unwrap_or_default(),
        message,
        stack: stack.unwrap_or_default(),
    })
}

fn value_is_array(text: &str) -> bool {
    text.trim_start().starts_with('[')
}

/// Checks the prelude's list of [key, jsonText?] pairs. The store is not kept between calls, as in PiG's wrapper,
/// so only a malformed list matters.
fn check_store_writes(writes: &str) -> Result<(), String> {
    if !valid_json(writes) {
        return Err("store writes is not valid JSON".into());
    }
    let value: serde_json::Value = serde_json::from_str(writes).map_err(|e| e.to_string())?;
    let serde_json::Value::Array(entries) = value else {
        return Err("store writes are not an array".into());
    };
    let malformed = || "store writes contain a malformed entry".to_owned();
    for entry in entries {
        let serde_json::Value::Array(entry) = entry else {
            return Err(malformed());
        };
        if entry.is_empty() || !entry[0].is_string() {
            return Err(malformed());
        }
        if entry.len() != 1 && (entry.len() != 2 || !entry[1].is_string()) {
            return Err(malformed());
        }
        if let Some(serde_json::Value::String(text)) = entry.get(1) {
            if !valid_json(text) {
                let key = js::quote(entry[0].as_str().unwrap_or_default());
                return Err(format!("store value for {key} is not valid JSON"));
            }
        }
    }
    Ok(())
}

/// Runs the script. release runs when the VM has actually exited.
pub(crate) async fn execute(
    script: Script,
    calls: Arc<dyn Calls>,
    abort: Cancel,
    release: Box<dyn FnOnce() + Send>,
) -> RunResult {
    let mut output: Vec<Output> = Vec::new();
    let done = |failure: Option<Failure>, value: Option<String>, output: Vec<Output>| RunResult {
        failure,
        value,
        output,
    };
    if let Some(reason) = abort.reason() {
        release();
        return done(Some(Failure::of(Kind::Aborted, reason)), None, output);
    }
    // Compiling the module happens once per process and is not the script's time.
    let compiled = tokio::task::spawn_blocking(|| engine::compiled().map(|_| ())).await;
    let loaded = match compiled {
        Ok(result) => result,
        Err(e) => Err(e.to_string()),
    };
    if let Err(error) = loaded {
        release();
        return done(
            Some(Failure::of(
                Kind::Sandbox,
                format!("Failed to load QuickJS: {error}"),
            )),
            None,
            output,
        );
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let exited = Arc::new(AtomicBool::new(false));
    let on_exit = {
        let exited = exited.clone();
        Box::new(move || {
            exited.store(true, Ordering::SeqCst);
            release();
        }) as Box<dyn FnOnce() + Send>
    };
    let control = match engine::launch(
        StartData {
            code: script.code,
            tools: script.tools,
            globals: script.globals,
            memory_limit: script.memory_limit,
            store: Default::default(),
        },
        tx,
        on_exit,
    ) {
        Ok(control) => control,
        Err(error) => {
            return done(Some(Failure::of(Kind::Sandbox, error)), None, output);
        }
    };
    let deadline = script
        .timeout_ms
        .filter(|ms| ms.is_finite())
        .map(|ms| Box::pin(tokio::time::sleep(Duration::from_secs_f64(ms / 1000.0))));
    let timeout_ms = script.timeout_ms.unwrap_or(0.0);
    let mut deadline = deadline;
    let mut pending: HashMap<i64, Canceller> = HashMap::new();
    let mut tasks: tokio::task::JoinSet<(i64, String, Result<Option<String>, String>)> =
        tokio::task::JoinSet::new();
    let mut outcome: Option<(Option<Failure>, Option<String>)> = None;
    while outcome.is_none() {
        tokio::select! {
            reason = abort.cancelled() => {
                outcome = Some((Some(Failure::of(Kind::Aborted, reason)), None));
            }
            _ = async { deadline.as_mut().unwrap().await }, if deadline.is_some() => {
                outcome = Some((Some(Failure::of(Kind::Timeout, format!("Execution timed out after {} ms", js::number(timeout_ms)))), None));
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Ok((id, name, result))) = joined
                    && pending.remove(&id).is_some()
                {
                    let reply = match result {
                        Ok(Some(value)) if !value.is_empty() => {
                            if valid_json(&value) {
                                CallResult { id, ok: true, payload: Some(value) }
                            } else {
                                CallResult { id, ok: false, payload: Some(format!("Tool {} returned invalid JSON", go_quote(&name))) }
                            }
                        }
                        Ok(_) => CallResult { id, ok: true, payload: None },
                        Err(message) => CallResult { id, ok: false, payload: Some(message) },
                    };
                    let _ = control.results.send(reply);
                }
            }
            message = rx.recv() => {
                let Some(message) = message else {
                    outcome = Some((Some(Failure::of(Kind::Sandbox, "The VM exited before the script settled")), None));
                    continue;
                };
                match message {
                    VmMsg::Call { id, is_tool, name, args } => {
                        if pending.contains_key(&id) {
                            outcome = Some((Some(bridge_broken(&format!("duplicate call id {id}"))), None));
                            continue;
                        }
                        let (canceller, cancel) = cancel_pair();
                        pending.insert(id, canceller);
                        let future = calls.start(Call { is_tool, name: name.clone(), args, cancel });
                        tasks.spawn(async move { (id, name, future.await) });
                    }
                    VmMsg::Output(item) => output.push(item),
                    VmMsg::Done { ok, value, writes, error_text } => {
                        outcome = Some(if !ok {
                            match parse_script_error(&error_text) {
                                Ok(failure) => (Some(failure), None),
                                Err(reason) => (Some(bridge_broken(&reason)), None),
                            }
                        } else if let Some(value) = value.as_deref().filter(|v| !valid_json(v)).map(|_| "return value is not valid JSON") {
                            (Some(bridge_broken(value)), None)
                        } else if let Err(reason) = check_store_writes(writes.as_deref().unwrap_or("")) {
                            (Some(bridge_broken(&reason)), None)
                        } else {
                            (None, value)
                        });
                    }
                    VmMsg::Crash(message) | VmMsg::Failure(message) => {
                        outcome = Some((Some(Failure::of(Kind::Sandbox, message)), None));
                    }
                    VmMsg::Unknown => {
                        outcome = Some((Some(bridge_broken("unknown message from the worker")), None));
                    }
                }
            }
        }
    }
    let (failure, value) = outcome.unwrap();
    // The run is over: cancel what is still pending and stop the VM.
    for canceller in pending.values() {
        canceller.cancel(PLAIN_ABORT);
    }
    control.interrupt.store(true, Ordering::SeqCst);
    let halt = control.halt.clone();
    let vm_exited = exited.clone();
    tokio::spawn(async move {
        tokio::time::sleep(engine::TERMINATION_GRACE).await;
        if !vm_exited.load(Ordering::SeqCst) {
            halt.store(true, Ordering::SeqCst);
        }
    });
    drop(control);
    // Messages the VM still posted are dropped; what the script produced before the end is kept.
    while let Ok(VmMsg::Output(item)) = rx.try_recv() {
        output.push(item);
    }
    while tasks.join_next().await.is_some() {}
    done(failure, value, output)
}

/// Go's %q for a name, enough for tool names.
fn go_quote(name: &str) -> String {
    format!("{name:?}")
}

/// A worker slot count shared by every script in the process; scripts wait for one in arrival order.
pub(crate) struct Admission {
    inner: Mutex<AdmissionState>,
}

struct AdmissionState {
    active: usize,
    waiters: VecDeque<(u64, oneshot::Sender<()>)>,
    next: u64,
}

pub(crate) enum Reserved {
    Slot,
    Aborted,
    TimedOut,
}

pub(crate) static ADMISSION: Admission = Admission {
    inner: Mutex::new(AdmissionState {
        active: 0,
        waiters: VecDeque::new(),
        next: 0,
    }),
};

/// PI_CODEMODE_MAX_WORKERS if it is a positive integer, else PiG's default of two. The Go server sets 32 when
/// the variable is empty.
fn max_workers() -> usize {
    match std::env::var("PI_CODEMODE_MAX_WORKERS") {
        Ok(text) => match text.trim().parse::<f64>() {
            Ok(n) if n > 0.0 && n.fract() == 0.0 && n.is_finite() => n as usize,
            _ => {
                if text.is_empty() {
                    32
                } else {
                    2
                }
            }
        },
        Err(_) => 32,
    }
}

impl Admission {
    fn admit(state: &mut AdmissionState) {
        while state.active < max_workers() {
            let Some((_, waiter)) = state.waiters.pop_front() else {
                break;
            };
            if waiter.send(()).is_ok() {
                state.active += 1;
            }
        }
    }

    pub(crate) fn release(&self) {
        let mut state = self.inner.lock().unwrap();
        state.active = state.active.saturating_sub(1);
        Self::admit(&mut state);
    }

    /// Takes one slot, waiting in arrival order while all are taken.
    pub(crate) async fn reserve(&self, abort: &Cancel, timeout: Duration) -> Reserved {
        if abort.is_cancelled() {
            return Reserved::Aborted;
        }
        let (grant, granted) = oneshot::channel();
        let id = {
            let mut state = self.inner.lock().unwrap();
            let id = state.next;
            state.next += 1;
            state.waiters.push_back((id, grant));
            Self::admit(&mut state);
            id
        };
        let mut granted = granted;
        let outcome = tokio::select! {
            result = &mut granted => {
                if result.is_ok() { return Reserved::Slot }
                Reserved::Aborted
            }
            _ = abort.cancelled() => Reserved::Aborted,
            _ = tokio::time::sleep(timeout) => Reserved::TimedOut,
        };
        let mut state = self.inner.lock().unwrap();
        // The slot may have been granted as the wait ended; give it back.
        if granted.try_recv().is_ok() {
            state.active = state.active.saturating_sub(1);
            Self::admit(&mut state);
            return outcome;
        }
        state.waiters.retain(|(waiter, _)| *waiter != id);
        outcome
    }
}
