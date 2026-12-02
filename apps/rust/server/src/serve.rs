use crate::{Body, State, auth::Auth, fail, full, response, route, tls};
use http_body_util::{BodyExt, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Incoming, header, server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use polymux_store::{DeviceStore, Store};
use ring::hmac;
use serde::Deserialize;
use serde_json::json;
use std::{
    convert::Infallible,
    env,
    error::Error,
    ffi::OsString,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::watch,
    task::JoinSet,
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
pub(crate) const BUILD: &str = match option_env!("POLYMUX_BUILD_SHA") {
    Some(sha) => sha,
    None => "unknown",
};
const USAGE: &str = "usage: polymux-server-fixture serve --bootstrap-only --data DIR --no-mdns --no-tunnel [--listen IP:PORT] [--log-dir DIR] | serve --version";
const GRACE: Duration = Duration::from_secs(5);

struct Config {
    data: PathBuf,
    log: PathBuf,
    listen: SocketAddr,
}

impl Config {
    fn parse(args: impl Iterator<Item = OsString>) -> Result<Option<Self>> {
        let mut listen = env::var("POLYMUX_LISTEN").unwrap_or_default();
        let mut data = env::var_os("POLYMUX_DATA_DIR").unwrap_or_default();
        let mut log = env::var_os("POLYMUX_LOG_DIR").unwrap_or_default();
        let mut bootstrap = false;
        let mut no_mdns = env::var("POLYMUX_NO_MDNS").as_deref() == Ok("1");
        let mut no_tunnel = env::var("POLYMUX_TUNNEL").as_deref() == Ok("0");
        let mut args = args;
        while let Some(arg) = args.next() {
            let arg = arg.to_str().ok_or("invalid serve option")?;
            let (flag, value) = arg.split_once('=').unwrap_or((arg, ""));
            let flag = flag
                .strip_prefix("--")
                .or_else(|| flag.strip_prefix('-'))
                .ok_or("serve options must start with a dash")?;
            match flag {
                "help" | "h" => {
                    println!("{USAGE}");
                    return Ok(None);
                }
                "version" => {
                    println!("{BUILD}");
                    return Ok(None);
                }
                "listen" | "data" | "log-dir" => {
                    let value = if arg.contains('=') {
                        OsString::from(value)
                    } else {
                        args.next().ok_or("missing serve option value")?
                    };
                    match flag {
                        "listen" => {
                            listen = value
                                .into_string()
                                .map_err(|_| "invalid listener address")?
                        }
                        "data" => data = value,
                        _ => log = value,
                    }
                }
                "bootstrap-only" | "no-mdns" | "no-tunnel" => {
                    let enabled = match value {
                        "" if !arg.contains('=') => true,
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => return Err("invalid serve boolean".into()),
                    };
                    match flag {
                        "bootstrap-only" => bootstrap = enabled,
                        "no-mdns" => no_mdns = enabled,
                        _ => no_tunnel = enabled,
                    }
                }
                _ => return Err(format!("unsupported serve option {arg:?}\n{USAGE}").into()),
            }
        }
        if !bootstrap || !no_mdns || !no_tunnel || data.is_empty() {
            return Err(USAGE.into());
        }
        if [
            "POLYMUX_PUBLIC_URL",
            "POLYMUX_PUBLIC_LISTEN",
            "POLYMUX_AGENTS",
        ]
        .iter()
        .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()))
        {
            return Err("bootstrap serve does not configure agents or public listeners".into());
        }
        if listen.is_empty() {
            listen = "127.0.0.1:7337".into();
        }
        let listen: SocketAddr = listen.parse()?;
        if !listen.ip().to_canonical().is_loopback() {
            return Err("the API listener must bind loopback; other devices connect through a tunnel or a transport plugin".into());
        }
        let data = PathBuf::from(data);
        let log = if log.is_empty() {
            data.join("../logs")
        } else {
            PathBuf::from(log)
        };
        Ok(Some(Self { data, log, listen }))
    }
}

pub(crate) async fn run(args: impl Iterator<Item = OsString>) -> Result<()> {
    let Some(config) = Config::parse(args)? else {
        return Ok(());
    };
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config.data)?;
    let data = config.data.canonicalize()?;
    let move_lock = lock(&data.join(".move.lock"), "this server is moving")?;
    let _server_lock = lock(
        &data.join(".server.lock"),
        "another Polymux process owns this data directory",
    )?;
    // Do not open or migrate state that needs an activation protocol we cannot run.
    let mut incoming = data.as_os_str().to_owned();
    incoming.push(".incoming");
    for marker in [
        data.join("maintenance"),
        data.join(".move-unknown"),
        data.join(".ready"),
        data.join(".relocated"),
        PathBuf::from(incoming),
    ] {
        match fs::symlink_metadata(&marker) {
            Ok(_) => {
                return Err(format!(
                    "bootstrap serve refuses pending maintenance or move state: {}",
                    marker.display()
                )
                .into());
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    drop(move_lock);
    let listener = TcpListener::bind(config.listen).await?;
    let address = listener.local_addr()?;
    let mut log = open_log(&config.log)?;
    let store = Store::open_locked(&data.join("polymux.db")).map_err(|err| err.to_string())?;
    let devices = data.join("devices");
    let mut pairs = DeviceStore::provision(&devices, tls::issue)?;
    // Validate the existing identity even when no TLS listener is running.
    let (cert, key) = pairs.identity()?;
    tls::open(&cert, &key)?;
    let owner = pairs.local_token(&devices)?;
    let auth = Auth::with_store(pairs);
    let proof_key = Arc::new(hmac::Key::new(hmac::HMAC_SHA256, owner.as_bytes()));
    let state = Arc::new(Mutex::new(store));
    let (shutdown, stop) = watch::channel(false);
    let mut connections = JoinSet::new();
    let message = format!(
        "level=INFO msg=\"Polymux is listening\" address={address} data={data:?} mode=bootstrap"
    );
    eprintln!("{message}");
    writeln!(log, "{message}")?;
    let result = loop {
        tokio::select! {
            biased;
            _ = terminate.recv() => break Ok(()),
            _ = interrupt.recv() => break Ok(()),
            _ = connections.join_next(), if !connections.is_empty() => {}
            next = listener.accept() => {
                let (socket, peer) = match next {
                    Ok(next) => next,
                    Err(err) => break Err(err),
                };
                if !peer.ip().to_canonical().is_loopback() {
                    continue;
                }
                let mut stop = stop.clone();
                let state = Arc::clone(&state);
                let key = Arc::clone(&proof_key);
                let auth = auth.clone();
                connections.spawn(async move {
                    let svc = service_fn(move |req| {
                        let state = Arc::clone(&state);
                        let key = Arc::clone(&key);
                        let auth = auth.clone();
                        async move { Ok::<_, Infallible>(request(state, auth, &key, address.port(), req).await) }
                    });
                    let conn = http1::Builder::new().timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(10))
                        .serve_connection(TokioIo::new(socket), svc);
                    tokio::pin!(conn);
                    tokio::select! {
                        _ = &mut conn => {}
                        _ = stop.changed() => {
                            conn.as_mut().graceful_shutdown();
                            let _ = conn.await;
                        }
                    }
                });
            }
        }
    };
    drop(listener);
    let _ = shutdown.send(true);
    if tokio::time::timeout(GRACE, async {
        while connections.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        connections.shutdown().await;
        writeln!(
            log,
            "level=WARN msg=\"closing connections still open at shutdown\""
        )?;
    }
    result?;
    Ok(())
}

fn lock(path: &Path, busy: &'static str) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err("server lock is not a regular file".into());
    }
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(busy.into()),
        Err(err) => Err(err.into()),
    }
}

fn open_log(dir: &Path) -> Result<File> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)?
        .set_permissions(fs::Permissions::from_mode(0o700))?;
    let path = dir.join("server.log");
    let open = || {
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
    };
    let mut file = open()?;
    if file.metadata()?.len() > 10 << 20 {
        fs::rename(&path, dir.join("server.log.1"))?;
        file = open()?;
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

async fn request(
    state: State,
    auth: Auth,
    key: &hmac::Key,
    port: u16,
    request: Request<Incoming>,
) -> Response<Body> {
    if request.uri().path() == "/local/proof" {
        return proof(key, port, request).await;
    }
    let device = match auth.authenticate(&request) {
        Ok(id) => id,
        Err(err) => return err.reply(),
    };
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "bootstrap_only",
            "Rust bootstrap serve does not admit writes.",
        );
    }
    if request.uri().path() == "/health" {
        let data = json!({
            "status": "ok", "runtime": "bootstrap", "buildSHA": BUILD, "semanticSearch": false,
            "maintenance": {"state": "running", "active": 0, "blocked": 0},
        });
        return response(
            StatusCode::OK,
            "application/json",
            full(format!("{data}\n")),
        );
    }
    auth.guard_stream(route(state, request).await, device)
}

async fn proof(key: &hmac::Key, port: u16, request: Request<Incoming>) -> Response<Body> {
    #[derive(Deserialize)]
    struct Proof {
        nonce: String,
    }
    let bad = || {
        Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(full(""))
            .unwrap()
    };
    if request.method() != Method::POST {
        return bad();
    }
    let Ok(input) = Limited::new(request.into_body(), 1024).collect().await else {
        return bad();
    };
    let Ok(input) = serde_json::from_slice::<Proof>(&input.to_bytes()) else {
        return bad();
    };
    if !(16..=128).contains(&input.nonce.len()) {
        return bad();
    }
    let value = format!("polymux-local-proof:{port}:{}", input.nonce);
    let tag = hmac::sign(key, value.as_bytes());
    let proof: String = tag
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut reply = response(
        StatusCode::OK,
        "application/json",
        full(format!("{{\"proof\":\"{proof}\"}}\n")),
    );
    reply.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    reply
}
