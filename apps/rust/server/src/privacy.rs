use crate::{Body, fail, full, response};
use hyper::{Method, Request, Response, StatusCode, body::Incoming};
use serde::{Deserialize, Serialize};

/// The macOS permissions this server, and the bots it runs, have.
#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    full_disk_access: bool,
    screen_recording: bool,
    accessibility: bool,
}

impl Status {
    #[cfg(target_os = "macos")]
    pub(crate) fn full_disk_access(self) -> bool {
        self.full_disk_access
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn screen_recording(self) -> bool {
        self.screen_recording
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn accessibility(self) -> bool {
        self.accessibility
    }
}

pub(crate) fn parse(path: &str) -> Option<&'static str> {
    (path == "/privacy").then_some("GET, HEAD")
}

pub(crate) async fn reply(request: Request<Incoming>) -> Response<Body> {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return mismatch("GET, HEAD");
    }
    match probe().await {
        Some(status) => match polymux_settings::to_json(&status) {
            Some(json) => response(
                StatusCode::OK,
                "application/json",
                full(format!("{json}\n")),
            ),
            None => server_error(),
        },
        None => server_error(),
    }
}

/// Asks a fresh `privacy` child, which shares this server's permissions but not its cached
/// answers: macOS keeps a process's first Screen Recording answer until it restarts.
async fn probe() -> Option<Status> {
    let child = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new(std::env::current_exe().ok()?)
            .arg("privacy")
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !child.status.success() {
        return None;
    }
    serde_json::from_slice(&child.stdout).ok()
}

/// Reads this process's own permissions.
pub(crate) fn check() -> Status {
    Status {
        full_disk_access: full_disk_access(),
        screen_recording: screen_recording(),
        accessibility: accessibility(),
    }
}

/// Prints the status the way the Go binary's `privacy` subcommand does.
pub(crate) fn print() {
    match polymux_settings::to_json(&check()) {
        Some(json) => println!("{json}"),
        None => std::process::exit(1),
    }
}

// Full Disk Access holds when the TCC database, which only it can read, opens.
#[cfg(target_os = "macos")]
fn full_disk_access() -> bool {
    std::env::var("HOME").is_ok_and(|home| {
        std::fs::File::open(format!(
            "{home}/Library/Application Support/com.apple.TCC/TCC.db"
        ))
        .is_ok()
    })
}

#[cfg(not(target_os = "macos"))]
fn full_disk_access() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn screen_recording() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

#[cfg(not(target_os = "macos"))]
fn screen_recording() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn accessibility() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

#[cfg(not(target_os = "macos"))]
fn accessibility() -> bool {
    false
}

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

#[cfg(target_os = "macos")]
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

fn mismatch(allow: &'static str) -> Response<Body> {
    let mut reply = response(
        StatusCode::METHOD_NOT_ALLOWED,
        "text/plain; charset=utf-8",
        full("Method Not Allowed\n"),
    );
    reply.headers_mut().insert(
        hyper::header::ALLOW,
        hyper::header::HeaderValue::from_static(allow),
    );
    reply
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}
