use crate::{Body, State, fail, full, response};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode, header};
use polymux_store::{DeviceError, NoticeError, PushDevice};
use serde::{Deserialize, Serialize};
use serde_json::de::Deserializer;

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
    state: &State,
    device: String,
    route: Route,
    request: Request<Incoming>,
) -> Response<Body> {
    match route {
        Route::Feed => match *request.method() {
            Method::GET | Method::HEAD => feed(state, request),
            _ => mismatch("GET, HEAD"),
        },
        Route::Device => match *request.method() {
            Method::PUT => register(state, device, request).await,
            _ => mismatch("PUT"),
        },
    }
}

fn feed(state: &State, request: Request<Incoming>) -> Response<Body> {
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
        return page(state, None);
    };
    match after.parse::<i64>() {
        Ok(value) if value >= 0 => page(state, Some(value)),
        _ => invalid(),
    }
}

fn page(state: &State, after: Option<i64>) -> Response<Body> {
    match state.lock().unwrap().notices(after) {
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

async fn register(state: &State, device: String, request: Request<Incoming>) -> Response<Body> {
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
    let Ok(body) = Limited::new(request.into_body(), 1 << 20).collect().await else {
        return invalid();
    };
    let body = body.to_bytes();
    let mut decoder = Deserializer::from_slice(&body);
    let Ok(Some(installation)) = Option::<PushDevice>::deserialize(&mut decoder) else {
        return invalid();
    };
    if decoder.end().is_err() {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Expected one JSON object.",
        );
    }
    // Apple push delivery is not ported yet, so no installation can be enabled.
    let available = false;
    let installation = PushDevice {
        enabled: installation.enabled && available,
        ..installation
    };
    let stored = {
        let mut store = state.lock().unwrap();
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

fn invalid() -> Response<Body> {
    fail(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "Invalid JSON request.",
    )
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
