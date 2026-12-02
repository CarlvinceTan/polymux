use crate::{Body, fail, full, response, serve::BUILD};
use http_body_util::{BodyExt, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::Mutex,
};
use tokio::sync::watch;

pub(crate) struct Maintenance {
    marker: PathBuf,
    id: Mutex<Option<Vec<u8>>>,
    sealed: watch::Sender<bool>,
    instance: String,
}

impl Maintenance {
    pub(crate) fn open(marker: PathBuf) -> io::Result<Self> {
        let id = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&marker)
        {
            Ok(file) => {
                if !file.metadata()?.is_file() {
                    return Err(io::Error::other("maintenance marker is not a regular file"));
                }
                let mut id = Vec::new();
                file.take(129).read_to_end(&mut id)?;
                if !(16..=128).contains(&id.len()) || std::str::from_utf8(&id).is_err() {
                    return Err(io::Error::other("invalid maintenance identity"));
                }
                Some(id)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        let mut nonce = [0; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| io::Error::other("maintenance instance randomness unavailable"))?;
        Ok(Self {
            marker,
            sealed: watch::Sender::new(id.is_some()),
            id: Mutex::new(id),
            instance: nonce.iter().map(|byte| format!("{byte:02x}")).collect(),
        })
    }

    pub(crate) fn sealed(&self) -> bool {
        *self.sealed.borrow()
    }

    pub(crate) async fn wait(&self) {
        let _ = self.sealed.subscribe().wait_for(|sealed| !*sealed).await;
    }

    pub(crate) fn status(&self, active: bool) -> Value {
        json!({
            "state": if self.sealed() { "ready" } else { "running" },
            "active": u8::from(active), "blocked": 0,
        })
    }

    pub(crate) async fn request(
        &self,
        request: Request<Incoming>,
        owner: bool,
        active: impl Fn() -> bool,
    ) -> Response<Body> {
        if !matches!(*request.method(), Method::GET | Method::HEAD | Method::POST) {
            let mut reply = response(
                StatusCode::METHOD_NOT_ALLOWED,
                "text/plain; charset=utf-8",
                full("Method Not Allowed\n"),
            );
            reply.headers_mut().insert(
                header::ALLOW,
                header::HeaderValue::from_static("GET, HEAD, POST"),
            );
            return reply;
        }
        let reply = if matches!(*request.method(), Method::GET | Method::HEAD) {
            self.report(active())
        } else if !owner {
            fail(
                StatusCode::FORBIDDEN,
                "owner_required",
                "Server updates require the owner credential.",
            )
        } else {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                #[serde(default)]
                id: String,
                #[serde(default)]
                action: String,
            }
            let input = Limited::new(request.into_body(), 1 << 20)
                .collect()
                .await
                .ok()
                .and_then(|body| serde_json::from_slice::<Input>(&body.to_bytes()).ok());
            match input {
                None => fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Invalid JSON request.",
                ),
                Some(input) if !(16..=128).contains(&input.id.len()) => fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Supply a bounded update identity.",
                ),
                Some(input) => self.activate(&input.id, &input.action, active),
            }
        };
        let mut reply = reply;
        reply.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        reply
    }

    fn activate(&self, id: &str, action: &str, active: impl Fn() -> bool) -> Response<Body> {
        let mut pending = self.id.lock().unwrap();
        if pending.is_none() && action == "cancel" {
            return self.report(active());
        }
        if pending.as_deref() != Some(id.as_bytes()) {
            return fail(
                StatusCode::CONFLICT,
                "update_changed",
                "The update owner or server process changed. No restart is safe.",
            );
        }
        match action {
            // Confirm an inherited seal without starting a drain. The Go CLI
            // automatically cancels a successful begin if its next call fails.
            "seal" | "confirm" => return self.report(active()),
            "begin" => {
                return fail(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unsupported",
                    "This candidate cannot begin a drain.",
                );
            }
            "cancel" => {}
            _ => {
                return fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Choose begin, seal, confirm, or cancel.",
                );
            }
        }
        let removed =
            File::open(self.marker.parent().expect("marker has a directory")).and_then(|dir| {
                fs::remove_file(&self.marker)?;
                dir.sync_all()
            });
        if removed.is_err() {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Could not remove the maintenance marker.",
            );
        }
        *pending = None;
        let active = active();
        self.sealed.send_replace(false);
        self.report(active)
    }

    fn report(&self, active: bool) -> Response<Body> {
        let mut value = self.status(active);
        value["buildSHA"] = json!(BUILD);
        value["instance"] = json!(self.instance);
        response(
            StatusCode::OK,
            "application/json",
            full(format!("{value}\n")),
        )
    }
}

pub(crate) fn updating() -> Response<Body> {
    let mut reply = fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "updating",
        "The server is updating. Try again shortly.",
    );
    reply
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("2"));
    reply
}
