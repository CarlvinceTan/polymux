use crate::{Body, State, fail, full, octet, response};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Default)]
struct Active {
    /// Worker turns by thread, agent and run, each with the token it was registered under.
    workers: Vec<(String, String, Option<String>, u64, Abort)>,
    next: u64,
    cancels: Vec<(String, Arc<Cancel>)>,
    /// Shell process groups a turn started, by thread and agent.
    shells: Vec<(String, String, u32, Arc<AtomicBool>)>,
    /// Background calls that left their turn, by thread and agent.
    jobs: Vec<(String, String, Arc<AtomicBool>, Abort)>,
}

type Abort = Arc<dyn Fn() + Send + Sync>;

/// A background call a Stop ends without a note (Go's `shellJob`).
pub(crate) struct JobGuard {
    turns: Arc<Turns>,
    quiet: Arc<AtomicBool>,
}

impl JobGuard {
    pub(crate) fn quiet(&self) -> bool {
        self.quiet.load(Ordering::Acquire)
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        let mut active = self.turns.0.lock().unwrap();
        active
            .jobs
            .retain(|(_, _, quiet, _)| !Arc::ptr_eq(quiet, &self.quiet));
    }
}

/// Abort signal for a multi-step group turn.
#[derive(Default)]
pub(crate) struct Cancel {
    stopped: AtomicBool,
    wake: Notify,
}

impl Cancel {
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) async fn wait(&self) {
        let notified = self.wake.notified();
        if self.is_stopped() {
            return;
        }
        notified.await;
    }

    fn trip(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake.notify_waiters();
    }
}

/// Removes a registered turn cancel signal when the turn exits.
pub(crate) struct CancelGuard {
    turns: Arc<Turns>,
    cancel: Arc<Cancel>,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        let mut active = self.turns.0.lock().unwrap();
        active
            .cancels
            .retain(|(_, item)| !Arc::ptr_eq(item, &self.cancel));
    }
}

/// Removes a running shell from the stop registry when its tool call returns.
pub(crate) struct ShellGuard {
    turns: Arc<Turns>,
    pid: u32,
    /// Set by a Stop, so a command it ends leaves no note (Go's `shellJob.quiet`).
    quiet: Arc<AtomicBool>,
}

impl ShellGuard {
    pub(crate) fn quiet(&self) -> bool {
        self.quiet.load(Ordering::Acquire)
    }
}

impl Drop for ShellGuard {
    fn drop(&mut self) {
        let mut active = self.turns.0.lock().unwrap();
        active.shells.retain(|(_, _, pid, _)| *pid != self.pid);
    }
}

/// The worker turns serve runtimes can interrupt, by thread, agent and Octet process ID.
#[derive(Default)]
pub(crate) struct Turns(Mutex<Active>);

impl Turns {
    /// Registers a worker turn; `abort` ends just that turn.
    pub(crate) fn began_run(
        &self,
        thread: &str,
        agent: &str,
        run: Option<&str>,
        abort: Abort,
    ) -> u64 {
        let mut active = self.0.lock().unwrap();
        active.next += 1;
        let token = active.next;
        active.workers.push((
            thread.to_owned(),
            agent.to_owned(),
            run.map(str::to_owned),
            token,
            abort,
        ));
        token
    }

    pub(crate) fn ended_run(&self, token: u64) {
        let mut active = self.0.lock().unwrap();
        active.workers.retain(|(_, _, _, item, _)| *item != token);
    }

    pub(crate) fn track_turn(self: &Arc<Self>, thread: &str) -> (Arc<Cancel>, CancelGuard) {
        let cancel = Arc::new(Cancel::default());
        self.0
            .lock()
            .unwrap()
            .cancels
            .push((thread.to_owned(), cancel.clone()));
        (
            cancel.clone(),
            CancelGuard {
                turns: self.clone(),
                cancel,
            },
        )
    }

    /// Registers a run's cancel signal under its thread and its own ID, so a thread Stop
    /// and a run cancel both reach the host tool the run is waiting on.
    pub(crate) fn track_run(
        self: &Arc<Self>,
        thread: &str,
        run: &str,
    ) -> (Arc<Cancel>, CancelGuard) {
        let cancel = Arc::new(Cancel::default());
        let mut active = self.0.lock().unwrap();
        active.cancels.push((thread.to_owned(), cancel.clone()));
        active.cancels.push((run.to_owned(), cancel.clone()));
        drop(active);
        (
            cancel.clone(),
            CancelGuard {
                turns: self.clone(),
                cancel,
            },
        )
    }

    pub(crate) fn halt_run(&self, run_id: &str) {
        let active = self.0.lock().unwrap();
        for (id, cancel) in &active.cancels {
            if id == run_id {
                cancel.trip();
            }
        }
        for (_, _, run, _, abort) in &active.workers {
            if run.as_deref() == Some(run_id) {
                abort();
            }
        }
    }

    /// Go's `Detach`: a command that outlives its turn stays stoppable by the
    /// thread or agent that started it.
    pub(crate) fn began_shell(self: &Arc<Self>, thread: &str, agent: &str, pid: u32) -> ShellGuard {
        let quiet = Arc::new(AtomicBool::new(false));
        self.0.lock().unwrap().shells.push((
            thread.to_owned(),
            agent.to_owned(),
            pid,
            quiet.clone(),
        ));
        ShellGuard {
            turns: self.clone(),
            pid,
            quiet,
        }
    }

    /// Registers a call that left its turn, so a Stop of its thread or agent can end it.
    pub(crate) fn began_job(self: &Arc<Self>, thread: &str, agent: &str, abort: Abort) -> JobGuard {
        let quiet = Arc::new(AtomicBool::new(false));
        self.0.lock().unwrap().jobs.push((
            thread.to_owned(),
            agent.to_owned(),
            quiet.clone(),
            abort,
        ));
        JobGuard {
            turns: self.clone(),
            quiet,
        }
    }

    pub(crate) fn halt(&self, thread: &str) {
        self.snapshot(thread).halt();
    }

    /// What a Stop of this thread reaches right now. Go reads the cancel of the work in
    /// progress before it marks the runs stopped, so a run that starts afterwards, such as
    /// a message steered into the stopped run, is not cancelled with it.
    pub(crate) fn snapshot(&self, thread: &str) -> Stopping {
        let active = self.0.lock().unwrap();
        Stopping {
            cancels: active
                .cancels
                .iter()
                .filter(|(id, _)| id == thread)
                .map(|(_, cancel)| cancel.clone())
                .collect(),
            shells: active
                .shells
                .iter()
                .filter(|(id, agent, _, _)| id == thread || agent == thread)
                .map(|(_, _, pid, quiet)| (*pid, quiet.clone()))
                .collect(),
            jobs: active
                .jobs
                .iter()
                .filter(|(id, agent, _, _)| id == thread || agent == thread)
                .map(|(_, _, quiet, abort)| (quiet.clone(), abort.clone()))
                .collect(),
            workers: active
                .workers
                .iter()
                .filter(|(id, agent, _, _, _)| id == thread || agent == thread)
                .map(|(_, _, _, _, abort)| abort.clone())
                .collect(),
        }
    }
}

/// The signals, shells and workers a Stop was aimed at when it arrived.
pub(crate) struct Stopping {
    cancels: Vec<Arc<Cancel>>,
    shells: Vec<(u32, Arc<AtomicBool>)>,
    jobs: Vec<(Arc<AtomicBool>, Abort)>,
    workers: Vec<Abort>,
}

impl Stopping {
    pub(crate) fn halt(&self) {
        for cancel in &self.cancels {
            cancel.trip();
        }
        // A shell leads its own process group, so the signal reaches the whole
        // command, including anything it started.
        for (pid, quiet) in &self.shells {
            quiet.store(true, Ordering::Release);
            crate::sys::kill_group(*pid);
        }
        for (quiet, abort) in &self.jobs {
            quiet.store(true, Ordering::Release);
            abort();
        }
        for abort in &self.workers {
            // The worker drops the turn's task, which closes its provider stream and releases its writer lock.
            abort();
        }
    }
}

pub(crate) fn target(path: &str) -> Option<std::borrow::Cow<'_, str>> {
    let ["", "threads", id, "stop"] = path.split('/').collect::<Vec<_>>()[..] else {
        return None;
    };
    percent_encoding::percent_decode_str(id).decode_utf8().ok()
}

pub(crate) fn mismatch() -> Response<Body> {
    let mut reply = response(
        StatusCode::METHOD_NOT_ALLOWED,
        "text/plain; charset=utf-8",
        full("Method Not Allowed\n"),
    );
    reply
        .headers_mut()
        .insert(header::ALLOW, header::HeaderValue::from_static("POST"));
    reply
}

pub(crate) async fn post(
    state: State,
    turns: &Turns,
    settle: Option<&Path>,
    req: Request<Incoming>,
) -> Response<Body> {
    let Some(target) = target(req.uri().path()) else {
        return missing();
    };
    if req.method() != Method::POST {
        return mismatch();
    }
    let withdraw = form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
        .any(|(key, value)| key == "queued" && value == "1");
    thread(state, turns, settle, &target, withdraw).await
}

/// Stops the reply running in a chat, and with `withdraw` what waits behind it.
pub(crate) async fn thread(
    state: State,
    turns: &Turns,
    settle: Option<&Path>,
    target: &str,
    withdraw: bool,
) -> Response<Body> {
    let target = target.to_owned();
    let (stopping, direct) = {
        let mut store = state.lock().unwrap();
        // Taken under the store lock, so no run can start between what is stopped in the
        // journal and what is signalled: the work a stop releases, such as a message
        // steered into the stopped run, is not signalled with it.
        let stopping = turns.snapshot(&target);
        let direct = match store.has_thread(&target) {
            Ok(false) => return missing(),
            Err(_) => return server_error(),
            Ok(true) => match store.has_direct_thread(&target) {
                Ok(true) => {
                    if let Err(error) = store.stop_direct(&target, withdraw) {
                        eprintln!("prompt stop failed for {target}: {error}");
                        return server_error();
                    }
                    true
                }
                Ok(false) => {
                    if let Err(error) = store.stop_group(&target, withdraw) {
                        eprintln!("group stop failed for {target}: {error}");
                        return server_error();
                    }
                    false
                }
                Err(_) => return server_error(),
            },
        };
        (stopping, direct)
    };
    stopping.halt();
    if direct {
        settle_journal(settle).await;
    }
    response(
        StatusCode::OK,
        "application/json",
        full("{\"stopped\":true}\n"),
    )
}

// A killed worker releases its writer lock within milliseconds; the stop waits so the journal
// is back at the durable transcript before a new turn can publish a receipt.
async fn settle_journal(settle: Option<&Path>) {
    if let Some(data) = settle {
        let mut waited = false;
        for _ in 0..400 {
            match octet::prompt::recover_stopped(data) {
                Ok(()) => break,
                Err(error)
                    if matches!(
                        error.downcast_ref::<std::fs::TryLockError>(),
                        Some(std::fs::TryLockError::WouldBlock)
                    ) => {}
                Err(error) => {
                    eprintln!("prompt stop settlement deferred: {error}");
                    break;
                }
            }
            waited = true;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if waited && data.join(".prompt-checkpoint").exists() {
            eprintln!("prompt stop is still awaiting the writer lock");
        }
    }
}

fn missing() -> Response<Body> {
    fail(
        StatusCode::NOT_FOUND,
        "not_found",
        "Conversation not found.",
    )
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_and_run_cancel_trip_a_registered_run_until_it_exits() {
        let turns = Arc::new(Turns::default());
        let (by_thread, thread_guard) = turns.track_run("thread", "run:1");
        let (by_run, run_guard) = turns.track_run("other", "run:2");
        turns.halt("thread");
        assert!(by_thread.is_stopped());
        assert!(!by_run.is_stopped());
        turns.halt_run("run:2");
        assert!(by_run.is_stopped());
        drop((thread_guard, run_guard));
        assert!(turns.0.lock().unwrap().cancels.is_empty());
    }

    #[tokio::test]
    async fn a_stopped_signal_wakes_a_waiter_and_stays_set() {
        let turns = Arc::new(Turns::default());
        let (cancel, _guard) = turns.track_run("thread", "run:1");
        let waiting = tokio::spawn({
            let cancel = cancel.clone();
            async move { cancel.wait().await }
        });
        tokio::task::yield_now().await;
        turns.halt("thread");
        waiting.await.unwrap();
        cancel.wait().await;
    }
}
