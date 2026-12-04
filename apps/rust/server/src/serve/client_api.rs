use super::body::{self, Element, nul};
use super::provider::native_denial;
use crate::client::Clients;
use crate::{Body, fail, read};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde::Deserialize;

// The device-call answer route. A screenshot answer is far larger than a
// sensor reading, so Go reads up to 24 MiB before the hub looks the call up.
pub(crate) fn parse(method: &Method, path: &str) -> Option<String> {
    let parts: Vec<_> = path.split('/').collect();
    match parts.as_slice() {
        ["", "client", "requests", id] if *method == Method::POST => Some(
            percent_encoding::percent_decode_str(id)
                .decode_utf8()
                .map(|id| id.into_owned())
                .unwrap_or_else(|_| (*id).to_owned()),
        ),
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
