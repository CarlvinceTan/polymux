use crate::{Body, full, response};
use http_body_util::{BodyExt, StreamBody};
use hyper::{Request, Response, StatusCode, body::Incoming, header};
use polymux_store::DeviceStore;
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{Instant, interval_at};

#[derive(Clone)]
pub(crate) struct Auth(Arc<Mutex<DeviceStore>>);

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
    pub(crate) fn open(db: &Path) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let db = db.canonicalize()?;
        let dir = db.parent().ok_or("missing fixture database directory")?;
        let path = dir.join("devices/pairing.db");
        if path.canonicalize()? != path {
            return Err("pairing database must be inside the fixture directory".into());
        }
        Ok(Self(Arc::new(Mutex::new(DeviceStore::open(&path)?))))
    }

    pub(crate) fn authenticate(&self, req: &Request<Incoming>) -> Result<String, Refused> {
        let token = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.as_bytes().strip_prefix(b"Bearer "))
            .ok_or(Refused::Unauthorized)?;
        let device = self
            .0
            .lock()
            .unwrap()
            .authenticate(token)
            .ok()
            .flatten()
            .ok_or(Refused::Unauthorized)?;
        if device.peer {
            return Err(Refused::Peer);
        }
        Ok(device.id)
    }

    pub(crate) fn guard_stream(self, reply: Response<Body>, device: String) -> Response<Body> {
        if reply
            .headers()
            .get(header::CONTENT_TYPE)
            .is_none_or(|v| v != "text/event-stream")
        {
            return reply;
        }
        let (parts, mut source) = reply.into_parts();
        let body = StreamBody::new(async_stream::stream! {
            let period = Duration::from_secs(2);
            let mut watch = interval_at(Instant::now() + period, period);
            loop {
                tokio::select! {
                    biased;
                    _ = watch.tick() => {
                        if !self.0.lock().unwrap().is_active(&device).unwrap_or(false) {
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
