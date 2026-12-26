use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{ALLOW, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use percent_encoding::percent_decode_str;
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;

pub type Reply = Response<Full<Bytes>>;

/// One route, as in Go's `ServeMux`: a method and a path whose `{name}` segments capture a value.
pub struct Route {
    pub method: &'static str,
    pub pattern: &'static str,
}

/// A plugin service. The kit authenticates and routes, then hands each hit to `handle`.
pub trait App: Send + Sync + 'static {
    const ROUTES: &'static [Route];

    /// Answers one authenticated request that matched `ROUTES[route]`; `params` are its captures.
    fn handle(
        &self,
        route: usize,
        params: Vec<String>,
        body: Incoming,
    ) -> impl Future<Output = Reply> + Send;
}

pub fn status(code: u16) -> Reply {
    let mut reply = Response::new(Full::new(Bytes::new()));
    *reply.status_mut() = StatusCode::from_u16(code).unwrap();
    reply
}

/// Like Go's `http.Error`: a plain-text line with the status.
pub fn plain(code: u16, text: &str) -> Reply {
    let mut reply = Response::new(Full::new(Bytes::from(format!("{text}\n"))));
    *reply.status_mut() = StatusCode::from_u16(code).unwrap();
    let headers = reply.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    reply
}

/// A JSON answer: the text plus a newline, as Go's `Encoder.Encode` writes it.
pub fn bytes_reply(json: &str) -> Reply {
    let mut reply = Response::new(Full::new(Bytes::from(format!("{json}\n"))));
    reply
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    reply
}

/// Reads at most `limit` bytes of a request body.
pub async fn read_body(mut body: Incoming, limit: usize) -> Vec<u8> {
    let mut data = Vec::new();
    while let Some(Ok(frame)) = body.frame().await {
        if let Ok(chunk) = frame.into_data() {
            data.extend_from_slice(&chunk);
            if data.len() > limit {
                data.truncate(limit);
                break;
            }
        }
    }
    data
}

/// Go's `ServeMux` path cleaning: dot segments and doubled slashes go, a trailing slash stays.
fn clean_path(path: &str) -> String {
    if path.is_empty() {
        return "/".into();
    }
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let mut kept: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                kept.pop();
            }
            other => kept.push(other),
        }
    }
    let mut cleaned = format!("/{}", kept.join("/"));
    if path.ends_with('/') && cleaned != "/" {
        cleaned.push('/');
    }
    cleaned
}

/// A request for an unclean path is sent to the clean one, as Go does.
fn redirect(path: &str, query: Option<&str>, method: &Method) -> Reply {
    const KEEP: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~')
        .remove(b'/')
        .remove(b':')
        .remove(b'@')
        .remove(b'&')
        .remove(b'=')
        .remove(b'+')
        .remove(b'$')
        .remove(b',')
        .remove(b';');
    let mut location = percent_encoding::utf8_percent_encode(path, KEEP).to_string();
    if let Some(query) = query {
        location.push('?');
        location.push_str(query);
    }
    let mut reply = status(307);
    let headers = reply.headers_mut();
    headers.insert(
        hyper::header::LOCATION,
        HeaderValue::from_str(&location).unwrap_or_else(|_| HeaderValue::from_static("/")),
    );
    if method == Method::GET || method == Method::HEAD {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        if method == Method::GET {
            let escaped = location
                .replace('&', "&amp;")
                .replace('"', "&#34;")
                .replace('\'', "&#39;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            *reply.body_mut() = Full::new(Bytes::from(format!(
                "<a href=\"{escaped}\">Temporary Redirect</a>.\n\n"
            )));
        }
    }
    reply
}

enum Found {
    Hit(usize, Vec<String>),
    Wrong(BTreeSet<&'static str>),
    Miss,
}

fn capture(pattern: &str, path: &str) -> Option<Vec<String>> {
    let mut params = Vec::new();
    let mut want = pattern.split('/');
    let mut have = path.split('/');
    loop {
        match (want.next(), have.next()) {
            (None, None) => return Some(params),
            (Some(part), Some(segment)) => {
                let segment = percent_decode_str(segment).decode_utf8_lossy();
                if part.starts_with('{') {
                    if segment.is_empty() {
                        return None;
                    }
                    params.push(segment.into_owned());
                } else if part != segment {
                    return None;
                }
            }
            _ => return None,
        }
    }
}

fn find(routes: &[Route], method: &Method, path: &str) -> Found {
    let mut allowed = BTreeSet::new();
    for (index, route) in routes.iter().enumerate() {
        let Some(params) = capture(route.pattern, path) else {
            continue;
        };
        let head = route.method == "GET" && method == Method::HEAD;
        if method.as_str() == route.method || head {
            return Found::Hit(index, params);
        }
        allowed.insert(route.method);
        if route.method == "GET" {
            allowed.insert("HEAD");
        }
    }
    if allowed.is_empty() {
        Found::Miss
    } else {
        Found::Wrong(allowed)
    }
}

async fn dispatch<A: App>(app: &A, token: &[u8], request: Request<Incoming>) -> Reply {
    let header = request
        .headers()
        .get(AUTHORIZATION)
        .map_or(&b""[..], |value| value.as_bytes());
    let given = header.strip_prefix(b"Bearer ").unwrap_or(header);
    if !bool::from(given.ct_eq(token)) {
        return status(401);
    }
    let (parts, body) = request.into_parts();
    let decoded = percent_decode_str(parts.uri.path())
        .decode_utf8_lossy()
        .into_owned();
    let cleaned = clean_path(&decoded);
    if cleaned != decoded {
        return redirect(&cleaned, parts.uri.query(), &parts.method);
    }
    match find(A::ROUTES, &parts.method, parts.uri.path()) {
        Found::Hit(route, params) => app.handle(route, params, body).await,
        Found::Wrong(allowed) => {
            let mut reply = plain(405, "Method Not Allowed");
            let list = allowed.into_iter().collect::<Vec<_>>().join(", ");
            reply
                .headers_mut()
                .insert(ALLOW, HeaderValue::from_str(&list).unwrap());
            reply
        }
        Found::Miss => plain(404, "404 page not found"),
    }
}

/// A bound loopback listener and the token it demands.
pub struct Server {
    listener: TcpListener,
    token: Arc<[u8]>,
}

/// Binds `127.0.0.1:port`, with the error text Go's `ListenAndServe` gives.
pub async fn bind(port: &str, token: &str) -> Result<Server, String> {
    let number: u16 = port.parse().map_err(|_| {
        if port.parse::<i64>().is_ok() {
            format!("listen tcp: address {port}: invalid port")
        } else if port.contains(':') {
            format!("listen tcp: address 127.0.0.1:{port}: too many colons in address")
        } else {
            format!("listen tcp: lookup tcp/{port}: unknown port")
        }
    })?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, number))
        .await
        .map_err(|error| format!("listen tcp 127.0.0.1:{number}: bind: {}", os_error(&error)))?;
    Ok(Server {
        listener,
        token: token.as_bytes().into(),
    })
}

/// An OS error's text without Rust's suffix and with a lowercase start, as Go prints it.
pub fn os_error(error: &std::io::Error) -> String {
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

impl Server {
    /// Serves until `stop` finishes, then lets requests in flight complete. Drop the future to
    /// close at once instead.
    pub async fn serve<A: App>(
        self,
        app: Arc<A>,
        stop: impl Future<Output = ()>,
    ) -> Result<(), String> {
        let Server { listener, token } = self;
        let (shutdown, _) = watch::channel(false);
        let mut requests = JoinSet::new();
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => break,
                Some(_) = requests.join_next(), if !requests.is_empty() => {}
                incoming = listener.accept() => {
                    let (stream, _) = incoming.map_err(|error| os_error(&error))?;
                    let (app, token) = (app.clone(), token.clone());
                    let mut halt = shutdown.subscribe();
                    requests.spawn(async move {
                        let mut http = http1::Builder::new();
                        http.timer(TokioTimer::new())
                            .header_read_timeout(Duration::from_secs(5))
                            .max_buf_size((1 << 20) + 4096)
                            .max_headers(1024);
                        let handle = service_fn(move |request| {
                            let (app, token) = (app.clone(), token.clone());
                            async move { Ok::<_, Infallible>(dispatch(&*app, &token, request).await) }
                        });
                        let connection = http.serve_connection(TokioIo::new(stream), handle);
                        tokio::pin!(connection);
                        tokio::select! {
                            _ = halt.changed() => {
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
}

/// Finishes when the process is asked to stop with SIGINT or SIGTERM.
pub async fn shutdown() {
    match stop_requests() {
        Ok(stop) => stop.await,
        Err(_) => std::future::pending().await,
    }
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

/// On Windows the server sets the named event in POLYMUX_STOP_EVENT instead, since a
/// plugin has no console to receive Ctrl+C.
#[cfg(windows)]
fn stop_requests() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::windows::{ctrl_c, ctrl_close};
    let mut interrupt = ctrl_c()?;
    let mut close = ctrl_close()?;
    let event = match std::env::var("POLYMUX_STOP_EVENT") {
        Ok(name) if !name.is_empty() => Some(crate::event::signalled(&name)?),
        _ => None,
    };
    Ok(async move {
        let event = async {
            match event {
                Some(event) => {
                    let _ = event.await;
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = close.recv() => {}
            _ = event => {}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_paths_like_go() {
        for (raw, want) in [
            ("/health", "/health"),
            ("//health", "/health"),
            ("/a/../nope", "/nope"),
            ("/health//", "/health/"),
            ("/./health", "/health"),
            ("/tools//summary", "/tools/summary"),
            ("/..", "/"),
            ("", "/"),
        ] {
            assert_eq!(clean_path(raw), want, "{raw}");
        }
    }

    #[test]
    fn matches_routes_after_decoding_each_segment() {
        assert_eq!(
            capture("/tools/{name}", "/tools/summ%61ry"),
            Some(vec!["summary".to_string()])
        );
        assert_eq!(capture("/health", "/he%61lth"), Some(vec![]));
        assert_eq!(capture("/health", "/health%2F"), None);
        assert_eq!(capture("/tools/{name}", "/tools/"), None);
        assert_eq!(capture("/tools/{name}", "/tools/a/b"), None);
    }
}
