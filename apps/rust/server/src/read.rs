use crate::{Body, State, fail, full, response};
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Frame, Incoming},
    header,
};
use serde::de::{Deserialize, Deserializer, Error, MapAccess, Visitor};
use serde_json::value::RawValue;

// Mirrored from agentruntime.DefaultPrompt; TestRustServeAgentProfile compares the full value.
pub(crate) const DEFAULT_PROMPT: &str = include_str!("default_prompt.txt");

pub(crate) fn profile_id(path: &str) -> Option<&str> {
    let (agents, id) = path.strip_prefix('/')?.split_once('/')?;
    if id.is_empty()
        || id.contains('/')
        || !percent_encoding::percent_decode_str(agents).eq(b"agents".iter().copied())
    {
        return None;
    }
    Some(id)
}

pub(crate) fn profile(readers: &polymux_store::Readers, id: &str) -> Response<Body> {
    let missing = || fail(StatusCode::NOT_FOUND, "not_found", "Agent not found.");
    let Ok(id) = percent_encoding::percent_decode_str(id).decode_utf8() else {
        return missing();
    };
    let mut profile = match readers.get().profile(&id) {
        Ok(Some(profile)) => profile,
        Ok(None) => return missing(),
        Err(_) => return server_error(),
    };
    if profile.prompt.is_empty() {
        profile.prompt = DEFAULT_PROMPT.trim_end_matches('\n').to_owned();
    }
    let Some(json) = polymux_settings::to_json(&profile) else {
        return server_error();
    };
    json_reply(json)
}

pub(crate) fn json_reply(json: String) -> Response<Body> {
    json_status(StatusCode::OK, json)
}

pub(crate) fn json_status(status: StatusCode, json: String) -> Response<Body> {
    let text = format!("{json}\n");
    // net/http only supplies a length for replies that fit its 2 KiB buffer.
    let body = if text.len() <= 2048 {
        full(text)
    } else {
        StreamBody::new(async_stream::stream! {
            yield Ok(Frame::data(text.into()));
        })
        .boxed_unsync()
    };
    response(status, "application/json", body)
}

pub(crate) async fn acknowledge(state: State, id: &str, req: Request<Incoming>) -> Response<Body> {
    if req.method() != Method::POST {
        let mut reply = response(
            StatusCode::METHOD_NOT_ALLOWED,
            "text/plain; charset=utf-8",
            full("Method Not Allowed\n"),
        );
        reply
            .headers_mut()
            .insert(header::ALLOW, header::HeaderValue::from_static("POST"));
        return reply;
    }
    match state.lock().unwrap().thread(id) {
        Ok(Some(_)) => {}
        Ok(None) => {
            return fail(
                StatusCode::NOT_FOUND,
                "not_found",
                "Conversation not found.",
            );
        }
        Err(_) => return server_error(),
    }
    let mut incoming = req.into_body();
    let mut body = Vec::new();
    let mut truncated = false;
    const LIMIT: usize = 1 << 20;
    while let Some(frame) = incoming.frame().await {
        let Ok(frame) = frame else {
            return invalid("Invalid JSON request.");
        };
        if let Ok(data) = frame.into_data() {
            let count = data.len().min(LIMIT - body.len());
            body.extend_from_slice(&data[..count]);
            if count < data.len() {
                truncated = true;
                break;
            }
        }
    }
    let mut decoder = serde_json::Deserializer::from_slice(&body);
    let Ok(read) = Option::<Read>::deserialize(&mut decoder) else {
        return invalid("Invalid JSON request.");
    };
    if truncated || decoder.end().is_err() {
        return invalid("Expected one JSON object.");
    }
    let seq = read.map_or(0, |read| read.0);
    if seq < 0 {
        return fail(StatusCode::BAD_REQUEST, "cursor", "Invalid read cursor.");
    }
    let store = state.lock().unwrap();
    if store.read_through(id, seq).is_err() {
        return server_error();
    }
    match store
        .thread(id)
        .ok()
        .flatten()
        .and_then(|thread| polymux_settings::to_json(&thread))
    {
        Some(json) => response(
            StatusCode::OK,
            "application/json",
            full(format!("{json}\n")),
        ),
        None => server_error(),
    }
}

struct Read(i64);

impl<'de> Deserialize<'de> for Read {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = Read;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a read acknowledgement object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Read, M::Error> {
                let mut seq = 0;
                while let Some(key) = map.next_key::<String>()? {
                    let known = key.eq_ignore_ascii_case("seq")
                        || key
                            .strip_prefix('ſ')
                            .is_some_and(|s| s.eq_ignore_ascii_case("eq"));
                    if !known {
                        return Err(M::Error::unknown_field(&key, &["seq"]));
                    }
                    if let Some(value) = map.next_value::<Option<&RawValue>>()? {
                        seq = value.get().parse::<i64>().map_err(M::Error::custom)?;
                    }
                }
                Ok(Read(seq))
            }
        }
        decoder.deserialize_map(Fields)
    }
}

fn invalid(message: &str) -> Response<Body> {
    fail(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}
