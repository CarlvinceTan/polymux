use super::body::{self, Element};
use crate::{Body, State, fail, read};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use polymux_store::{IngestError, TriggerEvent};
use serde::Deserialize;

// The adapter-facing event route. Go admits a request without browser
// fingerprints, decodes it, and lets the store answer; every store error
// apart from ErrTrigger is a plain 500.
pub(crate) fn parse(method: &Method, path: &str) -> Option<String> {
    let parts: Vec<_> = path.split('/').collect();
    match parts.as_slice() {
        ["", "triggers", id, "events"] if *method == Method::POST => Some(
            percent_encoding::percent_decode_str(id)
                .decode_utf8()
                .map(|id| id.into_owned())
                .unwrap_or_else(|_| (*id).to_owned()),
        ),
        _ => None,
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Event {
    #[serde(default)]
    id: Element<String>,
    #[serde(default)]
    source: Element<String>,
    #[serde(default)]
    text: Element<String>,
}

pub(crate) async fn reply(
    state: &State,
    id: String,
    request: Request<Incoming>,
) -> Response<Body> {
    let headers = request.headers();
    let fingerprint = |name: &str| {
        headers
            .get(name)
            .is_some_and(|value| !value.as_bytes().is_empty())
    };
    if fingerprint("origin") || fingerprint("sec-fetch-site") {
        return fail(
            StatusCode::FORBIDDEN,
            "origin",
            "Use a trusted adapter on the private tailnet.",
        );
    }
    let input = match body::object::<Event>(request).await {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let event = TriggerEvent {
        id: input.id.0,
        source: input.source.0,
        text: input.text.0,
    };
    match state.lock().unwrap().ingest(&id, &event) {
        Ok(job) => read::json_reply(serde_json::json!({ "jobID": job }).to_string()),
        Err(IngestError::Trigger) => fail(
            StatusCode::BAD_REQUEST,
            "trigger",
            "Check the enabled binding, source, stable event ID and bounded text.",
        ),
        Err(IngestError::Failed) => fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server",
            "The server could not complete this request.",
        ),
    }
}
