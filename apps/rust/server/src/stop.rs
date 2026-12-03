use crate::{Body, State, fail, full, octet, response};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use std::{ffi::c_int, path::Path, sync::Mutex, time::Duration};

/// The worker turns serve runtimes can interrupt, by thread and Octet process ID.
#[derive(Default)]
pub(crate) struct Turns(Mutex<Vec<(String, u32)>>);

impl Turns {
    pub(crate) fn began(&self, thread: &str, pid: u32) {
        self.0.lock().unwrap().push((thread.to_owned(), pid));
    }

    pub(crate) fn ended(&self, thread: &str) {
        let mut active = self.0.lock().unwrap();
        active.retain(|(id, _)| id != thread);
    }

    pub(crate) fn halt(&self, thread: &str) {
        let active = self.0.lock().unwrap();
        for (_, pid) in active.iter().filter(|(id, _)| id == thread) {
            // The owning task reaps this child; the kernel releases its writer lock at death.
            unsafe { libc::kill(*pid as c_int, libc::SIGKILL) };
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
    {
        let mut store = state.lock().unwrap();
        match store.has_thread(&target) {
            Ok(false) => return missing(),
            Err(_) => return server_error(),
            Ok(true) => match store.has_direct_thread(&target) {
                Ok(true) => {}
                Ok(false) => {
                    return fail(
                        StatusCode::CONFLICT,
                        "groups_unsupported",
                        "Rust serve cannot stop a group conversation.",
                    );
                }
                Err(_) => return server_error(),
            },
        }
        if let Err(error) = store.stop_direct(&target, withdraw) {
            eprintln!("prompt stop failed for {target}: {error}");
            return server_error();
        }
    }
    turns.halt(&target);
    settle_journal(settle).await;
    response(
        StatusCode::OK,
        "application/json",
        full("{\"stopped\":true}\n"),
    )
}

// A killed worker releases its writer lock within milliseconds; the stop waits so the journal
// is back at the durable transcript before a new turn can publish a receipt.
async fn settle_journal(_settle: Option<&Path>) {
    #[cfg(unix)]
    if let Some(data) = _settle {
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
