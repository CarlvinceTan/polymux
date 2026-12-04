use super::body::{self, Element, nul};
use super::provider::native_denial;
use crate::client::Clients;
use crate::{Body, fail, read};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::HeaderValue;
use hyper::{Method, Request, Response, StatusCode};
use serde::Deserialize;
use std::time::Duration;

// The device-call routes. Go answers a screenshot-sized result on the call's
// own id and lets a reported device listen for calls on the stream.
pub(crate) enum Target {
    Answer(String),
    Stream,
}

pub(crate) fn parse(method: &Method, path: &str) -> Option<Target> {
    let parts: Vec<_> = path.split('/').collect();
    match parts.as_slice() {
        ["", "client", "requests"] if *method == Method::GET => Some(Target::Stream),
        ["", "client", "requests", id] if *method == Method::POST && !id.is_empty() => {
            Some(Target::Answer(
                percent_encoding::percent_decode_str(id)
                    .decode_utf8()
                    .map(|id| id.into_owned())
                    .unwrap_or_else(|_| (*id).to_owned()),
            ))
        }
        _ => None,
    }
}

// contract.ClientResult. The values feed the waiting call once device-tool
// dispatch lands; today only the decoded shape answers.
#[allow(dead_code)]
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClientResult {
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    images: Option<Vec<Element<ClientImage>>>,
}

#[allow(dead_code)]
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClientImage {
    #[serde(default, deserialize_with = "nul")]
    data: String,
    #[serde(default, deserialize_with = "nul")]
    mime_type: String,
}

pub(crate) async fn reply(
    clients: &Clients,
    device: &str,
    target: Target,
    request: Request<Incoming>,
) -> Response<Body> {
    match target {
        Target::Stream => stream(clients, device),
        Target::Answer(request_id) => answer(clients, device, &request_id, request).await,
    }
}

// A screenshot answer is far larger than a sensor reading, so Go reads up to
// 24 MiB before the hub looks the call up.
async fn answer(
    clients: &Clients,
    device: &str,
    request_id: &str,
    request: Request<Incoming>,
) -> Response<Body> {
    if let Some(denial) = native_denial(&request) {
        return denial;
    }
    if let Err(reply) = body::object_limited::<ClientResult>(request, 24 << 20).await {
        return reply;
    }
    if !clients.answer(device, request_id) {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "This request is no longer waiting.",
        );
    }
    read::json_reply(r#"{"accepted":true}"#.to_owned())
}

// stream mirrors Go's clientStream: only a reported device may attach, and
// the live channel stays silent until device-tool dispatch queues calls, so
// the stream carries Go's ready comment and keepalives until either side
// ends it. The attach holds the device online for as long as the body lives.
fn stream(clients: &Clients, device: &str) -> Response<Body> {
    let Some(connected) = clients.attach(device) else {
        return fail(
            StatusCode::CONFLICT,
            "client",
            "Report this device before listening for requests.",
        );
    };
    let mut reply = crate::response(
        StatusCode::OK,
        "text/event-stream",
        StreamBody::new(async_stream::stream! {
            let _connected = connected;
            yield Ok::<_, std::convert::Infallible>(Frame::data(Bytes::from_static(
                b": ready\n\n",
            )));
            let mut heartbeat = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(15),
                Duration::from_secs(15),
            );
            loop {
                heartbeat.tick().await;
                yield Ok(Frame::data(Bytes::from_static(b": keepalive\n\n")));
            }
        })
        .boxed_unsync(),
    );
    let headers = reply.headers_mut();
    headers.insert("cache-control", HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    reply
}
