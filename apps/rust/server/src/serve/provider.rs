use super::settings::Settings;
use crate::{Body, fail, full, response};
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    Request, Response, StatusCode,
    body::{Frame, Incoming},
    header,
};
use polymux_providers::{Credentials, Keychain, Meta, SecretStore, options, with_levels};
use polymux_settings::to_json;
use std::sync::LazyLock;

// Recorded from the same pinned PiG catalogue as the provider parity corpus.
static CATALOGUE: LazyLock<Meta> = LazyLock::new(|| {
    Meta::load(include_str!("../../../providers/tests/meta.json"))
        .expect("invalid embedded provider catalogue")
});

pub(super) enum Read {
    Providers,
    Options,
}

impl Read {
    pub(super) fn parse(path: &str) -> Option<Self> {
        let mut segments = path.strip_prefix('/')?.split('/');
        let decoded = |segment| percent_encoding::percent_decode_str(segment);
        if !decoded(segments.next()?).eq(b"providers".iter().copied()) {
            return None;
        }
        match segments.next() {
            None => Some(Self::Providers),
            Some(segment)
                if decoded(segment).eq(b"options".iter().copied()) && segments.next().is_none() =>
            {
                Some(Self::Options)
            }
            _ => None,
        }
    }

    pub(super) async fn reply(
        self,
        settings: &Settings,
        request: &Request<Incoming>,
    ) -> Response<Body> {
        let headers = request.headers();
        if [
            header::ORIGIN,
            header::HeaderName::from_static("sec-fetch-site"),
        ]
        .into_iter()
        .any(|name| headers.get(name).is_some_and(|value| !value.is_empty()))
        {
            let mut denied = fail(
                StatusCode::FORBIDDEN,
                "native_only",
                "Use the Polymux app to manage settings and speech.",
            );
            if matches!(self, Self::Providers) {
                no_store(&mut denied);
            }
            return denied;
        }

        let body = match self {
            Self::Options => to_json(&options(&CATALOGUE)),
            Self::Providers => {
                let list = settings.store.providers();
                let keys = Keychain::new(settings.key_dir.clone());
                tokio::task::spawn_blocking(move || {
                    let mut list = with_levels(&CATALOGUE, &list);
                    let mut credentials = Credentials::new(Scoped(keys));
                    for provider in &mut list {
                        for connection in provider.connections.0.iter_mut().flatten() {
                            (connection.status, connection.key_hint) =
                                credentials.describe(&connection.id);
                        }
                    }
                    to_json(&list)
                })
                .await
                .ok()
                .flatten()
            }
        };
        let mut reply = match body {
            Some(mut body) => {
                body.push('\n');
                // Go's HTTP server only infers Content-Length up to its 2 KiB buffer.
                let body = if body.len() > 2048 {
                    StreamBody::new(async_stream::stream! {
                        yield Ok(Frame::data(body.into()));
                    })
                    .boxed_unsync()
                } else {
                    full(body)
                };
                response(StatusCode::OK, "application/json", body)
            }
            None => fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server",
                "The server could not complete this request.",
            ),
        };
        no_store(&mut reply);
        reply
    }
}

fn no_store(reply: &mut Response<Body>) {
    reply.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
}

// The normal credential store may migrate legacy Keychain items during a read.
struct Scoped(Keychain);

impl SecretStore for Scoped {
    fn get(&mut self, id: &str) -> Result<Vec<u8>, String> {
        self.0.get_scoped(id)
    }

    fn set(&mut self, _: &str, _: &[u8]) -> Result<(), String> {
        Err("provider credentials are read-only".into())
    }

    fn delete(&mut self, _: &str) -> Result<(), String> {
        Err("provider credentials are read-only".into())
    }
}
