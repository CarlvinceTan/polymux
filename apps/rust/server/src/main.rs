/// A server log line on stderr, stamped as Go's slog text handler stamps it.
macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("{}", $crate::stamped(&format!($($arg)*)))
    };
}

mod acp;
mod admit;
mod approval;
mod auth;
mod cli;
mod client;
mod drain;
mod embed;
mod generate;
#[cfg(target_os = "macos")]
mod host;
#[cfg(windows)]
#[path = "host_windows.rs"]
mod host;
mod indexer;
mod lan;
mod maintenance;
mod media;
mod model;
mod octet;
mod pig;
mod plain;
mod privacy;
mod proxy;
mod push;
mod read;
mod sandbox;
mod serve;
mod sshagent;
mod stop;
mod sweep;
mod sys;
mod tls;
mod tunnel;
mod video;

use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Frame, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use polymux_store::{Attachment, MessageEvent, Readers, Store};
use serde::Deserialize;
use std::{
    convert::Infallible,
    env,
    error::Error,
    io::{self, BufRead},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    time::{Instant, interval_at},
};

type Body = UnsyncBoxBody<Bytes, Infallible>;
type State = Arc<Mutex<Store>>;
const PAGE: i64 = 500;
/// Read-only connections for plain reads.
const READERS: usize = 4;
const HEARTBEAT: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("polymux: {error}");
        std::process::exit(1);
    }
}

/// Go's slog `time=` field: local time to the millisecond, then the line.
fn stamped(line: &str) -> String {
    let now = jiff::ZonedDateTime::now().strftime("%Y-%m-%dT%H:%M:%S%.3f%:z");
    format!("time={now} {line}")
}

#[cfg(test)]
#[test]
fn log_lines_carry_gos_timestamp() {
    let line = stamped("level=INFO msg=ready");
    let shape = regex::Regex::new(
        r"^time=\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}[+-]\d\d:\d\d level=INFO msg=ready$",
    )
    .unwrap();
    assert!(shape.is_match(&line), "{line}");
}

async fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    match command.as_deref().and_then(std::ffi::OsStr::to_str) {
        None | Some("help" | "--help") => {
            cli::help();
            return Ok(());
        }
        Some("app") => return cli::app::run(&args.collect::<Vec<_>>()).await,
        #[cfg(unix)]
        Some("permissions") => return cli::permissions::run(&args.collect::<Vec<_>>()),
        Some("pair") => return cli::pair::run(args).await,
        Some("move") => return cli::move_cmd::run(args).await,
        Some(name @ ("export" | "import")) => return cli::migrate::command(name, args),
        #[cfg(any(target_os = "macos", windows))]
        Some("host") => return host::run(args).await,
        Some("serve" | "server") => return serve::run(args).await,
        Some("drain") => return drain::run(args).await,
        // The sandboxed poster maker uploads run (`sandbox::thumbnail`).
        Some("media-thumbnail") => {
            let args: Vec<_> = args.collect();
            let [kind, input, output] = args.as_slice() else {
                return Err("usage: polymux media-thumbnail <image|video> <input> <output>".into());
            };
            let kind = kind.to_str().filter(|kind| matches!(*kind, "image" | "video")).ok_or("unknown media kind")?;
            return octet::output::make_thumbnail(input.as_ref(), output.as_ref(), kind)
                .map_err(|error| error.to_string().into());
        }
        Some("privacy") => {
            privacy::print();
            return Ok(());
        }
        Some("version") => {
            match args.next().map(|arg| arg.to_string_lossy().into_owned()).as_deref() {
                None => println!("{}", serve::BUILD),
                Some("--long") => println!("{} built {}", serve::BUILD, serve::BUILT),
                Some(_) => return Err("usage: polymux version [--long]".into()),
            }
            return Ok(());
        }
        // Go's `move` hands the copy to a `move-worker` process once the server has sealed
        // itself. Rust copies in-process (serve/mover.rs, covered by TestRustServeMover), so the
        // worker has no job; `handback-fixture` only mints a Go PiG transcript for Go-side tests.
        Some(name @ ("move-worker" | "handback-fixture")) => {
            return Err(format!(
                "{name} is not part of the Rust server: the move runs inside the server process"
            )
            .into());
        }
        Some("--fixture") => {}
        Some(other) => return Err(format!("unknown command {other:?}").into()),
    }
    let file = args.next().ok_or("expected disposable database")?;
    let thread = args
        .next()
        .and_then(|arg| arg.into_string().ok())
        .ok_or("expected fixture thread")?;
    let mode = args.next();
    let mode = mode
        .as_ref()
        .map(|arg| arg.to_str().ok_or("invalid fixture mode"))
        .transpose()?;
    let (runtime, admit, auth) = match mode {
        Some(mode @ ("--octet" | "--octet-http" | "--octet-http-auth" | "--octet-https-auth")) => (
            Some(octet::Runtime::new(Path::new(&file), args)?),
            mode != "--octet",
            if matches!(mode, "--octet-http-auth" | "--octet-https-auth") {
                Some(auth::Auth::open(
                    Path::new(&file),
                    mode == "--octet-https-auth",
                )?)
            } else {
                None
            },
        ),
        None => (None, false, None),
        _ => {
            return Err(
                "expected --octet, --octet-http, --octet-http-auth, or --octet-https-auth WORKER PROVIDER MODEL".into(),
            );
        }
    };
    let tls = if mode == Some("--octet-https-auth") {
        Some(auth.as_ref().expect("TLS fixture requires auth").tls()?)
    } else {
        None
    };
    let approval = runtime.as_ref().and_then(octet::Runtime::approval);
    if approval.is_some() && !admit {
        return Err("image fixture requires HTTP admission".into());
    }
    let mut store = Store::open(Path::new(&file)).map_err(|err| err.to_string())?;
    if runtime.is_some() {
        store.reset_presence(&thread)?;
    }
    store.recover()?;
    let readers = Arc::new(Readers::open(&sys::canonicalize(&file)?, READERS)?);
    let state = Arc::new(Mutex::new(store));
    let clients = Arc::new(client::Clients::default());
    let actor_clients = Arc::clone(&clients);
    let actor_auth = auth.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await?;

    // The injected dispatcher reports a claim, then waits for the test to
    // release its result so the same HTTP client can observe an open stream.
    let actor = Arc::clone(&state);
    let actor_thread = thread.clone();
    let startup = if admit {
        let mut runtime = runtime.expect("HTTP fixture has an Octet runtime");
        tokio::spawn(async move {
            loop {
                let job = match claim(actor.clone(), &actor_thread).await {
                    Ok(job) => job,
                    Err(error) => {
                        log!("Octet fixture claim failed: {error}");
                        break;
                    }
                };
                if let Err(error) = runtime
                    .execute(
                        actor.clone(),
                        &actor_thread,
                        &job,
                        &actor_clients,
                        actor_auth.as_ref(),
                    )
                    .await
                {
                    log!("Octet fixture turn failed: {error}");
                }
            }
        });
        serde_json::json!({"address": listener.local_addr()?.to_string()})
    } else {
        let (ready, claimed) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            match claim(actor.clone(), &actor_thread).await {
                Ok(job) => {
                    let _ = ready.send(Ok(job.clone()));
                    if let Some(mut runtime) = runtime {
                        if let Err(error) = runtime
                            .execute(
                                actor,
                                &actor_thread,
                                &job,
                                &actor_clients,
                                actor_auth.as_ref(),
                            )
                            .await
                        {
                            log!("Octet fixture turn failed: {error}");
                        }
                    } else {
                        tokio::task::spawn_blocking(move || {
                            if let Err(error) = dispatch(actor, actor_thread, job) {
                                log!("fixture dispatch: {error}");
                            }
                        });
                    }
                }
                Err(err) => {
                    let _ = ready.send(Err(err));
                }
            }
        });
        serde_json::json!({"address": listener.local_addr()?.to_string(), "job": claimed.await??})
    };
    println!("{startup}");
    let thread: Arc<str> = thread.into();
    loop {
        let (socket, _) = listener.accept().await?;
        let state = Arc::clone(&state);
        let readers = Arc::clone(&readers);
        let thread = Arc::clone(&thread);
        let auth = auth.clone();
        let clients = Arc::clone(&clients);
        let approval = approval.clone();
        let tls = tls.clone();
        let enroll = tls.is_some();
        tokio::spawn(async move {
            let service = service_fn(move |request: Request<Incoming>| {
                let state = Arc::clone(&state);
                let readers = Arc::clone(&readers);
                let thread = Arc::clone(&thread);
                let auth = auth.clone();
                let clients = Arc::clone(&clients);
                let approval = approval.clone();
                async move {
                    if enroll
                        && request.method() == Method::POST
                        && request.uri().path() == "/network/pair"
                    {
                        return Ok::<_, Infallible>(
                            auth.as_ref()
                                .expect("TLS fixture requires auth")
                                .pair(request)
                                .await,
                        );
                    }
                    let device = match &auth {
                        // The fixture has no channel routes, so a channel client reaches nothing here.
                        Some(auth) => match auth.authenticate(&request) {
                            Ok((device, None)) => Some(device),
                            Ok((_, Some(_))) => return Ok::<_, Infallible>(auth::Refused::Peer.reply()),
                            Err(refused) => return Ok::<_, Infallible>(refused.reply()),
                        },
                        None => None,
                    };
                    let reply = if request.uri().path() == "/client" && device.is_some() {
                        clients
                            .report(device.as_deref().expect("authenticated client"), request)
                            .await
                    } else if let Some((approval, id)) = approval
                        .as_ref()
                        .zip(approval::approval_id(&request, &thread))
                    {
                        approval.answer(state, &thread, &id, request).await
                    } else if admit && admit::matches(&request) {
                        admit::post(
                            state,
                            &thread,
                            request,
                            device.as_deref(),
                            &clients,
                            None,
                            false,
                            false,
                        )
                        .await
                    } else {
                        route(state, &readers, request).await
                    };
                    let reply = match (auth, device) {
                        (Some(auth), Some(device)) => auth.guard_stream(reply, device, None),
                        _ => reply,
                    };
                    Ok::<_, Infallible>(reply)
                }
            });
            let builder = http1::Builder::new();
            if let Some(tls) = tls {
                if let Ok(Ok(socket)) =
                    tokio::time::timeout(Duration::from_secs(5), tls.accept(socket)).await
                {
                    let _ = builder
                        .serve_connection(TokioIo::new(socket), service)
                        .await;
                }
            } else {
                let _ = builder
                    .serve_connection(TokioIo::new(socket), service)
                    .await;
            }
        });
    }
}

async fn claim(state: State, thread: &str) -> rusqlite::Result<String> {
    loop {
        let wake = {
            let store = state.lock().unwrap();
            let wake = store.job_queued(thread);
            match store.job(thread) {
                Err(rusqlite::Error::QueryReturnedNoRows) => wake,
                result => return result,
            }
        };
        wake.notified().await;
    }
}

fn dispatch(state: State, thread: String, job: String) -> Result<(), Box<dyn Error + Send + Sync>> {
    for line in io::stdin().lock().lines() {
        let line = line?;
        let suffix = match line.as_str() {
            "live" => "live",
            "offline" => "offline",
            _ => return Err("expected fixture command live or offline".into()),
        };
        let item = Attachment {
            id: format!("fixture:{job}:{suffix}"),
            kind: "file".to_owned(),
            name: "Fixture <&>".to_owned(),
            ..Default::default()
        };
        let event = MessageEvent {
            conversation_id: thread.clone(),
            kind: "message.attachment".to_owned(),
            ..Default::default()
        };
        let committed =
            state
                .lock()
                .unwrap()
                .publish_attachment(&item, "fixture-only", event, None)?;
        println!("{}", committed.seq);
    }
    Ok(())
}

/// Plain reads go to `readers`; streams and writes stay on `state`, where wakes and in-memory state live.
async fn route(state: State, readers: &Readers, req: Request<Incoming>) -> Response<Body> {
    if matches!(*req.method(), Method::GET | Method::HEAD)
        && let Some(id) = read::profile_id(req.uri().path())
    {
        return read::profile(readers, id);
    }
    if matches!(req.uri().path(), "/agents" | "/threads" | "/sidebar") {
        if req.method() != Method::GET && req.method() != Method::HEAD {
            let mut reply = response(
                StatusCode::METHOD_NOT_ALLOWED,
                "text/plain; charset=utf-8",
                full("Method Not Allowed\n"),
            );
            reply.headers_mut().insert(
                hyper::header::ALLOW,
                hyper::header::HeaderValue::from_static("GET, HEAD"),
            );
            return reply;
        }
        let mut store = readers.get();
        let sidebar = req.uri().path() == "/sidebar";
        let json = match req.uri().path() {
            "/agents" => store
                .agents()
                .ok()
                .and_then(|rows| polymux_settings::to_json(&rows)),
            "/threads" => store
                .chats()
                .ok()
                .and_then(|rows| polymux_settings::to_json(&rows)),
            _ => store
                .sidebar()
                .ok()
                .and_then(|rows| polymux_settings::to_json(&rows)),
        };
        let mut reply = match json {
            Some(json) => response(
                StatusCode::OK,
                "application/json",
                full(format!("{json}\n")),
            ),
            None => fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server",
                "The server could not complete this request.",
            ),
        };
        if sidebar {
            reply.headers_mut().insert(
                hyper::header::CACHE_CONTROL,
                hyper::header::HeaderValue::from_static("no-store"),
            );
        }
        return reply;
    }
    let parts: Vec<_> = req.uri().path().split('/').collect();
    let [
        "",
        "threads",
        id,
        action @ ("events" | "stream" | "messages" | "tool-runs" | "read"),
    ] = parts.as_slice()
    else {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "Conversation not found.",
        );
    };
    if *action != "read" && req.method() != Method::GET && req.method() != Method::HEAD {
        let mut reply = response(
            StatusCode::METHOD_NOT_ALLOWED,
            "text/plain; charset=utf-8",
            full("Method Not Allowed\n"),
        );
        if matches!(*action, "messages" | "tool-runs") {
            reply.headers_mut().insert(
                hyper::header::ALLOW,
                hyper::header::HeaderValue::from_static("GET, HEAD"),
            );
        }
        return reply;
    }
    let Ok(id) = percent_encoding::percent_decode_str(id).decode_utf8() else {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "Conversation not found.",
        );
    };
    let id = id.into_owned();
    if *action == "read" {
        return read::acknowledge(state, &id, req).await;
    }
    match readers.get().has_thread(&id) {
        Ok(true) => {}
        Ok(false) => {
            return fail(
                StatusCode::NOT_FOUND,
                "not_found",
                "Conversation not found.",
            );
        }
        Err(_) => {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server",
                "The server could not complete this request.",
            );
        }
    }
    let query = req.uri().query().unwrap_or_default().as_bytes();
    let param = |name: &str| {
        query
            .split(|byte| *byte == b'&')
            .filter(|pair| !pair.contains(&b';'))
            .flat_map(form_urlencoded::parse)
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    };
    let key = if matches!(*action, "messages" | "tool-runs") {
        "before"
    } else {
        "after"
    };
    let mut after = match cursor(param(key).as_deref()) {
        Some(value) => value,
        None => return fail(StatusCode::BAD_REQUEST, "cursor", "Invalid cursor."),
    };
    if matches!(*action, "messages" | "tool-runs") {
        let limit = param("limit").map_or(100, |value| page_limit(&value));
        let json = {
            let store = readers.get();
            if *action == "messages" {
                store
                    .messages(&id, after, limit)
                    .ok()
                    .and_then(|messages| polymux_settings::to_json(&messages))
            } else {
                store
                    .page_runs(&id, after, limit)
                    .ok()
                    .and_then(|runs| polymux_settings::to_json(&runs))
            }
        };
        return match json {
            Some(json) => response(
                StatusCode::OK,
                "application/json",
                full(format!("{json}\n")),
            ),
            None => fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server",
                "The server could not complete this request.",
            ),
        };
    }
    if *action == "events" {
        let limit = param("limit").map_or(100, |value| page_limit(&value));
        return match readers.get().event_records(&id, after, limit) {
            Ok(records) => response(
                StatusCode::OK,
                "application/json",
                full(format!("[{}]\n", records.join(","))),
            ),
            Err(_) => fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server",
                "The server could not complete this request.",
            ),
        };
    }
    if let Some(value) = req.headers().get("last-event-id") {
        let Some(last) = value.to_str().ok().and_then(|s| cursor(Some(s))) else {
            return fail(StatusCode::BAD_REQUEST, "cursor", "Invalid Last-Event-ID.");
        };
        after = after.max(last);
    }
    let body = StreamBody::new(async_stream::stream! {
        let mut heartbeat = interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
        loop {
            let (wake, page, exists) = {
                let store = state.lock().unwrap();
                let wake = store.thread_changed(&id);
                let Ok(page) = store.event_records(&id, after, PAGE) else { break };
                let exists = !page.is_empty() || store.has_thread(&id).unwrap_or(true);
                (wake, page, exists)
            };
            if !exists { break; }
            let full = page.len() == PAGE as usize;
            for raw in page {
                let Ok(event) = serde_json::from_str::<FrameHead>(&raw) else { return };
                after = event.seq;
                yield Ok(Frame::data(Bytes::from(format!("id: {}\nevent: {}\ndata: {raw}\n\n", event.seq, event.kind))));
            }
            if full { continue; }
            tokio::select! {
                _ = wake.notified() => {}
                _ = heartbeat.tick() => { yield Ok(Frame::data(Bytes::from_static(b": keepalive\n\n"))); }
            }
        }
    }).boxed_unsync();
    let mut reply = response(StatusCode::OK, "text/event-stream", body);
    reply
        .headers_mut()
        .insert("cache-control", "no-cache".parse().unwrap());
    reply
        .headers_mut()
        .insert("x-accel-buffering", "no".parse().unwrap());
    reply
}

#[derive(Deserialize)]
struct FrameHead {
    seq: i64,
    #[serde(rename = "type")]
    kind: String,
}

fn cursor(value: Option<&str>) -> Option<i64> {
    let value = value.unwrap_or_default();
    if value.is_empty() {
        Some(0)
    } else {
        value.parse().ok().filter(|n| *n >= 0)
    }
}

fn page_limit(value: &str) -> i64 {
    let digits = value.strip_prefix('+').unwrap_or(value);
    let mut n = 0u64;
    for byte in digits.bytes() {
        if !byte.is_ascii_digit() {
            return 100;
        }
        // Atoi saturates on positive range errors, and Go's handler caps that result.
        let Some(next) = n
            .checked_mul(10)
            .and_then(|n| n.checked_add(u64::from(byte - b'0')))
        else {
            return 1000;
        };
        n = next;
    }
    if n == 0 { 100 } else { n.min(1000) as i64 }
}

fn fail(status: StatusCode, code: &str, message: &str) -> Response<Body> {
    response(
        status,
        "application/json",
        full(format!("{{\"code\":{code:?},\"message\":{message:?}}}\n")),
    )
}

fn response(status: StatusCode, content: &'static str, body: Body) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", content)
        .header("x-content-type-options", "nosniff")
        .body(body)
        .unwrap()
}

fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).boxed_unsync()
}
