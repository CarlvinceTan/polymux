//! Go's `internal/proxy`: a loopback HTTP proxy for agent commands. A command
//! writes a reference such as `{{secret:name}}` where a value belongs; the proxy
//! fills it in on the way to the origin the secret is bound to and redacts it
//! from the reply, so the command, and the agent reading its output, never holds
//! the value.

mod authority;
mod redact;

use crate::octet::tools::Escape;
use authority::Authority;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Frame, Incoming},
    header::{HeaderMap, HeaderName, HeaderValue},
    server::conn::http1,
    service::service_fn,
    upgrade::{self, Upgraded},
};
use hyper_util::rt::TokioIo;
use redact::Redactor;
use std::{
    collections::HashMap,
    convert::Infallible,
    fs,
    io::{self, Write as _},
    net::SocketAddr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

/// Body limit for a request the proxy rewrites; larger bodies pass through unchanged.
const BODY_LIMIT: usize = 8 << 20;

/// Headers that apply to one connection and are never forwarded.
const HOP: [&str; 9] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authorization",
    "proxy-authenticate",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Replaces the references in text that are usable at target, escaping values
/// for where they land, and returns the values it used.
pub(crate) type Fill = Arc<dyn Fn(&str, &str, &str, Escape) -> (String, Vec<String>) + Send + Sync>;

/// Reports whether owner has a secret bound to origin, so its traffic is worth opening.
pub(crate) type Bound = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

type ProxyBody = UnsyncBoxBody<Bytes, io::Error>;

type Tunnel = TokioIo<Upgraded>;

pub(crate) struct Proxy {
    fill: Fill,
    bound: Bound,
    authority: Arc<Authority>,
    ca_file: PathBuf,
    bundle: Option<PathBuf>,
    address: SocketAddr,
    client: Arc<Mutex<reqwest::Client>>,
    owners: Mutex<HashMap<String, String>>,
    tokens: Mutex<HashMap<String, String>>,
}

impl Proxy {
    /// Listens on loopback and writes the CA files commands trust into dir.
    pub(crate) async fn start(
        dir: &Path,
        fill: Fill,
        bound: Bound,
    ) -> Result<Arc<Self>, io::Error> {
        create_dir(dir)?;
        let authority = Authority::new().map_err(|_| io::Error::other("proxy CA unavailable"))?;
        let ca_file = dir.join("ca.pem");
        write(&ca_file, authority.pem().as_bytes())?;
        // Tools that replace their trust store with this file must still trust public sites.
        let bundle = system_roots().map(|mut roots| {
            roots.push(b'\n');
            roots.extend_from_slice(authority.pem().as_bytes());
            let path = dir.join("bundle.pem");
            write(&path, &roots).map(|()| path)
        });
        let bundle = match bundle {
            Some(Ok(path)) => Some(path),
            Some(Err(error)) => return Err(error),
            None => None,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(32)
            .pool_idle_timeout(Duration::from_secs(90))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(io::Error::other)?;
        let proxy = Arc::new(Self {
            fill,
            bound,
            authority: Arc::new(authority),
            ca_file,
            bundle,
            address,
            client: Arc::new(Mutex::new(client)),
            owners: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
        });
        tokio::spawn(accept(listener, Arc::downgrade(&proxy)));
        Ok(proxy)
    }

    /// The loopback address commands connect to.
    #[cfg(test)]
    fn address(&self) -> SocketAddr {
        self.address
    }

    /// Replaces the transport so a test can trust a self-signed origin.
    #[cfg(test)]
    fn trust(&self, certificate: reqwest::Certificate) {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .add_root_certificate(certificate)
            .build()
            .expect("client");
        *self.client.lock().unwrap() = client;
    }

    /// Routes a command's web traffic through the proxy as owner.
    pub(crate) fn env(&self, owner: &str) -> HashMap<String, String> {
        let address = format!("http://polymux:{}@{}", self.token(owner), self.address);
        let mut env = HashMap::new();
        for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
            env.insert(name.to_owned(), address.clone());
        }
        // An inherited exclusion would bypass the proxy and leave references unfilled.
        for name in ["NO_PROXY", "no_proxy"] {
            env.insert(name.to_owned(), String::new());
        }
        env.insert(
            "NODE_EXTRA_CA_CERTS".to_owned(),
            self.ca_file.to_string_lossy().into_owned(),
        );
        env.insert("NODE_USE_ENV_PROXY".to_owned(), "1".to_owned());
        if let Some(bundle) = &self.bundle {
            for name in [
                "SSL_CERT_FILE",
                "REQUESTS_CA_BUNDLE",
                "CURL_CA_BUNDLE",
                "GIT_SSL_CAINFO",
            ] {
                env.insert(name.to_owned(), bundle.to_string_lossy().into_owned());
            }
        }
        env
    }

    /// The per-owner token, minted on first use.
    fn token(&self, owner: &str) -> String {
        let mut owners = self.owners.lock().unwrap();
        if let Some(token) = owners.get(owner) {
            return token.clone();
        }
        let mut raw = [0u8; 24];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut raw)
            .expect("proxy token randomness");
        let token = hex(&raw);
        owners.insert(owner.to_owned(), token.clone());
        self.tokens
            .lock()
            .unwrap()
            .insert(token.clone(), owner.to_owned());
        token
    }

    /// The owner a request's proxy credentials name.
    fn owner(&self, request: &Request<Incoming>) -> Option<String> {
        let value = request
            .headers()
            .get("proxy-authorization")?
            .to_str()
            .ok()?;
        let (scheme, token) = value.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("basic") {
            return None;
        }
        let decoded = STANDARD.decode(token).ok()?;
        let decoded = String::from_utf8(decoded).ok()?;
        let (_, token) = decoded.split_once(':').unwrap_or((decoded.as_str(), ""));
        self.tokens.lock().unwrap().get(token).cloned()
    }

    async fn handle(self: Arc<Self>, request: Request<Incoming>) -> Response<ProxyBody> {
        let Some(owner) = self.owner(&request) else {
            return unauthorized();
        };
        if request.method() == Method::CONNECT {
            return self.connect(request, owner).await;
        }
        let uri = request.uri();
        if uri.scheme_str() != Some("http") || uri.authority().is_none() {
            return text(
                StatusCode::BAD_REQUEST,
                "use an absolute http URL or CONNECT",
            );
        }
        let host = uri
            .authority()
            .map(|a| a.as_str().to_owned())
            .unwrap_or_default();
        match self.forward(&owner, "http", &host, request).await {
            Ok(response) => response,
            Err(()) => text(StatusCode::BAD_GATEWAY, "upstream request failed"),
        }
    }

    /// Opens traffic to an origin with a bound secret and tunnels everything
    /// else untouched.
    async fn connect(
        self: Arc<Self>,
        mut request: Request<Incoming>,
        owner: String,
    ) -> Response<ProxyBody> {
        let Some(target) = request.uri().authority().map(|a| a.as_str().to_owned()) else {
            return text(StatusCode::BAD_REQUEST, "invalid CONNECT target");
        };
        let Some((host, port)) = split_host_port(&target) else {
            return text(StatusCode::BAD_REQUEST, "invalid CONNECT target");
        };
        let mut authority = host.to_lowercase();
        if port != "443" {
            authority.push(':');
            authority.push_str(port);
        }
        let intercept = (self.bound)(&owner, &format!("https://{authority}"));
        // Dial before replying so an unreachable origin fails the CONNECT itself.
        let upstream = if intercept {
            None
        } else {
            match dial(&target).await {
                Ok(stream) => Some(stream),
                Err(()) => return text(StatusCode::BAD_GATEWAY, "upstream unreachable"),
            }
        };
        let upgrade = upgrade::on(&mut request);
        let proxy = Arc::clone(&self);
        tokio::spawn(async move {
            let Ok(upgraded) = upgrade.await else {
                return;
            };
            let mut client = TokioIo::new(upgraded);
            match upstream {
                Some(mut upstream) => {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                }
                None => proxy.intercept(client, &authority, &owner).await,
            }
        });
        Response::builder()
            .status(StatusCode::OK)
            .body(empty())
            .unwrap()
    }

    /// Intercepts a tunnelled connection with a leaf certificate for its host.
    async fn intercept(self: Arc<Self>, io: Tunnel, authority: &str, owner: &str) {
        let Some(config) = self.authority.leaf(strip_port(authority)) else {
            return;
        };
        let Ok(stream) = TlsAcceptor::from(config).accept(io).await else {
            return;
        };
        let proxy = Arc::clone(&self);
        let host = authority.to_owned();
        let owner = owner.to_owned();
        let service = service_fn(move |request| {
            let proxy = Arc::clone(&proxy);
            let host = host.clone();
            let owner = owner.clone();
            async move {
                Ok::<_, Infallible>(match proxy.forward(&owner, "https", &host, request).await {
                    Ok(response) => response,
                    // Go answers a failed upstream inside the tunnel with an empty 502.
                    Err(()) => Response::builder()
                        .status(StatusCode::BAD_GATEWAY)
                        .header("connection", "close")
                        .body(empty())
                        .unwrap(),
                })
            }
        });
        let _ = http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .await;
    }

    /// Fills references in the request, sends it on, and redacts the filled
    /// values from the reply.
    async fn forward(
        &self,
        owner: &str,
        scheme: &str,
        host: &str,
        request: Request<Incoming>,
    ) -> Result<Response<ProxyBody>, ()> {
        let (parts, body) = request.into_parts();
        let base = format!("{scheme}://{host}");
        let mut used: Vec<String> = Vec::new();
        let target = parts
            .uri
            .path_and_query()
            .map(|path| path.as_str().to_owned())
            .unwrap_or_else(|| "/".to_owned());
        let target = match target.split_once('?') {
            Some((path, query)) => {
                let path = filled(&self.fill, owner, &base, path, Escape::Path, &mut used);
                let query = filled(&self.fill, owner, &base, query, Escape::Query, &mut used);
                format!("{path}?{query}")
            }
            None => filled(&self.fill, owner, &base, &target, Escape::Path, &mut used),
        };
        let data = body.collect().await.map_err(|_| ())?.to_bytes();
        // A reference is text, so a body that is not text is forwarded untouched.
        let data = match std::str::from_utf8(&data) {
            Ok(text) if data.len() <= BODY_LIMIT => {
                filled(&self.fill, owner, &base, text, Escape::None, &mut used).into_bytes()
            }
            _ => data.to_vec(),
        };
        let mut headers = HeaderMap::new();
        for (name, value) in parts.headers.iter() {
            // Go's Header map never holds Host or Content-Length, so it never
            // forwards them; reqwest sets both from the real request.
            if HOP.contains(&name.as_str())
                || name.as_str() == "content-length"
                || name.as_str() == "host"
            {
                continue;
            }
            let raw = value.to_str().unwrap_or_default();
            let mut pair = header_value(raw);
            let mut forward = true;
            if name.as_str() == "authorization"
                && let Some((scheme, token)) = basic(raw)
                && let Some(decoded) = STANDARD
                    .decode(token)
                    .ok()
                    .and_then(|raw| String::from_utf8(raw).ok())
            {
                let secret = filled(&self.fill, owner, &base, &decoded, Escape::None, &mut used);
                if secret != decoded {
                    let encoded = STANDARD.encode(secret.as_bytes());
                    used.push(encoded.clone());
                    pair = header_value(&format!("{scheme} {encoded}"));
                    forward = false;
                }
            }
            if forward {
                let value = filled(&self.fill, owner, &base, raw, Escape::None, &mut used);
                pair = header_value(&value);
            }
            headers.append(name.clone(), pair);
            continue;
        }
        if !used.is_empty() {
            // An encoded reply can't be redacted, so ask for a plain one.
            headers.remove("accept-encoding");
        }
        let client = self.client.lock().unwrap().clone();
        let method =
            reqwest::Method::from_bytes(parts.method.as_str().as_bytes()).map_err(|_| ())?;
        let url = format!("{base}{target}");
        let mut outgoing = client.request(method, &url);
        for (name, value) in headers.iter() {
            outgoing = outgoing.header(name.as_str(), value.as_bytes());
        }
        if !data.is_empty() {
            outgoing = outgoing.body(data);
        }
        let response = client
            .execute(outgoing.build().map_err(|_| ())?)
            .await
            .map_err(|_| ())?;
        let status = StatusCode::from_u16(response.status().as_u16()).map_err(|_| ())?;
        let mut headers = HeaderMap::new();
        for (name, value) in response.headers().iter() {
            if HOP.contains(&name.as_str()) {
                continue;
            }
            headers.append(name.clone(), value.clone());
        }
        let redact = !used.is_empty();
        let body = if redact {
            headers.remove("content-length");
            redacting(response, &used)
        } else {
            echo(response)
        };
        let mut reply = Response::new(body);
        *reply.status_mut() = status;
        *reply.headers_mut() = headers;
        Ok(reply)
    }
}

/// Accepts proxy connections until every strong handle is dropped.
async fn accept(listener: TcpListener, weak: Weak<Proxy>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Some(proxy) = weak.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let proxy = Arc::clone(&proxy);
                async move { Ok::<_, Infallible>(proxy.handle(request).await) }
            });
            // Upgrades must be enabled for CONNECT, or the tunnel never opens.
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades()
                .await;
        });
    }
}

/// Streams a reply back unchanged.
fn echo(mut response: reqwest::Response) -> ProxyBody {
    StreamBody::new(async_stream::stream! {
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => yield Ok(Frame::data(chunk)),
                Ok(None) => break,
                Err(error) => {
                    yield Err(io::Error::other(error.to_string()));
                    break;
                }
            }
        }
    })
    .boxed_unsync()
}

/// Streams a reply back with filled values replaced.
fn redacting(mut response: reqwest::Response, used: &[String]) -> ProxyBody {
    let mut redactor = Redactor::new(used);
    StreamBody::new(async_stream::stream! {
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let ready = redactor.feed(&chunk);
                    if !ready.is_empty() {
                        yield Ok(Frame::data(Bytes::from(ready)));
                    }
                }
                Ok(None) => {
                    let ready = redactor.end();
                    if !ready.is_empty() {
                        yield Ok(Frame::data(Bytes::from(ready)));
                    }
                    break;
                }
                Err(error) => {
                    yield Err(io::Error::other(error.to_string()));
                    break;
                }
            }
        }
    })
    .boxed_unsync()
}

/// Replaces the percent-encoded references a URL or form encoder rewrote, then
/// every plain reference, collecting each value it used for redaction.
fn filled(
    fill: &Fill,
    owner: &str,
    base: &str,
    text: &str,
    escape: Escape,
    used: &mut Vec<String>,
) -> String {
    let text = encoded_refs(fill, owner, base, text, used);
    let (filled, values) = fill(owner, base, &text, escape);
    used.extend(values);
    filled
}

/// Replaces each `%7B%7Bsecret:...%7D%7D` a URL encoder produced.
fn encoded_refs(
    fill: &Fill,
    owner: &str,
    base: &str,
    text: &str,
    used: &mut Vec<String>,
) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        if let Some((end, kind, name, field)) = encoded_reference(bytes, at) {
            let mut reference = format!("{{{{{kind}:{name}");
            if let Some(field) = &field {
                reference.push(':');
                reference.push_str(field);
            }
            reference.push_str("}}");
            let (filled, values) = fill(owner, base, &reference, Escape::Query);
            if values.is_empty() {
                out.push_str(&text[at..end]);
            } else {
                used.extend(values);
                out.push_str(&filled);
            }
            at = end;
            continue;
        }
        let next = text[at..].chars().next().expect("character");
        out.push(next);
        at += next.len_utf8();
    }
    out
}

/// Matches `%7B%7B(secret|vault)(%3A|:)(name)((%3A|:)(field))?%7D%7D` at `at`.
fn encoded_reference(bytes: &[u8], at: usize) -> Option<(usize, String, String, Option<String>)> {
    if !bytes.get(at..at + 6)?.eq_ignore_ascii_case(b"%7b%7b") {
        return None;
    }
    let mut cursor = at + 6;
    let kind = ["secret", "vault"].into_iter().find(|word| {
        bytes
            .get(cursor..cursor + word.len())
            .is_some_and(|part| part.eq_ignore_ascii_case(word.as_bytes()))
    })?;
    cursor += kind.len();
    if !separator(bytes, &mut cursor) {
        return None;
    }
    let start = cursor;
    while cursor < bytes.len()
        && (bytes[cursor].is_ascii_alphanumeric() || matches!(bytes[cursor], b'_' | b'-'))
        && cursor - start < 128
    {
        cursor += 1;
    }
    if cursor == start {
        return None;
    }
    let name = slice_text(bytes, start, cursor)?;
    let mut field = None;
    if separator(bytes, &mut cursor) {
        let start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_alphabetic() && cursor - start < 64 {
            cursor += 1;
        }
        if cursor == start {
            return None;
        }
        field = Some(slice_text(bytes, start, cursor)?);
    }
    if !bytes
        .get(cursor..cursor + 6)?
        .eq_ignore_ascii_case(b"%7d%7d")
    {
        return None;
    }
    Some((cursor + 6, kind.to_owned(), name, field))
}

fn slice_text(bytes: &[u8], start: usize, end: usize) -> Option<String> {
    String::from_utf8(bytes[start..end].to_vec()).ok()
}

/// Consumes the `%3A` or `:` between a reference's parts.
fn separator(bytes: &[u8], cursor: &mut usize) -> bool {
    if bytes
        .get(*cursor..*cursor + 3)
        .is_some_and(|part| part.eq_ignore_ascii_case(b"%3a"))
    {
        *cursor += 3;
        return true;
    }
    if bytes.get(*cursor) == Some(&b':') {
        *cursor += 1;
        return true;
    }
    false
}

fn basic(value: &str) -> Option<(&str, &str)> {
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("basic")
        .then_some((scheme, token))
}

fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_bytes(value.as_bytes()).unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn empty() -> ProxyBody {
    Full::new(Bytes::new())
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn text(status: StatusCode, message: &str) -> Response<ProxyBody> {
    let mut response = Response::new(
        Full::new(Bytes::from(format!("{message}\n")))
            .map_err(|never| match never {})
            .boxed_unsync(),
    );
    *response.status_mut() = status;
    response.headers_mut().insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response.headers_mut().insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

fn unauthorized() -> Response<ProxyBody> {
    let mut response = text(
        StatusCode::PROXY_AUTHENTICATION_REQUIRED,
        "proxy authentication required",
    );
    response.headers_mut().insert(
        HeaderName::from_static("proxy-authenticate"),
        HeaderValue::from_static(r#"Basic realm="polymux""#),
    );
    response
}

/// Opens a connection to a CONNECT target, searching for at most 15 seconds.
async fn dial(target: &str) -> Result<TcpStream, ()> {
    match tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(target)).await {
        Ok(Ok(stream)) => Ok(stream),
        _ => Err(()),
    }
}

/// Splits a CONNECT authority into host and port the way Go's `SplitHostPort` does.
fn split_host_port(target: &str) -> Option<(&str, &str)> {
    let (host, port) = match target.strip_prefix('[') {
        Some(rest) => {
            let end = rest.find(']')?;
            let (host, after) = rest.split_at(end);
            (host, after.strip_prefix("]:")?)
        }
        None => target.rsplit_once(':')?,
    };
    if host.is_empty() || port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((host, port))
}

/// The host a CONNECT authority names, without its port.
fn strip_port(authority: &str) -> &str {
    match authority.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or(authority, |(host, _)| host),
        None => authority
            .split_once(':')
            .map_or(authority, |(host, _)| host),
    }
}

fn hex(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for byte in raw {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Writes a proxy file only its owner can read.
fn write(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(data)
}

/// Creates the proxy directory owner-only.
fn create_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

/// Reads the host's public CA bundle so a command trusting only our bundle still
/// reaches public sites.
fn system_roots() -> Option<Vec<u8>> {
    let mut paths: Vec<String> = Vec::new();
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        paths.push(path);
    }
    for path in [
        "/etc/ssl/cert.pem",
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
    ] {
        paths.push(path.to_owned());
    }
    for path in paths {
        if let Ok(data) = fs::read(path)
            && !data.is_empty()
        {
            return Some(data);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls::{self, pki_types::CertificateDer};

    const SECRET: &str = "proxy-test-secret-value";

    /// A scripted origin: it records the request it received and always replies
    /// with the value it was sent. It returns the URL, what it saw, and the
    /// certificate it serves when it speaks TLS.
    async fn origin(
        tls: bool,
    ) -> (
        String,
        Arc<Mutex<Vec<String>>>,
        Option<CertificateDer<'static>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("origin");
        let address = listener.local_addr().expect("origin address");
        let (scheme, config, certificate) = if tls {
            let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
            let params = CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
            let signed = params.self_signed(&key).unwrap();
            let certificate = signed.der().clone();
            let key = rustls::pki_types::PrivateKeyDer::from(
                rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()),
            );
            let config = rustls::ServerConfig::builder_with_provider(crate::tls::provider())
                .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![certificate.clone()], key)
                .unwrap();
            ("https", Some(Arc::new(config)), Some(certificate))
        } else {
            ("http", None, None)
        };
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let recorded = Arc::clone(&recorded);
                let config = config.clone();
                tokio::spawn(async move {
                    match config {
                        Some(config) => {
                            if let Ok(stream) = TlsAcceptor::from(config).accept(stream).await {
                                answer(stream, recorded).await;
                            }
                        }
                        None => answer(stream, recorded).await,
                    }
                });
            }
        });
        (format!("{scheme}://{address}"), seen, certificate)
    }

    /// Reads one request and replies with the value the caller had filled in.
    async fn answer(
        stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        recorded: Arc<Mutex<Vec<String>>>,
    ) {
        let (mut read, mut write) = tokio::io::split(stream);
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(count) = read.read(&mut chunk).await {
            if count == 0 {
                return;
            }
            buffer.extend_from_slice(&chunk[..count]);
            let Some(head) = position(&buffer, b"\r\n\r\n") else {
                continue;
            };
            let text = String::from_utf8_lossy(&buffer[..head]).to_string();
            let length = content_length(&text);
            while buffer.len() < head + 4 + length {
                match read.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => buffer.extend_from_slice(&chunk[..count]),
                }
            }
            recorded
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buffer).to_string());
            // Echo the filled value back so the test can prove it was redacted.
            let body = echoed(&text, &buffer[head + 4..]);
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = write.write_all(reply.as_bytes()).await;
            let _ = write.flush().await;
            return;
        }
    }

    /// The reply Go's test origin writes: the value it was sent, twice.
    fn echoed(head: &str, body: &[u8]) -> String {
        let mut value = String::new();
        for line in head.lines() {
            if let Some((name, rest)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("x-api-key") {
                    value = rest.trim().to_owned();
                }
            }
        }
        if value.is_empty() {
            value = String::from_utf8_lossy(body).trim().to_owned();
        }
        format!("echo {value}")
    }

    fn content_length(head: &str) -> usize {
        for line in head.lines() {
            if let Some((name, rest)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                return rest.trim().parse().unwrap_or(0);
            }
        }
        0
    }

    fn position(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// A command's HTTP client, sending everything through the proxy.
    fn command(
        proxy: &Proxy,
        token: &str,
        ca: Option<&CertificateDer<'static>>,
    ) -> reqwest::Client {
        let address = format!("http://polymux:{token}@{}", proxy.address());
        let mut client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(address).expect("proxy url"))
            .redirect(reqwest::redirect::Policy::none());
        if let Some(ca) = ca {
            client = client
                .add_root_certificate(reqwest::Certificate::from_der(ca.as_ref()).expect("ca"));
        }
        client.build().expect("client")
    }

    fn token(proxy: &Proxy) -> String {
        // The token is only exposed through the proxy URL the command is given.
        let env = proxy.env("bot");
        let address = env.get("HTTPS_PROXY").expect("proxy env");
        address
            .split_once("://polymux:")
            .and_then(|(_, rest)| rest.split_once('@'))
            .map(|(token, _)| token.to_owned())
            .expect("token")
    }

    /// Fills `{{secret:key}}` for one origin and records the value it used.
    fn filler(origin: String) -> Fill {
        Arc::new(
            move |owner: &str, target: &str, text: &str, escape: Escape| {
                if owner != "bot" || target != origin || !text.contains("{{secret:key}}") {
                    return (text.to_owned(), Vec::new());
                }
                let value = escape.apply(SECRET);
                (
                    text.replace("{{secret:key}}", &value),
                    vec![SECRET.to_owned()],
                )
            },
        )
    }

    fn bound(origin: String) -> Bound {
        Arc::new(move |owner: &str, target: &str| owner == "bot" && target == origin)
    }

    async fn started(origin: String) -> Arc<Proxy> {
        Proxy::start(
            &std::env::temp_dir().join(format!("polymux-proxy-{}", rand_suffix())),
            filler(origin.clone()),
            bound(origin),
        )
        .await
        .expect("proxy")
    }

    fn rand_suffix() -> String {
        let mut raw = [0u8; 8];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut raw).unwrap();
        hex(&raw)
    }

    #[tokio::test]
    async fn fills_a_bound_origin_and_redacts_the_reply() {
        let (origin, seen, _) = origin(false).await;
        let proxy = started(origin.clone()).await;
        let body = r#"{"token":"{{secret:key}}"}"#;
        let request = command(&proxy, &token(&proxy), None)
            .post(format!("{origin}/echo?key=%7B%7Bsecret%3Akey%7D%7D"))
            .header("x-api-key", "{{secret:key}}")
            .basic_auth("owner", Some("{{secret:key}}"))
            .body(body)
            .send()
            .await
            .expect("request");
        let reply = request.text().await.expect("reply");
        assert_eq!(
            reply, "echo [redacted]",
            "the reply exposed the value: {reply}"
        );
        let recorded = seen.lock().unwrap().join("\n");
        assert!(
            recorded.contains(&format!("key={SECRET}")),
            "the query was not filled: {recorded}"
        );
        assert!(
            recorded.contains(&format!("x-api-key: {SECRET}")),
            "the header was not filled: {recorded}"
        );
        assert!(
            recorded.contains(&format!(r#"{{"token":"{SECRET}"}}"#)),
            "the body was not filled: {recorded}"
        );
        assert!(
            recorded.contains(&STANDARD.encode(format!("owner:{SECRET}"))),
            "the basic credentials were not filled: {recorded}"
        );
    }

    #[tokio::test]
    async fn leaves_another_origin_untouched() {
        let (origin, seen, _) = origin(false).await;
        let proxy = started("http://127.0.0.1:1".to_owned()).await;
        let reply = command(&proxy, &token(&proxy), None)
            .post(format!("{origin}/echo"))
            .header("x-api-key", "{{secret:key}}")
            .send()
            .await
            .expect("request")
            .text()
            .await
            .expect("reply");
        assert_eq!(
            reply, "echo {{secret:key}}",
            "a reference was filled for another origin"
        );
        assert!(
            seen.lock()
                .unwrap()
                .join("\n")
                .contains("x-api-key: {{secret:key}}")
        );
    }

    #[tokio::test]
    async fn clears_inherited_no_proxy() {
        let proxy = started("http://127.0.0.1:1".to_owned()).await;
        let env = proxy.env("bot");
        for name in ["NO_PROXY", "no_proxy"] {
            assert_eq!(
                env.get(name).map(String::as_str),
                Some(""),
                "{name} must be explicitly empty so exceptions cannot bypass the proxy"
            );
        }
    }

    #[tokio::test]
    async fn refuses_an_unknown_token() {
        let (origin, _, _) = origin(false).await;
        let proxy = started(origin.clone()).await;
        let reply = command(&proxy, "wrong", None)
            .get(&origin)
            .send()
            .await
            .expect("response");
        assert_eq!(
            reply.status(),
            reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED,
            "an unknown proxy token was accepted"
        );
    }

    #[tokio::test]
    async fn tunnels_an_unbound_https_origin_without_intercepting() {
        let (url, seen, certificate) = origin(true).await;
        let certificate = certificate.expect("certificate");
        let proxy = started("http://127.0.0.1:1".to_owned()).await;
        let reply = command(&proxy, &token(&proxy), Some(&certificate))
            .get(&url)
            .header("x-api-key", "{{secret:key}}")
            .send()
            .await
            .expect("request")
            .text()
            .await
            .expect("reply");
        // The command saw the origin's own certificate, so the reference is literal.
        assert_eq!(reply, "echo {{secret:key}}");
        assert!(
            seen.lock()
                .unwrap()
                .join("\n")
                .contains("x-api-key: {{secret:key}}")
        );
    }

    #[tokio::test]
    async fn intercepts_a_bound_https_origin() {
        let (url, seen, upstream) = origin(true).await;
        let upstream = upstream.expect("certificate");
        let proxy = started(url.clone()).await;
        // The proxy's own upstream client must trust the test origin.
        proxy.trust(reqwest::Certificate::from_der(upstream.as_ref()).unwrap());
        let ca = authority_ca(&proxy);
        let body = command(&proxy, &token(&proxy), Some(&ca))
            .post(format!("{url}/user"))
            .header("x-api-key", "{{secret:key}}")
            .send()
            .await
            .expect("request")
            .text()
            .await
            .expect("reply");
        assert_eq!(body, "echo [redacted]");
        assert!(
            seen.lock()
                .unwrap()
                .join("\n")
                .contains(&format!("x-api-key: {SECRET}"))
        );
    }

    /// The proxy's CA, which the command trusts instead of the origin's.
    fn authority_ca(proxy: &Proxy) -> CertificateDer<'static> {
        let mut pem = proxy.authority.pem().as_bytes();
        rustls_pemfile::certs(&mut pem)
            .next()
            .expect("certificate")
            .expect("ca")
    }

    #[test]
    fn splits_a_connect_authority() {
        assert_eq!(
            split_host_port("example.test:443"),
            Some(("example.test", "443"))
        );
        assert_eq!(
            split_host_port("127.0.0.1:8080"),
            Some(("127.0.0.1", "8080"))
        );
        assert_eq!(split_host_port("[::1]:443"), Some(("::1", "443")));
        assert_eq!(split_host_port("example.test"), None);
        assert_eq!(split_host_port("example.test:http"), None);
    }

    #[test]
    fn matches_encoded_references() {
        let bytes = b"a=%7B%7Bsecret%3Akey%7D%7D&b=%7b%7bvault%3Aid%3Afield%7d%7d";
        let (end, kind, name, field) = encoded_reference(bytes, 2).expect("secret");
        assert_eq!((&kind[..], &name[..], field), ("secret", "key", None));
        assert_eq!(&bytes[2..end], b"%7B%7Bsecret%3Akey%7D%7D");
        let at = position(bytes, b"%7b%7bvault").expect("vault offset");
        let (end, kind, name, field) = encoded_reference(bytes, at).expect("vault");
        assert_eq!(
            (&kind[..], &name[..], field.as_deref()),
            ("vault", "id", Some("field"))
        );
        assert_eq!(end, bytes.len());
        assert!(encoded_reference(b"plain", 0).is_none());
    }
}
