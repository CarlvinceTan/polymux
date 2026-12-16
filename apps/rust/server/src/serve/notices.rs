use super::{Http, Result, body};
use crate::{Body, fail, full, response};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode, header};
use polymux_store::{DeviceError, NoticeError, PushDevice, PushResult, PushState};
use serde::Serialize;
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

/// Go's `sendNotices` wait between passes.
const PERIOD: Duration = Duration::from_secs(2);
/// Go bounds one pass so a busy queue cannot starve the rest of the server.
const BATCH: usize = 32;

/// One notification route the server answers.
pub(crate) enum Route {
    Feed,
    Device,
}

pub(crate) fn parse(path: &str) -> Option<Route> {
    match path {
        "/notifications" => Some(Route::Feed),
        "/notifications/device" => Some(Route::Device),
        _ => None,
    }
}

pub(crate) async fn reply(
    http: &Http,
    device: String,
    route: Route,
    request: Request<Incoming>,
) -> Response<Body> {
    match route {
        Route::Feed => match *request.method() {
            Method::GET | Method::HEAD => feed(http, request),
            _ => mismatch("GET, HEAD"),
        },
        Route::Device => match *request.method() {
            Method::PUT => register(http, device, request).await,
            _ => mismatch("PUT"),
        },
    }
}

fn feed(http: &Http, request: Request<Incoming>) -> Response<Body> {
    let query = request.uri().query().unwrap_or_default();
    let after = form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "after")
        .map(|(_, value)| value);
    let invalid = || {
        fail(
            StatusCode::BAD_REQUEST,
            "cursor",
            "Use a nonnegative notification cursor.",
        )
    };
    let Some(after) = after.filter(|value| !value.is_empty()) else {
        // Without a cursor the page reports the newest sequence and no entries.
        return page(http, None);
    };
    match after.parse::<i64>() {
        Ok(value) if value >= 0 => page(http, Some(value)),
        _ => invalid(),
    }
}

fn page(http: &Http, after: Option<i64>) -> Response<Body> {
    match http.state.lock().unwrap().notices(after) {
        Ok(page) => match polymux_settings::to_json(&page) {
            Some(json) => response(
                StatusCode::OK,
                "application/json",
                full(format!("{json}\n")),
            ),
            None => server_error(),
        },
        Err(NoticeError::Json | NoticeError::Db(_)) => server_error(),
    }
}

#[derive(Serialize)]
struct Registered {
    available: bool,
    registered: bool,
}

async fn register(http: &Http, device: String, request: Request<Incoming>) -> Response<Body> {
    let native = request
        .headers()
        .get(header::ORIGIN)
        .is_none_or(|value| value.as_bytes().is_empty())
        && request
            .headers()
            .get("sec-fetch-site")
            .is_none_or(|value| value.as_bytes().is_empty());
    if !native {
        return fail(StatusCode::FORBIDDEN, "origin", "Use the native client.");
    }
    let installation = match body::object::<PushDevice>(request).await {
        Ok(installation) => installation,
        Err(reply) => return reply,
    };
    // Without an Apple signing key no installation can be enabled.
    let available = http.push.is_some();
    let installation = PushDevice {
        enabled: installation.enabled && available,
        ..installation
    };
    let stored = {
        let mut store = http.state.lock().unwrap();
        match store.register_push(&installation) {
            Ok(()) => store
                .bind_push(&installation.id, &device)
                .map_err(DeviceError::Db),
            Err(error) => Err(error),
        }
    };
    match stored {
        Ok(()) => response(
            StatusCode::OK,
            "application/json",
            full(format!(
                "{}\n",
                polymux_settings::to_json(&Registered {
                    available,
                    registered: true
                })
                .expect("static shape")
            )),
        ),
        Err(DeviceError::Device) => fail(
            StatusCode::BAD_REQUEST,
            "device",
            "Invalid push registration.",
        ),
        Err(DeviceError::Db(_)) => server_error(),
    }
}

fn mismatch(allow: &'static str) -> Response<Body> {
    let mut reply = response(
        StatusCode::METHOD_NOT_ALLOWED,
        "text/plain; charset=utf-8",
        full("Method Not Allowed\n"),
    );
    reply
        .headers_mut()
        .insert(header::ALLOW, header::HeaderValue::from_static(allow));
    reply
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}

/// Claims queued notifications and sends each one, as Go's `sendNotices` does.
pub(crate) async fn deliver(http: Arc<Http>, mut stop: watch::Receiver<bool>) -> Result<()> {
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + PERIOD, PERIOD);
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        pass(&http).await;
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return Ok(()),
            _ = tick.tick() => {}
        }
    }
}

/// One pass, holding admission so a drain waits for its delivery.
async fn pass(http: &Arc<Http>) {
    let permit = match http.maintenance.as_ref() {
        Some(maintenance) => maintenance.admit(),
        None => None,
    };
    if http.maintenance.is_some() && permit.is_none() {
        return;
    }
    let Some(sender) = http.push.clone() else {
        return;
    };
    for _ in 0..BATCH {
        let item = http.state.lock().unwrap().claim_push();
        let item = match item {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(error) => {
                eprintln!("claim push notification: {error}");
                break;
            }
        };
        // A revoked device, possibly revoked by another process, gets no more previews.
        if !paired(http, &item.pairing) {
            let mut store = http.state.lock().unwrap();
            let rejected = PushResult {
                state: PushState::Rejected,
                after: None,
            };
            if let Err(error) = store
                .finish_push(&item, &rejected)
                .and_then(|()| store.revoke_push(&item.pairing))
            {
                eprintln!("cancel revoked push notification: {error}");
            }
            continue;
        }
        let result = sender.send(&item, None).await;
        if let Err(error) = http.state.lock().unwrap().finish_push(&item, &result) {
            eprintln!("save push notification outcome: {error}");
        }
    }
}

/// Go's `Broker.Paired`: another process may have revoked the registration.
fn paired(http: &Http, pairing: &str) -> bool {
    http.auth
        .devices(|devices| {
            Ok(devices
                .device(pairing)?
                .is_some_and(|device| !device.revoked))
        })
        .unwrap_or(false)
}
