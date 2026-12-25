use crate::{Body, full, response};
use http_body_util::{BodyExt, Limited, StreamBody};
use hyper::{Request, Response, StatusCode, body::Incoming, header};
use polymux_store::{DeviceStore, Redemption};
#[cfg(unix)]
use serde::Deserialize;
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{Instant, interval_at},
};

#[derive(Clone)]
pub(crate) struct Auth {
    store: Arc<Mutex<DeviceStore>>,
    budget: Arc<Mutex<Option<(Instant, u8)>>>,
}

#[derive(Default)]
struct Pairing<const APP: bool = false> {
    code: Option<String>,
    token: Option<String>,
}

impl<'de, const APP: bool> serde::Deserialize<'de> for Pairing<APP> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields<const APP: bool>;
        impl<'de, const APP: bool> serde::de::Visitor<'de> for Fields<APP> {
            type Value = Pairing<APP>;

            fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                out.write_str("a pairing object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Pairing<APP>, M::Error> {
                let mut pair = Pairing::<APP>::default();
                while let Some(key) = map.next_key::<String>()? {
                    let field = if key.eq_ignore_ascii_case("code") {
                        &mut pair.code
                    } else if !APP && key.eq_ignore_ascii_case("token") {
                        &mut pair.token
                    } else if APP {
                        map.next_value::<serde::de::IgnoredAny>()?;
                        continue;
                    } else {
                        return Err(serde::de::Error::unknown_field(&key, &["code", "token"]));
                    };
                    // Go accepts repeated fields and ignores null for a string.
                    if let Some(value) = map.next_value::<Option<String>>()? {
                        *field = Some(value);
                    }
                }
                Ok(pair)
            }
        }
        d.deserialize_map(Fields::<APP>)
    }
}

/// What a channel client (`client:<kind>`) may reach: reading the chats its handles link to and their attachments,
/// uploading media, and its own channel routes. Agents, the vault, the network, plugins and every other route refuse it.
pub(crate) fn client_route(method: &hyper::Method, path: &str) -> bool {
    use hyper::Method;
    let reads = *method == Method::GET || *method == Method::HEAD;
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["", "threads", id, "messages" | "events" | "stream"] => reads && !id.is_empty(),
        ["", "threads", id, "activity", seq] => reads && !id.is_empty() && !seq.is_empty(),
        ["", "attachments", id, "content" | "thumbnail"] => reads && !id.is_empty(),
        ["", "attachments"] => *method == Method::POST,
        ["", "threads", "inbound" | "link" | "approve" | "bots" | "switch" | "new" | "stop"] => *method == Method::POST,
        _ => false,
    }
}

pub(crate) enum Refused {
    Unauthorized,
    Peer,
}

impl Refused {
    pub(crate) fn reply(self) -> Response<Body> {
        let (status, body) = match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "device unauthorized\n"),
            Self::Peer => (StatusCode::FORBIDDEN, "route unavailable to this device\n"),
        };
        response(status, "text/plain; charset=utf-8", full(body))
    }
}

impl Auth {
    #[cfg(unix)]
    pub(crate) fn invite(&self, origin: &str, role: &str, ticket: Option<&str>) -> Response<Body> {
        let token = self.store.lock().unwrap().issue_invite(role);
        let (status, body) = match token {
            Ok(token) => {
                let mut body = serde_json::json!({"url": origin, "token": token.as_str()});
                if let Some(ticket) = ticket {
                    body["ticket"] = serde_json::json!(ticket);
                }
                (StatusCode::OK, body)
            }
            Err(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "could not issue a pairing credential"}),
            ),
        };
        let mut reply = response(status, "application/json", full(format!("{body}\n")));
        reply.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        reply
    }

    #[cfg(unix)]
    pub(crate) fn issue_grant(
        &self,
        role: &str,
        client: &str,
        name: &str,
    ) -> Result<zeroize::Zeroizing<String>, Box<dyn std::error::Error + Send + Sync>> {
        self.store.lock().unwrap().issue_grant(role, client, name)
    }

    pub(crate) fn device_name(&self, id: &str) -> Option<String> {
        self.store.lock().unwrap().device_name(id).ok().flatten()
    }

    // devices runs one pairing-store edit under the same lock the
    // authenticator holds, mirroring Go's Broker wrappers.
    pub(crate) fn devices<T>(
        &self,
        run: impl FnOnce(&mut DeviceStore) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
    ) -> Result<T, Box<dyn std::error::Error + Send + Sync>> {
        run(&mut self.store.lock().unwrap())
    }

    pub(crate) fn open(
        db: &Path,
        provision: bool,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let db = db.canonicalize()?;
        let dir = db.parent().ok_or("missing fixture database directory")?;
        let devices = dir.join("devices");
        let store = match provision {
            #[cfg(unix)]
            true => {
                // A fixture runs no device listener, so it keeps loopback identity.
                let host = super::serve::device_host(None);
                DeviceStore::provision(&devices, || crate::tls::issue(&host))?
            }
            _ => {
                let path = devices.join("pairing.db");
                if path.canonicalize()? != path {
                    return Err("pairing database must be inside the fixture directory".into());
                }
                DeviceStore::open(&path)?
            }
        };
        Ok(Self::with_store(store))
    }

    pub(crate) fn with_store(store: DeviceStore) -> Self {
        Self {
            store: Arc::new(Mutex::new(store)),
            budget: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn tls(
        &self,
    ) -> Result<tokio_rustls::TlsAcceptor, Box<dyn std::error::Error + Send + Sync>> {
        let (ca, key) = self.store.lock().unwrap().identity()?;
        crate::tls::open(&ca, &key)
    }

    /// The device a request comes from, and the kind when it is a restricted channel client.
    pub(crate) fn authenticate(&self, req: &Request<Incoming>) -> Result<(String, Option<String>), Refused> {
        let token = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.as_bytes().strip_prefix(b"Bearer "))
            .ok_or(Refused::Unauthorized)?;
        let device = self
            .store
            .lock()
            .unwrap()
            .authenticate(token)
            .ok()
            .flatten()
            .ok_or(Refused::Unauthorized)?;
        let peer_route = req.uri().path().starts_with("/network/peer/");
        if device.peer != peer_route {
            return Err(Refused::Peer);
        }
        if device.client.is_some() && !client_route(req.method(), req.uri().path()) {
            return Err(Refused::Peer);
        }
        Ok((device.id, device.client))
    }

    /// A fresh token for a channel plugin's restricted client, replacing its earlier one.
    pub(crate) fn issue_client(&self, kind: &str) -> Option<zeroize::Zeroizing<String>> {
        self.store.lock().unwrap().issue_client(kind).ok()
    }

    pub(crate) fn remove_client(&self, kind: &str) {
        let _ = self.store.lock().unwrap().remove_client(kind);
    }

    fn allow_pair(&self) -> bool {
        // All fixture connections are loopback and share Go's device-route budget.
        let mut budget = self.budget.lock().unwrap();
        let now = Instant::now();
        let (start, count) = budget.get_or_insert((now, 0));
        if now.duration_since(*start) >= Duration::from_secs(60) {
            (*start, *count) = (now, 0);
        }
        if *count >= 20 {
            return false;
        }
        *count += 1;
        true
    }

    pub(crate) async fn pair(&self, req: Request<Incoming>) -> Response<Body> {
        let reject = || {
            response(
                StatusCode::FORBIDDEN,
                "application/octet-stream",
                full(vec![0u8; 64]),
            )
        };
        let mut reply = if req
            .headers()
            .get(header::ORIGIN)
            .is_some_and(|v| !v.is_empty())
            || req
                .headers()
                .get("x-polymux-client")
                .is_none_or(|v| v != "polymux-kit")
            || !self.allow_pair()
        {
            reject()
        } else if let Ok(body) = Limited::new(req.into_body(), 4096).collect().await
            && let Ok(input) = serde_json::from_slice::<Option<Pairing>>(&body.to_bytes())
        {
            let input = input.unwrap_or_default();
            match self.store.lock().unwrap().redeem(
                input.code.as_deref().unwrap_or_default(),
                input.token.as_deref().unwrap_or_default(),
            ) {
                Ok(Redemption::Accepted) => Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(full(""))
                    .unwrap(),
                result => {
                    let (status, code) = match result {
                        Ok(Redemption::Used) => (StatusCode::CONFLICT, "pair_used"),
                        Ok(Redemption::Expired) => (StatusCode::GONE, "pair_expired"),
                        _ => (StatusCode::INTERNAL_SERVER_ERROR, "pair_failed"),
                    };
                    response(
                        status,
                        "application/json",
                        full(format!(
                            "{{\"code\":\"{code}\",\"message\":\"Create a new pairing link in Connections.\"}}\n"
                        )),
                    )
                }
            }
        } else {
            reject()
        };
        reply.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        reply
    }

    #[cfg(unix)]
    pub(crate) async fn redeem_app(&self, req: Request<Incoming>) -> Response<Body> {
        let reject = || {
            let mut reply = response(
                StatusCode::FORBIDDEN,
                "application/octet-stream",
                full(vec![0u8; 64]),
            );
            reply.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            reply
        };
        if !self.allow_pair()
            || req
                .headers()
                .get(header::ORIGIN)
                .is_some_and(|value| !value.is_empty())
        {
            return reject();
        }
        let path = percent_encoding::percent_decode_str(req.uri().path()).decode_utf8_lossy();
        if path != "/redeem" || req.method() != hyper::Method::POST {
            return crate::serve::not_found();
        }
        let Ok(body) = Limited::new(req.into_body(), 4096).collect().await else {
            return reject();
        };
        let body = body.to_bytes();
        let Ok(value) =
            Option::<Pairing<true>>::deserialize(&mut serde_json::Deserializer::from_slice(&body))
        else {
            return reject();
        };
        let input = value.unwrap_or_default();
        let Ok(Some(enrollment)) = self
            .store
            .lock()
            .unwrap()
            .enroll_app("route:device", input.code.as_deref().unwrap_or_default())
        else {
            return reject();
        };
        let mut reply = response(
            StatusCode::OK,
            "application/json",
            full(format!("{}\n", serde_json::json!(enrollment))),
        );
        reply.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        reply
    }

    pub(crate) fn guard_stream(
        self,
        reply: Response<Body>,
        device: String,
        shutdown: Option<watch::Receiver<bool>>,
    ) -> Response<Body> {
        if reply
            .headers()
            .get(header::CONTENT_TYPE)
            .is_none_or(|v| v != "text/event-stream")
        {
            return reply;
        }
        let (parts, mut source) = reply.into_parts();
        let body = StreamBody::new(async_stream::stream! {
            let stopped = async move {
                if let Some(mut stop) = shutdown {
                    let _ = stop.wait_for(|stopped| *stopped).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::pin!(stopped);
            let period = Duration::from_secs(2);
            let mut watch = interval_at(Instant::now() + period, period);
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => break,
                    _ = watch.tick() => {
                        if !self.store.lock().unwrap().is_active(&device).unwrap_or(false) {
                            break;
                        }
                    }
                    frame = source.frame() => {
                        let Some(frame) = frame else { break };
                        yield frame;
                    }
                }
            }
        })
        .boxed_unsync();
        Response::from_parts(parts, body)
    }
}
