mod board;
mod book;
mod contract;
mod preview;
mod scan;

use board::{Board, BoardResult, Boards};
use book::{Book, for_chat, os_error};
use contract::{Graph, Report, ToolCall, json};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{ALLOW, AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, LOCATION};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use percent_encoding::percent_decode;
use serde::{Serialize, de::DeserializeOwned};
use std::convert::Infallible;
use std::env;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use subtle::ConstantTimeEq;
use time::{OffsetDateTime, macros::format_description};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinSet;

const BODY_LIMIT: usize = 1 << 20;
type Reply = Response<BoxBody<Bytes, Infallible>>;

// Go sends a body of at most 2048 bytes with a Content-Length and streams a
// larger one chunked, so a lengthy board has no Content-Length either.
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

struct Service {
    book: Mutex<Book>,
    found: Arc<Mutex<Graph>>,
    boards: Mutex<Boards>,
    token: String,
}

#[tokio::main]
async fn main() {
    let data = env::var_os("POLYMUX_PLUGIN_DATA").unwrap_or_default();
    let data_path = |name: &str| {
        PathBuf::from(scan::clean_path(&format!(
            "{}{}{}",
            data.to_string_lossy(),
            if data.is_empty() { "" } else { "/" },
            name
        )))
    };
    let book = Book::open(data_path("reports.json")).unwrap_or_else(|error| {
        log("ERROR", "read reports", &[("error", &error)]);
        std::process::exit(1);
    });
    let service = Service {
        book: Mutex::new(book),
        found: Arc::default(),
        boards: Mutex::new(Boards(data_path("boards"))),
        token: env::var("POLYMUX_PLUGIN_TOKEN").unwrap_or_default(),
    };
    if let Err(error) = run(Arc::new(service)).await {
        log("ERROR", "polymux-canvas stopped", &[("error", &error)]);
        std::process::exit(1);
    }
}

pub(crate) fn log(level: &str, message: &str, attrs: &[(&str, &str)]) {
    let stamp = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let format = format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3][offset_hour sign:mandatory]:[offset_minute]"
    );
    let mut text = format!(
        "time={} level={level} msg={}",
        stamp.format(format).unwrap(),
        log_value(message)
    );
    for (key, value) in attrs {
        text.push_str(&format!(" {key}={}", log_value(value)));
    }
    eprintln!("{text}");
}

fn log_value(value: &str) -> String {
    if value.is_empty()
        || value.contains(|c: char| c.is_whitespace() || c.is_control() || "\"=\\".contains(c))
    {
        return serde_json::to_string(value).unwrap();
    }
    value.into()
}

async fn run(service: Arc<Service>) -> Result<(), String> {
    let port = env::var("POLYMUX_PLUGIN_PORT").unwrap_or_default();
    if port.is_empty() || service.token.is_empty() {
        return Err("not started by Polymux".into());
    }
    let mut interrupt = signal(SignalKind::interrupt()).map_err(os_error)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(os_error)?;
    let settings = PathBuf::from(env::var_os("POLYMUX_PLUGIN_SETTINGS").unwrap_or_default());
    let scan = tokio::spawn(scan::scan(settings, service.found.clone()));
    let listener = bind(&port).await?;
    let (shutdown, _) = watch::channel(false);
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            Some(_) = requests.join_next(), if !requests.is_empty() => {}
            incoming = listener.accept() => {
                let (stream, _) = incoming.map_err(os_error)?;
                let service = service.clone();
                let mut stop = shutdown.subscribe();
                requests.spawn(async move {
                    let mut http = http1::Builder::new();
                    http.timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(5))
                        .max_buf_size((1 << 20) + 4096).max_headers(1024);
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
    scan.abort();
    let _ = shutdown.send(true);
    while requests.join_next().await.is_some() {}
    Ok(())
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

impl Service {
    fn merged(&self) -> Graph {
        let mut found = self.found.lock().unwrap().clone();
        let reports = self.book.lock().unwrap().graph();
        found.revision = found.revision.wrapping_add(reports.revision);
        found.nodes.extend(reports.nodes);
        found.wires.extend(reports.wires);
        found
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
        let path = request.uri().path();
        if request.method() != Method::CONNECT {
            let clean = scan::clean_path(path);
            let clean = if path.ends_with('/') && clean != "/" {
                format!("{clean}/")
            } else {
                clean
            };
            if clean != path {
                return redirect(request.method(), &clean, request.uri().query());
            }
        }
        let route = percent_decode(path.trim_start_matches('/').as_bytes()).collect::<Vec<_>>();
        let allowed = match route.as_slice() {
            b"graph" | b"preview" | b"health" => "GET, HEAD",
            b"board" => "GET, HEAD, PUT",
            b"report" | b"tools/report_work" | b"tools/read_work"
                if !path[1..].contains("%2f") && !path[1..].contains("%2F") =>
            {
                "POST"
            }
            _ => return error(StatusCode::NOT_FOUND, "404 page not found"),
        };
        let method = request.method();
        if !allowed.split(", ").any(|name| name == method.as_str()) {
            let mut response = error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
            response
                .headers_mut()
                .insert(ALLOW, allowed.parse().unwrap());
            return response;
        }
        match route.as_slice() {
            b"health" => empty(StatusCode::OK),
            b"graph" => {
                let chat = String::from_utf8_lossy(&query(&request, b"chat")).into_owned();
                let graph = self.merged();
                json_reply(StatusCode::OK, &for_chat(graph, &chat))
            }
            b"board" => self.board(request).await,
            b"preview" => {
                let id = query(&request, b"id");
                let preview = self
                    .merged()
                    .nodes
                    .into_iter()
                    .find(|node| node.id.as_bytes() == id && !node.preview.is_empty())
                    .map(|node| node.preview);
                if let Some(path) = preview
                    && let Ok(Some(bytes)) =
                        tokio::task::spawn_blocking(move || preview::thumbnail(&path)).await
                {
                    let mut response = reply(StatusCode::OK, "image/jpeg", bytes);
                    response
                        .headers_mut()
                        .insert(CACHE_CONTROL, "private, max-age=300".parse().unwrap());
                    return response;
                }
                error(StatusCode::NOT_FOUND, "no preview")
            }
            b"report" => {
                let Ok(report) = read_json(request.into_body(), BODY_LIMIT, false).await else {
                    return error(StatusCode::BAD_REQUEST, "bad report");
                };
                match self.book.lock().unwrap().apply(report, "", "") {
                    Ok(()) => json_reply(StatusCode::OK, &serde_json::json!({})),
                    Err(message) => error(StatusCode::BAD_REQUEST, &message),
                }
            }
            b"tools/report_work" => {
                let Ok(call) = read_json::<ToolCall>(request.into_body(), BODY_LIMIT, false).await
                else {
                    return error(StatusCode::BAD_REQUEST, "bad call");
                };
                let Some(report) = call
                    .args
                    .0
                    .and_then(|args| serde_json::from_value::<Report>(args).ok())
                else {
                    return tool_answer("That report can't be read.");
                };
                let (nodes, wires) = (report.nodes.len(), report.wires.len());
                let answer = match self
                    .book
                    .lock()
                    .unwrap()
                    .apply(report, &call.agent, &call.chat)
                {
                    Ok(()) => format!("Reported {nodes} nodes and {wires} wires."),
                    Err(message) => message,
                };
                tool_answer(&answer)
            }
            b"tools/read_work" => {
                let mut lines = Vec::new();
                let mut size = 0;
                for node in self.merged().nodes {
                    let kind = if node.kind.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", node.kind)
                    };
                    let line = format!("{}: {}{kind}", node.id, node.title);
                    size += line.len() + 1;
                    if size > 48 << 10 {
                        lines.push("More nodes aren't listed.".into());
                        break;
                    }
                    lines.push(line);
                }
                if lines.is_empty() {
                    tool_answer("Nothing has been reported.")
                } else {
                    tool_answer(&lines.join("\n"))
                }
            }
            _ => unreachable!("known route"),
        }
    }

    async fn board(&self, request: Request<Incoming>) -> Reply {
        let chat = query(&request, b"chat");
        if chat.len() > 200 {
            return error(StatusCode::BAD_REQUEST, "Invalid board.");
        }
        let next = match *request.method() {
            Method::PUT => match read_json::<Board>(request.into_body(), 4 << 20, true).await {
                Ok(next) if next.valid() => Some(next),
                _ => return error(StatusCode::BAD_REQUEST, "Invalid board."),
            },
            Method::GET => None,
            _ => Some(Board::default()),
        };
        let mut response = match self.boards.lock().unwrap().edit(&chat, next) {
            BoardResult::Current(board) => json_reply(StatusCode::OK, &board),
            BoardResult::Conflict(board) => json_reply(StatusCode::CONFLICT, &board),
            BoardResult::OpenError => {
                error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open board.")
            }
            BoardResult::SaveError => {
                error(StatusCode::INTERNAL_SERVER_ERROR, "Could not save board.")
            }
        };
        response
            .headers_mut()
            .insert(CACHE_CONTROL, "no-store".parse().unwrap());
        response
    }
}

fn query(request: &Request<Incoming>, name: &[u8]) -> Vec<u8> {
    let decode = |piece: &str| {
        let mut percents = piece.bytes().enumerate().filter(|(_, byte)| *byte == b'%');
        if percents.any(|(i, _)| {
            !piece
                .as_bytes()
                .get(i + 1..i + 3)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
        }) {
            return None;
        }
        Some(percent_decode(piece.replace('+', " ").as_bytes()).collect::<Vec<u8>>())
    };
    for pair in request.uri().query().unwrap_or_default().split('&') {
        if pair.contains(';') {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if decode(key).is_some_and(|key| key == name)
            && let Some(value) = decode(value)
        {
            return value;
        }
    }
    Vec::new()
}

async fn read_json<T: DeserializeOwned>(
    mut body: Incoming,
    limit: usize,
    full: bool,
) -> Result<T, ()> {
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| ())?;
        let Ok(chunk) = frame.into_data() else {
            continue;
        };
        let remaining = limit - bytes.len();
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if !full
            && let Some(Ok(value)) = serde_json::Deserializer::from_slice(&bytes)
                .into_iter::<T>()
                .next()
        {
            return Ok(value);
        }
        if chunk.len() > remaining {
            return Err(());
        }
    }
    serde_json::from_slice(&bytes).map_err(|_| ())
}

fn empty(status: StatusCode) -> Reply {
    Response::builder()
        .status(status)
        .body(empty_body())
        .unwrap()
}

fn reply(status: StatusCode, content_type: &str, body: impl Into<Bytes>) -> Reply {
    let body = body.into();
    let mut response = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type);
    if body.len() <= BUFFER_BEFORE_CHUNKING {
        response = response.header(CONTENT_LENGTH, body.len());
        response.body(measured(body)).unwrap()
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
    reply(status, "application/json", format!("{}\n", json(value)))
}

fn tool_answer(text: &str) -> Reply {
    json_reply(
        StatusCode::OK,
        &std::collections::BTreeMap::from([("text", text)]),
    )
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
