use super::body::{self, Element, nul};
use super::provider::native_denial;
use crate::client::{ClientAnswer, ClientImage, Clients};
use crate::{Body, fail, read};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::HeaderValue;
use hyper::{Method, Request, Response, StatusCode};
use serde::Deserialize;
use std::convert::Infallible;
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

// contract.ClientResult, decoded off a device's answer and handed to the call
// waiting for it.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClientResult {
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    images: Option<Vec<Element<ClientImageJson>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClientImageJson {
    #[serde(default, deserialize_with = "nul")]
    data: String,
    #[serde(default, deserialize_with = "nul")]
    mime_type: String,
}

impl ClientResult {
    fn answer(self) -> ClientAnswer {
        ClientAnswer {
            output: self.output,
            error: self.error,
            images: self
                .images
                .unwrap_or_default()
                .into_iter()
                .map(|image| ClientImage {
                    data: image.0.data,
                    mime_type: image.0.mime_type,
                })
                .collect(),
        }
    }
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
    let result = match body::object_limited::<ClientResult>(request, 24 << 20).await {
        Ok(result) => result,
        Err(reply) => return reply,
    };
    if !clients.answer(device, request_id, result.answer()) {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "This request is no longer waiting.",
        );
    }
    read::json_reply(r#"{"accepted":true}"#.to_owned())
}

// stream mirrors Go's clientStream: only a reported device may attach, and a
// call the server relays arrives as Go's `event: request` frame while
// keepalives fill the gaps. The attach holds the device online for as long as
// the body lives.
fn stream(clients: &Clients, device: &str) -> Response<Body> {
    let Some((connected, mut calls)) = clients.attach(device) else {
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
            yield Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                b": ready\n\n",
            )));
            let mut heartbeat = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(15),
                Duration::from_secs(15),
            );
            loop {
                tokio::select! {
                    call = calls.recv() => {
                        let Some(call) = call else { break };
                        let Ok(data) = serde_json::to_string(&call) else { break };
                        yield Ok(Frame::data(Bytes::from(format!(
                            "event: request\ndata: {data}\n\n"
                        ))));
                    }
                    _ = heartbeat.tick() => {
                        yield Ok(Frame::data(Bytes::from_static(b": keepalive\n\n")));
                    }
                }
            }
        })
        .boxed_unsync(),
    );
    let headers = reply.headers_mut();
    headers.insert("cache-control", HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    reply
}
