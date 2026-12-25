//! The plugin's HTTP service: the gate, and each chat's rules.

use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{ALLOW, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, LOCATION};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use percent_encoding::percent_decode;
use serde::Serialize;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::book::Book;
use crate::gopath;
use crate::json::{self, J, is_key};
use crate::rules::{
    Call, Decision, EFFECT_ALLOW, EFFECT_ASK, EFFECT_DENY, KIND_COMMAND, KIND_READ, KIND_TOOL,
    KIND_WRITE, Rule, evaluate, remember,
};

const RULE_LIMIT: usize = 256;
const RULES_BODY_LIMIT: usize = 1 << 20;
// Go reads a gate call without a limit; this keeps one request from filling memory.
const GATE_BODY_LIMIT: usize = 64 << 20;

type Reply = Response<BoxBody<Bytes, Infallible>>;

// Go sends a body of at most 2048 bytes with a Content-Length and streams a larger one chunked.
const BUFFER_BEFORE_CHUNKING: usize = 2048;

struct Loose(Bytes);

impl Body for Loose {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let data = std::mem::take(&mut self.0);
        if data.is_empty() {
            Poll::Ready(None)
        } else {
            Poll::Ready(Some(Ok(Frame::data(data))))
        }
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::new()
    }
}

fn measured(data: impl Into<Bytes>) -> BoxBody<Bytes, Infallible> {
    Full::new(data.into())
        .map_err(|never| match never {})
        .boxed()
}

fn empty_body() -> BoxBody<Bytes, Infallible> {
    measured(Bytes::new())
}

fn empty(status: StatusCode) -> Reply {
    Response::builder()
        .status(status)
        .body(empty_body())
        .unwrap()
}

fn reply(status: StatusCode, content_type: &str, body: impl Into<Bytes>) -> Reply {
    let body = body.into();
    let response = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type);
    if body.len() <= BUFFER_BEFORE_CHUNKING {
        response
            .header(CONTENT_LENGTH, body.len())
            .body(measured(body))
            .unwrap()
    } else {
        response.body(Loose(body).boxed()).unwrap()
    }
}

fn error(status: StatusCode, text: &str) -> Reply {
    let mut response = reply(status, "text/plain; charset=utf-8", format!("{text}\n"));
    response
        .headers_mut()
        .insert("x-content-type-options", "nosniff".parse().unwrap());
    response
}

fn json_reply(status: StatusCode, value: &impl Serialize) -> Reply {
    reply(status, "application/json", json::encode(value))
}

fn redirect(method: &Method, path: &str, query: Option<&str>) -> Reply {
    let location = query.map_or_else(|| path.to_owned(), |query| format!("{path}?{query}"));
    let mut response = if matches!(*method, Method::GET | Method::HEAD) {
        let link = location
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&#34;")
            .replace('\'', "&#39;");
        let body = if method == Method::GET {
            format!("<a href=\"{link}\">Temporary Redirect</a>.\n\n")
        } else {
            String::new()
        };
        reply(
            StatusCode::TEMPORARY_REDIRECT,
            "text/html; charset=utf-8",
            body,
        )
    } else {
        empty(StatusCode::TEMPORARY_REDIRECT)
    };
    if let Ok(location) = location.parse() {
        response.headers_mut().insert(LOCATION, location);
    }
    response
}

/// What the app shows. Exposed means commands can still reach what path rules cover.
#[derive(Serialize)]
pub struct Listing {
    pub rules: Vec<Rule>,
    pub exposed: bool,
}

pub fn present(rules: Vec<Rule>) -> Listing {
    let paths = rules
        .iter()
        .any(|r| r.kind == KIND_READ || r.kind == KIND_WRITE);
    let probe = evaluate(
        &rules,
        &Call {
            tool: "bash".to_string(),
            args: Some(J::Obj(vec![(
                "command".to_string(),
                J::Str("cat file".to_string()),
            )])),
            ..Call::default()
        },
    );
    Listing {
        rules,
        exposed: paths && probe.allow,
    }
}

pub fn validate(rules: &[Rule]) -> Result<(), String> {
    if rules.len() > RULE_LIMIT {
        return Err("too many rules".to_string());
    }
    let mut seen = std::collections::HashSet::new();
    for rule in rules {
        if rule.id.is_empty() || rule.id.len() > 64 || seen.contains(&rule.id) {
            return Err("each rule needs its own id".to_string());
        }
        if ![EFFECT_ALLOW, EFFECT_ASK, EFFECT_DENY].contains(&rule.effect.as_str()) {
            return Err(format!(
                "unknown effect {}",
                crate::rules::go_quote(&rule.effect)
            ));
        }
        if ![KIND_READ, KIND_WRITE, KIND_COMMAND, KIND_TOOL].contains(&rule.kind.as_str()) {
            return Err(format!(
                "unknown kind {}",
                crate::rules::go_quote(&rule.kind)
            ));
        }
        if rule.kind == KIND_TOOL && rule.pattern.is_empty() {
            return Err("a tool rule needs a tool name".to_string());
        }
        if rule.pattern.len() > 1024 {
            return Err("that pattern is too long".to_string());
        }
        seen.insert(rule.id.clone());
    }
    Ok(())
}

pub struct Service {
    pub book: Book,
    /// This plugin's own folder, which no rule can open to a bot.
    pub home: String,
    pub token: String,
}

impl Service {
    pub fn new(book: Book, home: String, token: String) -> Service {
        Service { book, home, token }
    }

    /// Answers a gate call; an error means the rules couldn't be saved.
    pub fn decide(&self, call: &Call) -> Result<Decision, String> {
        let mut rules = vec![
            Rule {
                effect: EFFECT_DENY.to_string(),
                kind: KIND_READ.to_string(),
                pattern: self.home.clone(),
                ..Rule::default()
            },
            Rule {
                effect: EFFECT_DENY.to_string(),
                kind: KIND_WRITE.to_string(),
                pattern: self.home.clone(),
                ..Rule::default()
            },
        ];
        rules.extend(self.book.rules(&call.chat));
        if call.answer.is_empty() {
            return Ok(evaluate(&rules, call));
        }
        match call.answer.as_str() {
            "deny" => {
                return Ok(Decision {
                    reason: "The user declined this call. Don't try another way. Tell them what you were about to do.".to_string(),
                    ..Decision::default()
                });
            }
            "allow_once" | "allow_always" => {}
            _ => {
                return Ok(Decision {
                    reason: "This chat's permission rules couldn't read the answer, so the call was blocked.".to_string(),
                    ..Decision::default()
                });
            }
        }
        let decision = evaluate(&rules, call);
        if decision.ask.is_none() {
            return Ok(decision);
        }
        if call.answer == "allow_always" {
            let extra = remember(&rules, call);
            let mut existing = self.book.rules(&call.chat);
            if !extra.is_empty() && existing.len() + extra.len() <= RULE_LIMIT {
                existing.extend(extra);
                self.book.set(&call.chat, existing)?;
            }
        }
        Ok(Decision {
            allow: true,
            ..Decision::default()
        })
    }

    async fn handle(&self, request: Request<Incoming>) -> Reply {
        let given = request
            .headers()
            .get(AUTHORIZATION)
            .map_or(&[][..], |value| value.as_bytes());
        let given = given.strip_prefix(b"Bearer ").unwrap_or(given);
        let head = request.method() == Method::HEAD;
        let mut response = if bool::from(given.ct_eq(self.token.as_bytes())) {
            self.route(request).await
        } else {
            empty(StatusCode::UNAUTHORIZED)
        };
        if head {
            let empty = response.body().size_hint().exact() == Some(0);
            *response.body_mut() = empty_body();
            if empty {
                response.headers_mut().remove(CONTENT_LENGTH);
            }
        }
        response
    }

    async fn route(&self, request: Request<Incoming>) -> Reply {
        let path = request.uri().path().to_string();
        if request.method() != Method::CONNECT {
            let clean = gopath::clean(&path);
            let clean = if path.ends_with('/') && clean != "/" {
                format!("{clean}/")
            } else {
                clean
            };
            if clean != path {
                return redirect(request.method(), &clean, request.uri().query());
            }
        }
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let (allowed, chat) = match segments.as_slice() {
            ["health"] => ("GET, HEAD", None),
            ["gate"] => ("POST", None),
            ["chats", chat, "rules"] if !chat.is_empty() => {
                let decoded = percent_decode(chat.as_bytes()).collect::<Vec<u8>>();
                (
                    "GET, HEAD, PUT",
                    Some(String::from_utf8_lossy(&decoded).into_owned()),
                )
            }
            _ => return error(StatusCode::NOT_FOUND, "404 page not found"),
        };
        let method = request.method().clone();
        if !allowed.split(", ").any(|name| name == method.as_str()) {
            let mut response = error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
            response
                .headers_mut()
                .insert(ALLOW, allowed.parse().unwrap());
            return response;
        }
        match (segments[0], chat) {
            ("health", _) => empty(StatusCode::OK),
            ("gate", _) => self.gate(request).await,
            (_, Some(chat)) => {
                if method == Method::PUT {
                    self.save_rules(&chat, request).await
                } else {
                    json_reply(StatusCode::OK, &present(self.book.rules(&chat)))
                }
            }
            _ => unreachable!("known route"),
        }
    }

    async fn gate(&self, request: Request<Incoming>) -> Reply {
        let call = match read_first(request.into_body(), GATE_BODY_LIMIT).await {
            Some(value) => Call::from_json(&value),
            None => Err(()),
        };
        let Ok(call) = call else {
            return error(StatusCode::BAD_REQUEST, "bad call");
        };
        match self.decide(&call) {
            Ok(decision) => json_reply(StatusCode::OK, &decision),
            Err(_) => error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "rules could not be saved",
            ),
        }
    }

    async fn save_rules(&self, chat: &str, request: Request<Incoming>) -> Reply {
        let input = match read_first(request.into_body(), RULES_BODY_LIMIT).await {
            Some(value) => parse_rules(&value),
            None => Err(()),
        };
        let Ok(rules) = input else {
            return error(StatusCode::BAD_REQUEST, "bad rules");
        };
        if let Err(message) = validate(&rules) {
            return error(StatusCode::BAD_REQUEST, &message);
        }
        if self.book.set(chat, rules.clone()).is_err() {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "rules could not be saved",
            );
        }
        json_reply(StatusCode::OK, &present(rules))
    }
}

/// Reads `{"rules": [...]}` the way the Go struct decoder did.
fn parse_rules(value: &J) -> Result<Vec<Rule>, ()> {
    let mut rules = Vec::new();
    match value {
        J::Null => {}
        J::Obj(entries) => {
            for (key, value) in entries {
                if is_key(key, "rules") {
                    rules = Rule::list_from_json(value)?;
                }
            }
        }
        _ => return Err(()),
    }
    Ok(rules)
}

/// Reads the body up to `limit` bytes and gives its first JSON value, like Decoder.Decode.
async fn read_first(mut body: Incoming, limit: usize) -> Option<J> {
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.ok()?;
        let Ok(chunk) = frame.into_data() else {
            continue;
        };
        let room = limit - bytes.len();
        bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if chunk.len() > room {
            break;
        }
    }
    json::first_value(&bytes).ok()
}

fn os_error(error: std::io::Error) -> String {
    let text = error.to_string();
    let text = text
        .split_once(" (os error ")
        .map_or(text.as_str(), |(text, _)| text);
    text.chars().next().map_or(String::new(), |first| {
        format!(
            "{}{}",
            first.to_ascii_lowercase(),
            &text[first.len_utf8()..]
        )
    })
}

async fn bind(port: &str) -> Result<TcpListener, String> {
    let number: u16 = port.parse().map_err(|_| {
        if port.parse::<i64>().is_ok() {
            format!("listen tcp: address {port}: invalid port")
        } else if port.contains(':') {
            format!("listen tcp: address 127.0.0.1:{port}: too many colons in address")
        } else {
            format!("listen tcp: lookup tcp/{port}: unknown port")
        }
    })?;
    TcpListener::bind((Ipv4Addr::LOCALHOST, number))
        .await
        .map_err(|error| format!("listen tcp 127.0.0.1:{number}: bind: {}", os_error(error)))
}

/// Resolves on the first request to stop: SIGINT or SIGTERM, or on Windows Ctrl+C
/// or the console closing.
#[cfg(unix)]
fn stop_requests() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    })
}

#[cfg(windows)]
fn stop_requests() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::windows::{ctrl_c, ctrl_close};
    let mut interrupt = ctrl_c()?;
    let mut close = ctrl_close()?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = close.recv() => {}
        }
    })
}

/// Serves until Polymux sends SIGINT or SIGTERM, then lets open requests finish.
pub async fn run(service: Arc<Service>, port: &str) -> Result<(), String> {
    if port.is_empty() || service.token.is_empty() {
        return Err("not started by Polymux".into());
    }
    let stop = stop_requests().map_err(os_error)?;
    tokio::pin!(stop);
    let listener = bind(port).await?;
    let (shutdown, _) = watch::channel(false);
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            Some(_) = requests.join_next(), if !requests.is_empty() => {}
            incoming = listener.accept() => {
                let (stream, _) = incoming.map_err(os_error)?;
                let service = service.clone();
                let mut stop = shutdown.subscribe();
                requests.spawn(async move {
                    let mut http = http1::Builder::new();
                    http.timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(5))
                        .max_buf_size((1 << 20) + 4096)
                        .max_headers(1024);
                    let handle = service_fn(move |request| {
                        let service = service.clone();
                        async move { Ok::<_, Infallible>(service.handle(request).await) }
                    });
                    let connection = http.serve_connection(TokioIo::new(stream), handle);
                    tokio::pin!(connection);
                    tokio::select! {
                        _ = stop.changed() => {
                            connection.as_mut().graceful_shutdown();
                            let _ = connection.await;
                        }
                        _ = &mut connection => {}
                    }
                });
            }
        }
    }
    drop(listener);
    let _ = shutdown.send(true);
    while requests.join_next().await.is_some() {}
    Ok(())
}
