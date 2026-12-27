use crate::sys::{DirBuilderExt, OpenOptionsExt};
use crate::{
    Body, State, admit,
    auth::Auth,
    client::Clients,
    fail, full,
    maintenance::{Maintenance, updating},
    octet::Runtime,
    response, route, stop,
    stop::Turns,
    tls,
    tunnel::{Binary, Tunnel},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::{BodyExt, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Incoming, header, server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use polymux_store::{CredentialStore, DeviceStore, Readers, Store};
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
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
};

pub(crate) mod agents_api;
pub(crate) mod approval_api;
pub(crate) mod attachment;
mod body;
pub(crate) mod channel_api;
mod client_api;
mod delete;
pub(crate) mod diffcard;
mod draft;
mod first_bot;
pub(crate) mod group;
pub(crate) mod hotpath;
mod misc_api;
mod mover;
mod multi_bot;
mod mux;
mod network_api;
mod notices;
mod plugin_events;
pub(crate) mod plugin_service;
pub(crate) mod plugins_api;
pub(crate) mod provider;
mod reaction;
mod roster;
mod search_api;
mod settings;
mod sidebar;
mod speech;
mod threads_api;
#[cfg(test)]
pub(crate) use threads_api::answer_credential;
mod trigger_api;
mod vault_api;
mod voice;
mod watches;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
pub(crate) const BUILD: &str = match option_env!("POLYMUX_BUILD_SHA") {
    Some(sha) => sha,
    None => "unknown",
};
/// UTC build time. Display only; never part of the build identity compared for updates.
pub(crate) const BUILT: &str = match option_env!("POLYMUX_BUILD_TIME") {
    Some(time) => time,
    None => "unknown",
};
const USAGE: &str = "usage: polymux-server-fixture serve (--bootstrap-only | --octet-worker PATH [--octet-agent ID [--import-pig] | --octet-agents ID,ID [--import-pig] | --octet-first-bot]) --data DIR [--no-mdns] (--no-tunnel | --tunnel-sidecar PATH) [--listen IP:PORT] [--device-listen 127.0.0.1:PORT [--public-listen LOOPBACK:PORT]] [--log-dir DIR] | serve --version";
const GRACE: Duration = Duration::from_secs(5);

struct Config {
    data: PathBuf,
    log: PathBuf,
    listen: SocketAddr,
    device: Option<SocketAddr>,
    public: Option<SocketAddr>,
    tunnel: Option<Binary>,
    worker: Option<(OsString, String)>,
    multi: Option<(OsString, Vec<String>)>,
    first_bot: Option<OsString>,
    roster: Option<OsString>,
    import_pig: bool,
    production: bool,
    /// Go's `-public-url`: the HTTPS origin invites carry, already validated.
    public_url: Option<String>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    mdns: bool,
}

/// Go's `serve` flags, in the order its flag package prints them.
const SERVE_FLAGS: [(&str, &str, &str); 10] = [
    (
        "data",
        "string",
        "data directory (defaults to ~/.polymux/data)",
    ),
    ("dev", "", "development mode (loopback is always allowed)"),
    (
        "device-listen",
        "string",
        "TLS device listener (defaults to backend port + 2)",
    ),
    (
        "listen",
        "string",
        "authenticated backend IP:port (loopback; defaults to 127.0.0.1:7337)",
    ),
    (
        "log-dir",
        "string",
        "log directory (defaults to ~/.polymux/logs)",
    ),
    ("no-mdns", "", "disable Bonjour LAN advertisement"),
    (
        "no-tunnel",
        "",
        "disable pairing from other networks over iroh",
    ),
    (
        "public-listen",
        "string",
        "loopback listener for the HTTPS tunnel (defaults to 127.0.0.1:7341, or a free port when it is busy)",
    ),
    (
        "public-url",
        "string",
        "HTTPS origin advertised for remote pairing",
    ),
    ("version", "", "print the build commit and exit"),
];

/// Prints the flag listing Go's flag package writes for `serve --help`.
fn help() {
    let default = |name: &str| match name {
        "listen" => env::var("POLYMUX_LISTEN").unwrap_or_default(),
        "public-listen" => env::var("POLYMUX_PUBLIC_LISTEN").unwrap_or_default(),
        "public-url" => env::var("POLYMUX_PUBLIC_URL").unwrap_or_default(),
        "data" => env::var("POLYMUX_DATA_DIR").unwrap_or_default(),
        "log-dir" => env::var("POLYMUX_LOG_DIR").unwrap_or_default(),
        "no-mdns" => (env::var("POLYMUX_NO_MDNS").as_deref() == Ok("1")).to_string(),
        "no-tunnel" => (env::var("POLYMUX_TUNNEL").as_deref() == Ok("0")).to_string(),
        "dev" => (env::var("POLYMUX_DEV").as_deref() == Ok("1")).to_string(),
        _ => String::new(),
    };
    let mut text = String::from("Usage of serve:\n");
    for (name, kind, usage) in SERVE_FLAGS {
        text.push_str("  -");
        text.push_str(name);
        if !kind.is_empty() {
            text.push(' ');
            text.push_str(kind);
        }
        text.push_str("\n    \t");
        text.push_str(usage);
        let value = default(name);
        if !value.is_empty() && value != "false" {
            if kind.is_empty() {
                text.push_str(&format!(" (default {value})"));
            } else {
                text.push_str(&format!(" (default {value:?})"));
            }
        }
        text.push('\n');
    }
    eprint!("{text}");
}

impl Config {
    fn parse(args: impl Iterator<Item = OsString>) -> Result<Option<Self>> {
        let mut listen = env::var("POLYMUX_LISTEN").unwrap_or_default();
        let mut device = String::new();
        let mut public = env::var("POLYMUX_PUBLIC_LISTEN").unwrap_or_default();
        let mut data = env::var_os("POLYMUX_DATA_DIR").unwrap_or_default();
        let mut log = env::var_os("POLYMUX_LOG_DIR").unwrap_or_default();
        let mut bootstrap = false;
        let mut first_bot = false;
        let mut import_pig = false;
        let mut worker = None;
        let mut agent = None;
        let mut agents = None;
        let mut tunnel = None;
        let mut no_mdns = env::var("POLYMUX_NO_MDNS").as_deref() == Ok("1");
        let mut no_tunnel = env::var("POLYMUX_TUNNEL").as_deref() == Ok("0");
        let mut public_url = env::var("POLYMUX_PUBLIC_URL").unwrap_or_default();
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
                    help();
                    return Ok(None);
                }
                "version" => {
                    println!("{BUILD}");
                    return Ok(None);
                }
                "listen" | "device-listen" | "public-listen" | "data" | "log-dir"
                | "public-url" | "octet-worker" | "octet-agent" | "octet-agents"
                | "tunnel-sidecar" => {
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
                        "device-listen" => {
                            device = value.into_string().map_err(|_| "invalid device address")?
                        }
                        "public-listen" => {
                            public = value.into_string().map_err(|_| "invalid public address")?
                        }
                        "data" => data = value,
                        "octet-worker" => worker = Some(value),
                        "tunnel-sidecar" => tunnel = Some(PathBuf::from(value)),
                        "octet-agent" => {
                            agent = Some(value.into_string().map_err(|_| "invalid Octet agent")?)
                        }
                        "public-url" => {
                            public_url = value.into_string().map_err(|_| "invalid public URL")?
                        }
                        "octet-agents" => {
                            if agents.is_some() {
                                return Err("specify --octet-agents once".into());
                            }
                            agents = Some(multi_bot::parse_ids(
                                value.to_str().ok_or("invalid Octet agent list")?,
                            )?);
                        }
                        _ => log = value,
                    }
                }
                "bootstrap-only" | "octet-first-bot" | "no-mdns" | "no-tunnel" | "import-pig"
                | "dev" => {
                    let enabled = match value {
                        "" if !arg.contains('=') => true,
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => return Err("invalid serve boolean".into()),
                    };
                    match flag {
                        "bootstrap-only" => bootstrap = enabled,
                        "octet-first-bot" => first_bot = enabled,
                        "no-mdns" => no_mdns = enabled,
                        "import-pig" => import_pig = enabled,
                        "dev" => {}
                        _ => no_tunnel = enabled,
                    }
                }
                _ => return Err(format!("unsupported serve option {arg:?}\n{USAGE}").into()),
            }
        }
        let fixture = bootstrap
            || first_bot
            || import_pig
            || worker.is_some()
            || agent.is_some()
            || agents.is_some()
            || tunnel.is_some();
        if !fixture {
            return Ok(Some(Self::production(Production {
                data,
                log,
                listen,
                device,
                public,
                public_url,
                no_tunnel,
            })?));
        }
        if no_tunnel == tunnel.is_some() || data.is_empty() || bootstrap && import_pig {
            return Err(USAGE.into());
        }
        let mdns = !no_mdns;
        let mut roster = None;
        let (worker, first_bot, multi) = match (bootstrap, first_bot, worker, agent, agents) {
            (true, false, None, None, None) => (None, None, None),
            (false, false, Some(worker), None, None) if !import_pig => {
                roster = Some(worker);
                (None, None, None)
            }
            (false, false, Some(worker), Some(agent), None)
                if !agent.is_empty() && !agent.contains(['/', '\\', '.']) =>
            {
                (Some((worker, agent)), None, None)
            }
            (false, true, Some(worker), None, None) if !import_pig && device.is_empty() => {
                (None, Some(worker), None)
            }
            (false, false, Some(worker), None, Some(agents))
                if device.is_empty() && public.is_empty() && no_tunnel =>
            {
                (None, None, Some((worker, agents)))
            }
            _ => return Err(USAGE.into()),
        };
        if env::var_os("POLYMUX_AGENTS").is_some_and(|value| !value.is_empty()) {
            return Err("experimental serve does not configure agent definitions".into());
        }
        let public_url = (!public_url.is_empty())
            .then(|| origin(&public_url))
            .transpose()?;
        if listen.is_empty() {
            listen = "127.0.0.1:7337".into();
        }
        let listen: SocketAddr = listen.parse()?;
        if !listen.ip().to_canonical().is_loopback() {
            return Err("the API listener must bind loopback; other devices connect through a tunnel or a transport plugin".into());
        }
        let device = if device.is_empty() {
            if !public.is_empty() {
                return Err("--public-listen requires --device-listen".into());
            }
            None
        } else {
            if bootstrap {
                return Err("--device-listen requires opt-in Octet serve".into());
            }
            let address = loopback(&device)?;
            if address.ip() != std::net::Ipv4Addr::LOCALHOST {
                return Err(
                    "experimental device TLS requires 127.0.0.1 for the issuer identity".into(),
                );
            }
            Some(address)
        };
        let public = if public.is_empty() {
            None
        } else {
            Some(loopback(&public)?)
        };
        if tunnel.is_some() && device.is_none() {
            return Err("--tunnel-sidecar requires --device-listen and opt-in Octet serve".into());
        }
        let data = PathBuf::from(data);
        let log = if log.is_empty() {
            data.join("../logs")
        } else {
            PathBuf::from(log)
        };
        Ok(Some(Self {
            data,
            log,
            listen,
            device,
            public,
            tunnel: tunnel.map(Binary::Fixed),
            worker,
            multi,
            first_bot,
            roster,
            import_pig,
            production: false,
            public_url,
            mdns,
        }))
    }

    /// Go's production `serve`: no fixture arguments, so its defaults and checks apply.
    fn production(settings: Production) -> Result<Self> {
        if env::var_os("POLYMUX_AGENTS").is_some_and(|value| !value.is_empty()) {
            return Err(
                "experimental serve does not configure agent definitions from POLYMUX_AGENTS"
                    .into(),
            );
        }
        let Production {
            data,
            log,
            listen,
            device,
            public,
            public_url,
            no_tunnel,
        } = settings;
        let public_url = (!public_url.is_empty())
            .then(|| origin(&public_url))
            .transpose()?;
        let data = if data.is_empty() {
            crate::sys::polymux_dir()?.join("data")
        } else {
            PathBuf::from(data)
        };
        let log = if log.is_empty() {
            crate::sys::polymux_dir()?.join("logs")
        } else {
            PathBuf::from(log)
        };
        let listen = if listen.is_empty() {
            "127.0.0.1:7337".to_owned()
        } else {
            listen
        };
        let listen: SocketAddr = listen.parse()?;
        if !listen.ip().to_canonical().is_loopback() {
            return Err("the API listener must bind loopback; other devices connect through a tunnel or a transport plugin".into());
        }
        let device = if device.is_empty() {
            let port = listen.port();
            if port == 0 {
                SocketAddr::from(([127, 0, 0, 1], 0))
            } else {
                let adjacent = port
                    .checked_add(2)
                    .filter(|port| *port > 0)
                    .ok_or("backend port must allow two adjacent ports")?;
                SocketAddr::from(([0, 0, 0, 0], adjacent))
            }
        } else {
            let address: SocketAddr = device.parse()?;
            let ip = address.ip().to_canonical();
            if !(ip.is_loopback() || ip.is_unspecified() || private(ip)) {
                return Err(
                    "the device listener must bind a loopback, private LAN, or all interfaces"
                        .into(),
                );
            }
            address
        };
        let public = if public.is_empty() {
            None
        } else {
            let address: SocketAddr = public.parse()?;
            if !address.ip().to_canonical().is_loopback() {
                return Err("-public-listen must bind a loopback IP:port".into());
            }
            Some(address)
        };
        Ok(Self {
            data,
            log,
            listen,
            device: Some(device),
            public,
            tunnel: (!no_tunnel).then_some(Binary::Find),
            worker: None,
            multi: None,
            first_bot: None,
            roster: bundled_worker(),
            import_pig: false,
            production: true,
            public_url,
            mdns: env::var("POLYMUX_NO_MDNS").as_deref() != Ok("1"),
        })
    }
}

fn loopback(address: &str) -> Result<SocketAddr> {
    let address: SocketAddr = address.parse()?;
    if !address.ip().to_canonical().is_loopback() {
        return Err("experimental device and public listeners must bind loopback".into());
    }
    Ok(address)
}

/// Production `serve` arguments, before Go's defaults are applied.
struct Production {
    data: OsString,
    log: OsString,
    listen: String,
    device: String,
    public: String,
    public_url: String,
    no_tunnel: bool,
}

/// Go's remoteURL: an HTTPS origin with no credentials, path, query or fragment. It follows
/// `url.Parse` where it matters here (what it refuses, what it accepts and how it prints the
/// origin back) rather than the url crate, which normalises ports and hosts Go leaves alone.
fn origin(value: &str) -> Result<String> {
    const PARSE: &str = "-public-url must be an HTTPS origin";
    const SHAPE: &str =
        "-public-url must be an HTTPS origin without credentials, path, query or fragment";
    if value.bytes().any(|byte| byte < b' ' || byte == 0x7f) {
        return Err(PARSE.into());
    }
    // The scheme: a letter, then letters, digits, plus, minus or dot, up to a colon.
    let scheme_end = value
        .find(|c: char| !(c.is_ascii_alphanumeric() || "+-.".contains(c)))
        .filter(|&at| {
            at > 0 && value.as_bytes()[0].is_ascii_alphabetic() && value[at..].starts_with(':')
        });
    let Some(end) = scheme_end else {
        // No scheme: a colon in the first path segment is Go's parse error.
        let first = value.split(['/', '?', '#']).next().unwrap_or_default();
        return Err(if first.contains(':') { PARSE } else { SHAPE }.into());
    };
    let scheme = value[..end].to_ascii_lowercase();
    let rest = &value[end + 1..];
    // Go cuts the fragment, then the query, then reads the authority up to a slash.
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (rest, query) = match rest.split_once('?') {
        Some((rest, query)) => (rest, Some(query)),
        None => (rest, None),
    };
    let Some(after) = rest.strip_prefix("//") else {
        return Err(SHAPE.into());
    };
    let (authority, path) = after.split_at(after.find('/').unwrap_or(after.len()));
    let (user, host) = match authority.rfind('@') {
        Some(at) => (true, &authority[at + 1..]),
        None => (false, authority),
    };
    let (name, port) = if let Some(inner) = host.strip_prefix('[') {
        let close = inner.find(']').ok_or(PARSE)?;
        (&host[..close + 2], &inner[close + 1..])
    } else {
        match host.rfind(':') {
            Some(at) => (&host[..at], &host[at..]),
            None => (host, ""),
        }
    };
    if !(port.is_empty() || port.starts_with(':') && port[1..].bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(PARSE.into());
    }
    // Host characters: Go refuses what it would have to escape, other than non-ASCII.
    let mut decoded = Vec::new();
    let bytes = host.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        if byte == b'%' {
            let digits = host
                .get(at + 1..at + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            decoded.push(digits.ok_or(PARSE)?);
            at += 3;
            continue;
        }
        if byte < 0x80
            && !(byte.is_ascii_alphanumeric() || b"!$&'()*+,;=:[]<>\"-_.~".contains(&byte))
        {
            return Err(PARSE.into());
        }
        decoded.push(byte);
        at += 1;
    }
    let bare = matches!(path, "" | "/") && query.is_none();
    if scheme != "https" || name.is_empty() || user || !bare || !fragment.is_empty() {
        return Err(SHAPE.into());
    }
    // Go prints the host back escaped for a host: ASCII it accepts stays, the rest is %XX.
    let mut printed = String::from("https://");
    for byte in decoded {
        if byte.is_ascii_alphanumeric() || b"!$&'()*+,;=:[]<>\"-_.~".contains(&byte) {
            printed.push(char::from(byte));
        } else {
            printed.push_str(&format!("%{byte:02X}"));
        }
    }
    Ok(printed)
}

/// Go's privateIP: a LAN or link-local address.
fn private(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
        std::net::IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

/// A bundled Octet runtime beside this binary serves the roster, as Go's embedded
/// one does.
fn bundled_worker() -> Option<OsString> {
    let binary = env::current_exe().ok()?;
    let candidate = binary
        .parent()?
        .join(format!("polymux-runtime{}", env::consts::EXE_SUFFIX));
    candidate.is_file().then(|| candidate.into_os_string())
}

/// Advertises the device listener over Bonjour, as Go does for a LAN bind.
#[cfg(target_os = "macos")]
fn advertisement(
    mdns: bool,
    device: Option<SocketAddr>,
    server_id: &str,
    log: &mut std::fs::File,
) -> Result<Option<Advertisement>> {
    let Some(device) = device else {
        return Ok(None);
    };
    if !mdns || device.ip().to_canonical().is_loopback() {
        return Ok(None);
    }
    if crate::lan::advertised_ips(device.ip(), crate::lan::lan_addrs()).is_empty() {
        let message = "level=INFO msg=\"Bonjour advertisement skipped: no eligible IP addresses\"";
        let line = crate::stamped(&message);
        eprintln!("{line}");
        writeln!(log, "{line}")?;
        return Ok(None);
    }
    let text = format!("k={server_id}");
    // Evals that run a server beside a real one need an instance name no other host holds.
    let instance = match env::var("POLYMUX_BONJOUR_INSTANCE") {
        Ok(name)
            if !name.is_empty()
                && env::var("POLYMUX_KEYCHAIN_BACKEND").as_deref() == Ok("file") =>
        {
            name
        }
        _ => match hostname() {
            Some(host) => instance_for(&host),
            None => {
                let message = "level=WARN msg=\"Bonjour advertisement unavailable\" error=\"bonjour hostname: hostname unavailable\"";
                let line = crate::stamped(&message);
                eprintln!("{line}");
                writeln!(log, "{line}")?;
                return Ok(None);
            }
        },
    };
    let child = tokio::process::Command::new("/usr/bin/dns-sd")
        .args([
            "-R",
            &instance,
            "_polymux._tcp",
            "local.",
            &device.port().to_string(),
            &text,
            "v=1",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match child {
        Ok(child) => Ok(Some(Advertisement(child))),
        Err(error) => {
            let message =
                format!("level=WARN msg=\"Bonjour advertisement unavailable\" error={error:?}");
            let line = crate::stamped(&message);
            eprintln!("{line}");
            writeln!(log, "{line}")?;
            Ok(None)
        }
    }
}

/// Ends the advertisement when the server stops.
#[cfg(target_os = "macos")]
struct Advertisement(tokio::process::Child);

#[cfg(target_os = "macos")]
impl Drop for Advertisement {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
    }
}

/// Go's instanceName: this host's name without its domain.
#[cfg(target_os = "macos")]
fn instance_for(hostname: &str) -> String {
    let name = hostname.strip_suffix(".local").unwrap_or(hostname);
    let label = name.split('.').next().unwrap_or_default();
    if label.is_empty() {
        "Polymux".to_owned()
    } else {
        label.to_owned()
    }
}

/// This host's name as `os.Hostname` reads it, or nothing when the system won't say.
#[cfg(target_os = "macos")]
fn hostname() -> Option<String> {
    crate::sys::hostname()
}

/// Go's `device.Identity` host: what a paired device dials, and therefore what
/// the certificate must name. Go substitutes the discovered LAN address when the
/// listener is unspecified, and so does this.
pub(crate) fn device_host(device: Option<SocketAddr>) -> String {
    let Some(address) = device else {
        return "127.0.0.1".to_owned();
    };
    let ip = address.ip();
    if ip.is_unspecified() {
        // Go prints the address without an interface zone, which a certificate SAN lacks.
        return crate::lan::lan_host()
            .split('%')
            .next()
            .unwrap_or_default()
            .to_owned();
    }
    // `Ipv4Addr` and `Ipv6Addr` never carry an interface zone, so the address
    // already reads as a certificate SAN should.
    ip.to_string()
}

pub(crate) fn retirement(data: &Path) -> Result<PathBuf> {
    let mut name = data
        .file_name()
        .ok_or("missing data directory name")?
        .to_owned();
    name.push(".retired");
    Ok(data.with_file_name(name))
}

fn check_retirement(data: &Path) -> Result<()> {
    match retirement(data)?.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
        Ok(_) => Err("this server moved; explicitly install a new server to start here".into()),
    }
}

fn guard_retirement(data: &Path) -> Result<()> {
    let marker = retirement(data)?;
    let mut guard = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&marker)?;
    guard.write_all(&fs::read(data.join(".move-unknown"))?)?;
    guard.sync_all()?;
    crate::sys::sync_dir(marker.parent().ok_or("missing retirement parent")?)?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    static TAKEOVER_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) async fn run(args: impl Iterator<Item = OsString>) -> Result<()> {
    let Some(config) = Config::parse(args)? else {
        return Ok(());
    };
    check_retirement(&config.data)?;
    let bound_update = match env::var(crate::maintenance::UPDATE_ENV) {
        Err(env::VarError::NotPresent) => None,
        result => Some(result?),
    };
    if bound_update.is_some()
        && (!cfg!(target_os = "macos")
            || config.worker.is_none()
            || !config.import_pig
            || env::var("POLYMUX_RUST_HOST_FIXTURE").as_deref() != Ok("1"))
    {
        return Err("a bound activation requires the disposable macOS app updater".into());
    }
    #[cfg(target_os = "linux")]
    let discovery = provider::discovery::Target::configured(config.first_bot.is_some())?;
    let prompt_receipt = env::var("POLYMUX_TEST_PROMPT_RECEIPT").as_deref() == Ok("1");
    if prompt_receipt && config.worker.is_none() {
        return Err("prompt checkpoint fixture requires one direct worker".into());
    }
    let stop_request = crate::sys::stop_requests()?;
    tokio::pin!(stop_request);
    if !config.production
        && (config.first_bot.is_some()
            || config.multi.is_some()
            || config.roster.is_some()
            || bound_update.is_some()
            || prompt_receipt)
    {
        first_bot::check_data(&config.data)?;
        if config
            .data
            .symlink_metadata()
            .is_ok_and(|info| info.is_symlink())
        {
            return Err("disposable Octet mode refuses a linked profile".into());
        }
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config.data)?;
    let data = crate::sys::canonicalize(&config.data)?;
    if !config.production
        && (config.first_bot.is_some()
            || config.multi.is_some()
            || config.roster.is_some()
            || bound_update.is_some()
            || prompt_receipt)
    {
        first_bot::check_data(&data)?;
    }
    let mut move_lock = lock(&data.join(".move.lock"), "this server is moving")?;
    let mut _server_lock = lock(
        &data.join(".server.lock"),
        "another Polymux process owns this data directory",
    )?;
    check_retirement(&data)?;
    let can_repair = prompt_receipt && bound_update.is_none();
    if !can_repair {
        crate::octet::prompt::require_clear(&data)?;
    }
    let maintenance_marker = data.join("maintenance");
    let octet = config.worker.is_some()
        || config.first_bot.is_some()
        || config.multi.is_some()
        || config.roster.is_some();
    let mut unsupported = vec![data.join(".move-unknown")];
    if !octet && !config.production {
        unsupported.extend([
            maintenance_marker.clone(),
            data.join(".ready"),
            data.join(".relocated"),
            network_api::incoming_dir(&data),
        ]);
    }
    for marker in unsupported {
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
    let takeover = octet || config.production;
    if takeover && bound_update.is_none() {
        mover::recover(&data)?;
    }
    if takeover && let Some((moving, server)) = mover::activate(&data, &config.data)? {
        move_lock = moving;
        _server_lock = server;
        crate::octet::prompt::require_clear(&data)?;
    }
    let maintenance = if takeover {
        Some(Maintenance::open(maintenance_marker, bound_update)?)
    } else {
        None
    };
    if can_repair {
        if maintenance.as_ref().is_some_and(Maintenance::sealed) {
            crate::octet::prompt::require_clear(&data)?;
        } else {
            crate::octet::prompt::recover_stopped(&data)?;
        }
    }
    drop(move_lock);
    #[cfg(test)]
    if TAKEOVER_TEST.get() {
        assert!(maintenance.as_ref().is_some_and(Maintenance::running));
        Store::open_locked(&data.join("polymux.db")).map_err(|err| err.to_string())?;
        return mover::finish_copy(&data);
    }
    let listener = TcpListener::bind(config.listen).await?;
    let address = listener.local_addr()?;
    let device = if let Some(address) = config.device {
        Some(TcpListener::bind(address).await?)
    } else {
        None
    };
    let public = match (config.device, config.public) {
        (_, Some(address)) => Some(TcpListener::bind(address).await?),
        (Some(_), None) => Some(match TcpListener::bind("127.0.0.1:7341").await {
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                TcpListener::bind("127.0.0.1:0").await?
            }
            result => result?,
        }),
        _ => None,
    };
    let (tunnel, sidecar) = if let Some(binary) = config.tunnel {
        let target = public
            .as_ref()
            .ok_or("expected tunnel origin listener")?
            .local_addr()?;
        let (tunnel, sidecar) = Tunnel::open(&data, binary, target)?;
        (Some(tunnel), Some(sidecar))
    } else {
        (None, None)
    };
    let mut log = open_log(&config.log)?;
    let db = data.join("polymux.db");
    let mut store = Store::open_locked(&db).map_err(|err| err.to_string())?;
    store.adopt_agents().map_err(|err| err.to_string())?;
    if maintenance.as_ref().is_some_and(Maintenance::sealed) && !store.check_maintenance_seal()? {
        return Err(
            "maintenance marker has unfinished running work; refusing sealed startup".into(),
        );
    }
    // Keychain accounts use the configured path; Linux opens files in the locked profile.
    let key_root = if cfg!(target_os = "linux") {
        &data
    } else {
        &config.data
    };
    let settings = settings::Settings::open(&data, key_root.join("provider-keys"))
        .map_err(|err| err.to_string())?;
    provider::migrate::run(&mut store, &settings);
    first_bot::seed_default(&mut store, config.production)?;
    let first = match config.first_bot {
        Some(worker) => Some(first_bot::FirstBot::open(&db, worker, &mut store, &settings).await?),
        None => None,
    };
    let mut runtimes = if let Some((worker, agent)) = config.worker {
        store.check_text_worker(&agent).map_err(
            |_| "serve Octet requires a registered direct agent and supported pending work",
        )?;
        let model = crate::model::Model::load(&data, || {
            crate::model::Model::registered(&data, &settings.key_dir, &store, &agent)
        })?;
        // The single-worker fixture seeds only an agent profile, as Go's
        // agents.json does, so a missing definition falls back to a tool-free one.
        let definition = match store.stored_definition(&agent)? {
            Some(definition) => definition,
            None => {
                let registered = store
                    .agents()?
                    .into_iter()
                    .find(|registered| registered.id() == agent)
                    .ok_or("missing registered agent")?;
                polymux_store::StoredDefinition::for_agent(registered, &[])
            }
        };
        let mut runtime = Runtime::for_serve(&db, worker, model, &definition)?;
        runtime.prompt_receipt = prompt_receipt.then(|| data.clone());
        runtime
            .check_session(&store, &agent, config.import_pig)
            .await?;
        store.reset_presence(&agent)?;
        store.recover()?;
        vec![(runtime, Arc::<str>::from(agent))]
    } else if let Some((worker, agents)) = config.multi {
        multi_bot::prepare(
            &db,
            &mut store,
            &settings,
            worker,
            agents,
            config.import_pig,
        )
        .await?
    } else {
        Vec::new()
    };
    let roster = match config.roster {
        Some(worker) => Some(Arc::new(
            roster::Roster::open(&db, worker, &mut store).await?,
        )),
        None => None,
    };
    let turns = Arc::new(Turns::default());
    for (runtime, _) in runtimes.iter_mut() {
        runtime.turns = turns.clone();
    }
    let devices = data.join("devices");
    // Go names the device identity after the address a device dials.
    let host = device_host(config.device);
    let mut pairs = DeviceStore::provision(&devices, || tls::issue(&host))?;
    // Validate the existing identity even when no TLS listener is running.
    let (cert, key) = pairs.identity()?;
    let tls = tls::open(&cert, &key)?;
    let owner = pairs.local_token(&devices)?;
    let owner_id = pairs
        .authenticate(owner.as_bytes())?
        .ok_or("missing active owner credential")?
        .id;
    let auth = Auth::with_store(pairs);
    let server_id = link_id(&data)?;
    let proof_key = hmac::Key::new(hmac::HMAC_SHA256, owner.as_bytes());
    let secrets = Arc::new(Mutex::new(
        CredentialStore::open(&store, &data.join("credentials")).map_err(|err| err.to_string())?,
    ));
    let readers = Arc::new(Readers::open(&db, crate::READERS).map_err(|err| err.to_string())?);
    let state = Arc::new(Mutex::new(store));
    let vault = Arc::new(vault_api::open(&data, key_root));
    let publish = plugin_service::Publish {
        api: public
            .as_ref()
            .and_then(|socket| socket.local_addr().ok())
            .map(|addr| addr.to_string())
            .unwrap_or_default(),
        device: device
            .as_ref()
            .and_then(|socket| socket.local_addr().ok())
            .map(|addr| addr.to_string())
            .unwrap_or_default(),
        clients: Some(auth.clone()),
    };
    let plugins = plugin_service::PluginHost::new(state.clone(), &data, publish);
    plugins_api::startup(&state, &data, &plugins);
    plugin_events::start(state.clone(), plugins.clone());
    let settings_file = data.join("settings.json");
    channel_api::start(
        state.clone(),
        plugins.clone(),
        Arc::new(move || channel_api::retention(&settings_file)),
        data.clone(),
    );
    let (shutdown, stop) = watch::channel(false);
    // A move that landed stops this server, as Go's config.Exit does.
    let (exit, mut exiting) = watch::channel(Exit::Stop);
    let mut connections = JoinSet::new();
    let mut workers = JoinSet::new();
    let agents: Vec<_> = runtimes.iter().map(|(_, agent)| agent.clone()).collect();
    let (sweep_wake, sweep_idle) = tokio::sync::mpsc::channel(1);
    // Only a runtime that runs commands needs a secret environment: the proxy for
    // web requests carries the bot's bindings, and commands reach it through env.
    let runs_commands = roster.is_some() || first.is_some() || !agents.is_empty();
    let proxy = if runs_commands {
        start_proxy(&data, &state, &secrets, &vault).await
    } else {
        None
    };
    let ssh = if runs_commands {
        start_ssh(&state, &secrets)
    } else {
        None
    };
    let push = crate::push::from_env()?;
    // Go refuses to serve when the configured embedding server cannot start.
    let search = crate::embed::start().await?;
    let http = Arc::new(Http {
        state,
        readers,
        attachments: attachment::Files::new(&data)?,
        drafts: draft::Files::new(&data)?,
        #[cfg(target_os = "linux")]
        discovery,
        settings,
        auth,
        owner_id,
        server_id,
        key: proof_key,
        port: address.port(),
        agents,
        first,
        dynamic: roster.is_some(),
        clients: Clients::default(),
        admission: stop.clone(),
        maintenance,
        pairing: device.is_some(),
        tunnel,
        local_origin: format!("http://{address}"),
        public_url: config.public_url.clone(),
        public_origin: public
            .as_ref()
            .map(|socket| socket.local_addr())
            .transpose()?
            .map(|address| format!("http://{address}")),
        turns,
        settle: prompt_receipt.then(|| data.clone()),
        data: data.clone(),
        sweep_wake,
        move_key: Mutex::new(None),
        staged: Mutex::new(None),
        secrets,
        vault,
        vault_jobs: Arc::default(),
        voice_seen: Mutex::new(std::collections::HashSet::new()),
        plugins,
        logins: Arc::new(provider::login::LoginManager::default()),
        proxy,
        ssh,
        push,
        voices: voice::Voices::default(),
        roster: roster.clone(),
        moving: Mutex::new(None),
        exit,
        search,
    });
    for (mut runtime, agent) in runtimes {
        runtime.tools = http.tools_access();
        runtime.admission = http.maintenance.as_ref().map(Maintenance::changes);
        runtime.shell = http.shell_env();
        workers.spawn(work(runtime, http.clone(), agent, stop.clone()));
    }
    if let Some(roster) = roster {
        roster.set_tools(http.tools_access());
        if let Some(maintenance) = &http.maintenance {
            roster.set_admission(maintenance.changes());
        }
        workers.spawn(roster.run(http.clone(), stop.clone()));
    }
    if http.first.is_some() {
        if let Some(first) = &http.first {
            first.set_shell(http.shell_env());
            if let Some(maintenance) = &http.maintenance {
                first.set_admission(maintenance.changes());
            }
        }
        workers.spawn(first_bot::FirstBot::run(http.clone(), stop.clone()));
    }
    if let Some(sidecar) = sidecar {
        let stop = stop.clone();
        workers.spawn(async move {
            sidecar.run(stop).await;
            Ok(())
        });
    }
    {
        // Go schedules due routines and reviews every 15s (when live) and prunes notices hourly.
        let http = http.clone();
        let mut stop = stop.clone();
        workers.spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
            tick.tick().await;
            let mut pruned: Option<std::time::Instant> = None;
            loop {
                let run_tick = |state: &State, pruned: &mut Option<std::time::Instant>| {
                    if http.dynamic {
                        let _ = state.lock().unwrap().schedule_tasks();
                        let _ = state.lock().unwrap().schedule();
                    }
                    if pruned.is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(3600))
                    {
                        *pruned = Some(std::time::Instant::now());
                        let _ = state.lock().unwrap().prune_notices();
                    }
                };
                if let Some(m) = &http.maintenance {
                    let _ = m.claim(|| {
                        run_tick(&http.state, &mut pruned);
                        Ok::<Option<()>, rusqlite::Error>(None)
                    });
                } else {
                    run_tick(&http.state, &mut pruned);
                }
                tokio::select! {
                    _ = stop.wait_for(|stopped| *stopped) => return Ok(()),
                    _ = tick.tick() => {}
                }
            }
        });
    }
    if http.push.is_some() {
        // Go sends queued notifications every two seconds while admitted.
        let http = http.clone();
        let stop = stop.clone();
        workers.spawn(notices::deliver(http, stop));
    }
    {
        // Go sweeps failed deletions at startup, on each wake, and thirty seconds after a pass.
        let state = http.state.clone();
        let data = data.clone();
        let stop = stop.clone();
        workers.spawn(async move {
            crate::sweep::run(state, data, stop, sweep_idle).await;
            Ok(())
        });
    }
    if http.dynamic {
        // Go polls HTTP content watches every 15s when routines are live.
        let http = http.clone();
        let stop = stop.clone();
        workers.spawn(async move { watches::run(http, stop).await });
    }
    {
        // Go finishes pending media jobs in the background, now and every ten seconds.
        let env = crate::generate::Env {
            data: data.clone(),
            secrets: Some(http.secrets.clone()),
            state: http.state.clone(),
        };
        let stop = stop.clone();
        workers.spawn(async move {
            crate::generate::run(env, stop).await;
            Ok(())
        });
    }
    {
        // Go feeds finished messages into the keyword corpus once a second.
        let http = http.clone();
        let stop = stop.clone();
        workers.spawn(async move {
            crate::indexer::run(http, stop).await;
            Ok(())
        });
    }
    if takeover && data.join(".relocated").try_exists()? {
        let http = http.clone();
        let mut stop = stop.clone();
        workers.spawn(async move {
            tokio::select! {
                _ = stop.changed() => {},
                _ = network_api::announce(&http) => {},
            }
            // A finished worker stops the server; stay attached until shutdown.
            if !*stop.borrow() {
                let _ = stop.changed().await;
            }
            Ok(())
        });
    }
    let mode = if octet { "octet" } else { "bootstrap" };
    let message = format!(
        "level=INFO msg=\"Polymux is listening\" address={address} data={data:?} mode={mode}"
    );
    let line = crate::stamped(&message);
    eprintln!("{line}");
    writeln!(log, "{line}")?;
    for (lane, socket) in [("device TLS", &device), ("public HTTP", &public)] {
        if let Some(socket) = socket {
            let message = format!(
                "level=INFO msg=\"Polymux {lane} listener ready\" address={}",
                socket.local_addr()?
            );
            let line = crate::stamped(&message);
            eprintln!("{line}");
            writeln!(log, "{line}")?;
        }
    }
    #[cfg(target_os = "macos")]
    let _advertisement = advertisement(config.mdns, config.device, &http.server_id, &mut log)?;
    if takeover {
        mover::finish_copy(&data)?;
    }
    let result: Result<()> = loop {
        tokio::select! {
            biased;
            _ = &mut stop_request => break Ok(()),
            _ = exiting.changed() => break Ok(()),
            ended = workers.join_next(), if !workers.is_empty() => {
                break ended.expect("worker was present").map_err(Box::<dyn Error + Send + Sync>::from).and_then(|result| result);
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
            next = accept(&listener, &device, &public) => {
                let (socket, peer, lane) = match next {
                    Ok(next) => next,
                    Err(err) => break Err(err.into()),
                };
                if lane != Lane::Device && !peer.ip().to_canonical().is_loopback() {
                    continue;
                }
                let mut stop = stop.clone();
                let http = http.clone();
                let tls = tls.clone();
                connections.spawn(async move {
                    if lane == Lane::Device {
                        let handshake = tokio::select! {
                            biased;
                            _ = stop.changed() => return,
                            result = tokio::time::timeout(Duration::from_secs(5), tls.accept(socket)) => result,
                        };
                        if let Ok(Ok(socket)) = handshake {
                            connection(socket, http, lane, stop).await;
                        }
                    } else {
                        connection(socket, http, lane, stop).await;
                    }
                });
            }
        }
    };
    drop(listener);
    drop(device);
    if let Some(first) = &http.first {
        first.stop(&shutdown);
    } else {
        shutdown.send_replace(true);
    }
    http.logins.cancel_all();
    http.plugins.stop_all().await;
    match tokio::time::timeout(GRACE, async {
        tokio::join!(
            async { while connections.join_next().await.is_some() {} },
            async {
                while let Some(worker) = workers.join_next().await {
                    worker??;
                }
                Ok::<(), Box<dyn Error + Send + Sync>>(())
            },
        )
        .1
    })
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            tokio::join!(connections.shutdown(), workers.shutdown());
            writeln!(
                log,
                "level=WARN msg=\"closing connections or jobs still open at shutdown\""
            )?;
        }
    }
    crate::octet::close_connections().await;
    crate::embed::stop().await;
    drop(public);
    if matches!(*exiting.borrow(), Exit::Retire) {
        drop(http);
        guard_retirement(&data)?;
        #[cfg(target_os = "macos")]
        crate::host::retire(&data)?;
        #[cfg(not(target_os = "macos"))]
        {
            let mut aside = data.as_os_str().to_owned();
            aside.push(format!(".moved-{}", polymux_store::new_id()));
            fs::rename(&data, PathBuf::from(aside))?;
            crate::sys::sync_dir(data.parent().ok_or("missing retirement parent")?)?;
            #[cfg(windows)]
            crate::host::retire()?;
        }
    }
    result?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Exit {
    Stop,
    Retire,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Local,
    Device,
    Public,
}

async fn accept(
    local: &TcpListener,
    device: &Option<TcpListener>,
    public: &Option<TcpListener>,
) -> io::Result<(TcpStream, SocketAddr, Lane)> {
    async fn optional(socket: &Option<TcpListener>) -> io::Result<(TcpStream, SocketAddr)> {
        match socket {
            Some(socket) => socket.accept().await,
            None => std::future::pending().await,
        }
    }
    tokio::select! {
        result = local.accept() => result.map(|(socket, peer)| (socket, peer, Lane::Local)),
        result = optional(device) => result.map(|(socket, peer)| (socket, peer, Lane::Device)),
        result = optional(public) => result.map(|(socket, peer)| (socket, peer, Lane::Public)),
    }
}

async fn connection<T: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    socket: T,
    http: Arc<Http>,
    lane: Lane,
    mut stop: watch::Receiver<bool>,
) {
    let service = service_fn(move |req| {
        let http = http.clone();
        async move { Ok::<_, Infallible>(http.request(req, lane).await) }
    });
    let conn = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .serve_connection(TokioIo::new(socket), service)
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        _ = &mut conn => {}
        _ = stop.changed() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
    }
}

pub(crate) fn not_found() -> Response<Body> {
    response(
        StatusCode::NOT_FOUND,
        "text/plain; charset=utf-8",
        full("404 page not found\n"),
    )
}

async fn work(
    mut runtime: Runtime,
    http: Arc<Http>,
    agent: Arc<str>,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let maintenance = http
        .maintenance
        .as_ref()
        .expect("foreground worker needs admission");
    let mut changes = maintenance.changes();
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        let wake = http.state.lock().unwrap().job_queued(&agent);
        let Some((job, _permit)) = maintenance.claim(|| {
            let store = http.state.lock().unwrap();
            runtime.publish_migration(&store, &agent)?;
            match store.job(&agent) {
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                result => result.map(Some),
            }
        })?
        else {
            tokio::select! {
                biased;
                _ = stop.changed() => return Ok(()),
                _ = changes.changed() => {}
                _ = wake.notified() => {}
            }
            continue;
        };
        runtime
            .execute(
                http.state.clone(),
                &agent,
                &job,
                &http.clients,
                Some(&http.auth),
            )
            .await?;
    }
}

fn lock(path: &Path, busy: &'static str) -> Result<File> {
    let mut options = OpenOptions::new();
    let file = options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600);
    let file = crate::sys::open(file, path, crate::sys::O_NOFOLLOW)?;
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
    let folder = crate::sys::open(
        OpenOptions::new().read(true),
        dir,
        crate::sys::O_NOFOLLOW | crate::sys::O_DIRECTORY,
    )?;
    crate::sys::set_file_mode(&folder, 0o700)?;
    let path = dir.join("server.log");
    let open = || {
        crate::sys::open(
            OpenOptions::new().append(true).create(true).mode(0o600),
            &path,
            crate::sys::O_NOFOLLOW,
        )
    };
    let mut file = open()?;
    if file.metadata()?.len() > 10 << 20 {
        fs::rename(&path, dir.join("server.log.1"))?;
        file = open()?;
    }
    crate::sys::set_file_mode(&file, 0o600)?;
    Ok(file)
}

// Go's link.LoadIdentity and link.Fingerprint: the server keeps a stable
// Ed25519 identity whose fingerprint is the ID the whole network knows it by.
fn link_id(data: &Path) -> std::result::Result<String, Box<dyn Error + Send + Sync>> {
    let path = data.join("devices").join("identity.ed25519");
    let key = match fs::read(&path) {
        Ok(key) => key,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            use ring::{
                rand::SecureRandom,
                signature::{Ed25519KeyPair, KeyPair},
            };
            let corrupt = || "couldn't create the server identity".to_owned();
            let mut seed = [0u8; 32];
            ring::rand::SystemRandom::new()
                .fill(&mut seed)
                .map_err(|_| corrupt())?;
            let pair = Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|_| corrupt())?;
            // Go stores the seed and public key back to back.
            let mut key = seed.to_vec();
            key.extend_from_slice(pair.public_key().as_ref());
            fs::write(&path, &key)?;
            crate::sys::set_mode(&path, 0o600)?;
            key
        }
        Err(err) => return Err(err.into()),
    };
    if key.len() != 64 {
        return Err("the server identity key is corrupt".into());
    }
    let public = &key[32..];
    // Go refuses a stored key whose halves disagree.
    ring::signature::Ed25519KeyPair::from_seed_and_public_key(&key[..32], public)
        .map_err(|_| "the server identity key is corrupt")?;
    let sum = ring::digest::digest(&ring::digest::SHA256, public);
    Ok(URL_SAFE_NO_PAD.encode(sum.as_ref())[..16].to_owned())
}

/// Starts the loopback proxy that fills secret references for a bot's commands
/// and redacts them from what comes back.
async fn start_proxy(
    data: &Path,
    state: &State,
    secrets: &Arc<Mutex<CredentialStore>>,
    vault: &Arc<Mutex<polymux_vault::Store>>,
) -> Option<Arc<crate::proxy::Proxy>> {
    let fill: crate::proxy::Fill = {
        let state = state.clone();
        let secrets = Arc::clone(secrets);
        let vault = Arc::clone(vault);
        Arc::new(move |owner: &str, target: &str, text: &str, escape| {
            let mut filler = crate::octet::tools::Filler::new(
                owner.to_owned(),
                target,
                &state,
                &secrets,
                &vault,
            );
            let filled = filler.fill_lenient(text, escape);
            (filled, filler.values())
        })
    };
    let bound: crate::proxy::Bound = {
        let state = state.clone();
        let secrets = Arc::clone(secrets);
        let vault = Arc::clone(vault);
        Arc::new(move |owner: &str, origin: &str| {
            let listed = {
                let store = state.lock().unwrap();
                secrets.lock().unwrap().list(&store, owner)
            };
            if listed.iter().any(|credential| credential.allows(origin)) {
                return true;
            }
            vault
                .lock()
                .unwrap()
                .list()
                .is_ok_and(|items| items.iter().any(|item| item.origin == origin))
        })
    };
    match crate::proxy::Proxy::start(&data.join("proxy"), fill, bound).await {
        Ok(proxy) => Some(proxy),
        Err(error) => {
            log!("level=WARN msg=\"secret proxy unavailable\" error={error:?}");
            None
        }
    }
}

/// Serves each bot's saved SSH keys on a socket its commands reach.
fn start_ssh(
    state: &State,
    secrets: &Arc<Mutex<CredentialStore>>,
) -> Option<Arc<crate::sshagent::Agent>> {
    let keys: crate::sshagent::Keys = {
        let state = state.clone();
        let secrets = Arc::clone(secrets);
        Arc::new(move |owner: &str| {
            let listed = {
                let store = state.lock().unwrap();
                secrets.lock().unwrap().list(&store, owner)
            };
            listed
                .iter()
                .filter(|credential| credential.is_ssh())
                .filter_map(|credential| {
                    crate::sshagent::parse_private_key(&credential.value)
                        .map(|key| key.named(&credential.name))
                })
                .collect()
        })
    };
    match crate::sshagent::Agent::start(keys) {
        Ok(agent) => Some(Arc::new(agent)),
        Err(error) => {
            log!("level=WARN msg=\"SSH key agent unavailable\" error={error:?}");
            None
        }
    }
}

pub(crate) struct Http {
    pub(crate) state: State,
    /// Read-only connections for plain reads (`crate::route`).
    readers: Arc<Readers>,
    attachments: attachment::Files,
    drafts: draft::Files,
    #[cfg(target_os = "linux")]
    discovery: Option<provider::discovery::Target>,
    settings: settings::Settings,
    auth: Auth,
    owner_id: String,
    server_id: String,
    key: hmac::Key,
    port: u16,
    agents: Vec<Arc<str>>,
    first: Option<first_bot::FirstBot>,
    /// Every stored bot has an actor, so turn routes accept any of them.
    dynamic: bool,
    clients: Clients,
    admission: watch::Receiver<bool>,
    pub(crate) maintenance: Option<Maintenance>,
    pairing: bool,
    tunnel: Option<Tunnel>,
    local_origin: String,
    public_origin: Option<String>,
    /// Go's `Config.PublicURL`: where invites point when no transport takes precedence.
    public_url: Option<String>,
    turns: Arc<Turns>,
    settle: Option<PathBuf>,
    data: PathBuf,
    sweep_wake: tokio::sync::mpsc::Sender<()>,
    move_key: Mutex<Option<ring::agreement::EphemeralPrivateKey>>,
    staged: Mutex<Option<mover::Stage>>,
    secrets: Arc<Mutex<CredentialStore>>,
    vault: Arc<Mutex<polymux_vault::Store>>,
    /// Passkey jobs and the deferred tools each bot has loaded, shared by every turn.
    vault_jobs: Arc<crate::octet::tools::Jobs>,
    voice_seen: Mutex<std::collections::HashSet<String>>,
    plugins: Arc<plugin_service::PluginHost>,
    logins: Arc<provider::login::LoginManager>,
    /// The secret proxy a bot's commands send web traffic through.
    proxy: Option<Arc<crate::proxy::Proxy>>,
    /// The agent holding a bot's SSH keys, which its commands sign with.
    ssh: Option<Arc<crate::sshagent::Agent>>,
    /// Apple push delivery, present when a signing key was configured.
    push: Option<Arc<crate::push::Sender>>,
    /// The private consultations in flight, which a deleted bot stops.
    voices: voice::Voices,
    /// The roster's actor factory, which a private consultation builds from.
    roster: Option<Arc<roster::Roster>>,
    /// Where this server is moving to, while a move is under way.
    moving: Mutex<Option<mover::Moving>>,
    /// Stops the server once a move has landed, as Go's `config.Exit` does.
    exit: watch::Sender<Exit>,
    /// The semantic search backend, keyword-only when none is configured.
    pub(crate) search: crate::embed::Backend,
}

/// One background job counted as active work, as Go's `admission.fork`.
struct Fork(Arc<Http>);

impl Drop for Fork {
    fn drop(&mut self) {
        if let Some(maintenance) = &self.0.maintenance {
            maintenance.done();
        }
    }
}

impl crate::octet::tools::Host for Http {
    fn fork(self: Arc<Self>) -> Box<dyn Send> {
        if let Some(maintenance) = &self.maintenance {
            maintenance.fork();
        }
        Box::new(Fork(self))
    }

    fn stopped(&self) -> watch::Receiver<bool> {
        self.admission.clone()
    }
}

impl Http {
    /// The secret and vault stores a roster turn's tools reference.
    fn tools_access(self: &Arc<Self>) -> crate::octet::tools::Access {
        crate::octet::tools::Access::new(
            self.state.clone(),
            self.secrets.clone(),
            self.vault.clone(),
        )
        .with_host(self.clone())
        .with_jobs(self.vault_jobs.clone())
    }

    /// The proxy token and SSH socket a bot's commands run with.
    fn shell_env(&self) -> crate::octet::tools::workspace::ShellEnv {
        crate::octet::tools::workspace::ShellEnv::new(self.proxy.clone(), self.ssh.clone())
    }

    /// Go's `pickInvite`: an explicit transport wins; otherwise the public URL, then the
    /// first ready plugin; `None` leaves the direct address with its tunnel ticket.
    async fn pick_invite(&self) -> Option<String> {
        let preference = self.settings.store.snapshot().transport;
        let public = self.public_url.clone();
        if preference == "iroh" {
            return None;
        }
        if preference == "public" {
            if let Some(url) = public {
                return Some(url);
            }
        }
        // Go asks the plugins for their transports first; the answer matters only when
        // the public URL does not already settle it.
        if preference.is_empty() || preference == "public" {
            if public.is_some() {
                return public;
            }
        }
        let transports = plugins_api::ready_transports(&self.state, &self.plugins)
            .await
            .unwrap_or_default();
        let ready = |transport: &plugin_service::Transport| {
            transport.state == "ready" && !transport.api.is_empty()
        };
        if !preference.is_empty() && preference != "public" {
            if let Some(found) = transports
                .iter()
                .find(|transport| transport.plugin == preference && ready(transport))
            {
                return Some(found.api.clone());
            }
        }
        if public.is_some() {
            return public;
        }
        transports
            .iter()
            .find(|transport| ready(transport))
            .map(|transport| transport.api.clone())
    }

    fn first_agent(&self) -> Option<Arc<str>> {
        self.first.as_ref().and_then(first_bot::FirstBot::agent)
    }

    async fn request(self: &Arc<Self>, request: Request<Incoming>, lane: Lane) -> Response<Body> {
        if lane == Lane::Device {
            let permit = self.maintenance.as_ref().map(Maintenance::write);
            if matches!(permit, Some(None)) {
                return updating();
            }
            return self.auth.redeem_app(request).await;
        }
        if lane == Lane::Public {
            let path =
                percent_encoding::percent_decode_str(request.uri().path()).decode_utf8_lossy();
            if path == "/local" || path.starts_with("/local/") {
                return not_found();
            }
        }
        if lane == Lane::Local && request.uri().path() == "/local/proof" {
            return proof(&self.key, self.port, request).await;
        }
        if self.pairing
            && request.method() == Method::POST
            && request.uri().path() == "/network/pair"
        {
            let permit = self.maintenance.as_ref().map(Maintenance::write);
            if matches!(permit, Some(None)) {
                return updating();
            }
            return self.auth.pair(request).await;
        }
        let (device, client) = match self.auth.authenticate(&request) {
            Ok(device) => device,
            Err(err) => return err.reply(),
        };
        let invite = self.pairing
            && matches!(*request.method(), Method::GET | Method::HEAD)
            && request.uri().path() == "/network/invite";
        if let Some(maintenance) = &self.maintenance
            && request.uri().path() == "/maintenance"
        {
            return maintenance
                .request(request, device == self.owner_id, &self.state)
                .await;
        }
        let permit = (invite || !matches!(*request.method(), Method::GET | Method::HEAD))
            .then(|| self.maintenance.as_ref().map(Maintenance::write))
            .flatten();
        if matches!(permit, Some(None)) {
            return updating();
        }
        // A channel client reaches only its own routes, uploads, and the chats and attachments its handles link to.
        if let Some(kind) = client.as_deref() {
            if let Some(route) = channel_api::client_route(request.method(), request.uri().path()) {
                let admission = channel_api::Admission {
                    clients: &self.clients,
                    shutdown: Some(&self.admission),
                    draining: self
                        .maintenance
                        .as_ref()
                        .is_some_and(|maintenance| !maintenance.running()),
                    turns: &self.turns,
                    settle: self.settle.as_deref(),
                };
                return channel_api::request(&self.state, kind, route, request, admission).await;
            }
            if request.method() == Method::POST && attachment::upload_path(request.uri().path()) {
                return self
                    .attachments
                    .upload(&self.state, request, &self.admission, Some(kind))
                    .await;
            }
            if !channel_api::may_read(&self.state, kind, request.uri().path()) {
                return not_found();
            }
        } else if let Some((thread, unlink)) =
            channel_api::owner_route(request.method(), request.uri().path())
        {
            return channel_api::owner_request(
                &self.state,
                request.method(),
                &thread,
                unlink,
                request.uri().query(),
            );
        }
        if invite {
            let role = form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
                .find(|(key, _)| key == "role")
                .filter(|(_, value)| value == "peer")
                .map_or("", |_| "peer");
            if let Some(url) = self.pick_invite().await {
                return self.auth.invite(&url, role, None);
            }
            if let Some(tunnel) = self.tunnel.as_ref().filter(|tunnel| tunnel.only) {
                let Some(endpoint) = tunnel.ticket().await else {
                    return fail(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "tunnel_unavailable",
                        "The tunnel is not ready. Try again shortly.",
                    );
                };
                return self
                    .auth
                    .invite(&endpoint.origin, role, Some(&endpoint.ticket));
            }
            let origin = if lane == Lane::Public {
                self.public_origin
                    .as_deref()
                    .expect("public lane has an origin")
            } else {
                &self.local_origin
            };
            // Go's invite: the direct address, with a ticket when the tunnel is ready.
            let ticket = match &self.tunnel {
                Some(tunnel) => tunnel.ticket().await.map(|endpoint| endpoint.ticket),
                None => None,
            };
            return self.auth.invite(origin, role, ticket.as_deref());
        }
        if self.pairing && request.uri().path() == "/redeem" {
            return not_found();
        }
        if (self.maintenance.is_some() || matches!(*request.method(), Method::GET | Method::HEAD))
            && let Some(id) = draft::target(request.uri().path())
        {
            return self
                .drafts
                .request(&self.state, id.into_owned(), request)
                .await;
        }
        if self.maintenance.is_some()
            && let Some(target) = reaction::Target::parse(request.uri().path())
        {
            return target.reply(&self.state, request).await;
        }
        if let Some(first) = &self.first
            && request.method() == Method::POST
            && request.uri().path() == "/agents"
        {
            if lane != Lane::Local || device != self.owner_id {
                return fail(
                    StatusCode::FORBIDDEN,
                    "owner_required",
                    "Only the local owner can create the first bot.",
                );
            }
            return first.create(self, request).await;
        }
        let first_agent = self.first_agent();
        if self.dynamic || !self.agents.is_empty() || first_agent.is_some() {
            if stop::target(request.uri().path()).is_some() {
                if request.method() != Method::POST {
                    return stop::mismatch();
                }
                return stop::post(
                    self.state.clone(),
                    &self.turns,
                    self.settle.as_deref(),
                    request,
                )
                .await;
            }
            if request.method() == Method::POST && attachment::upload_path(request.uri().path()) {
                return self
                    .attachments
                    .upload(&self.state, request, &self.admission, None)
                    .await;
            }
            if admit::matches(&request) {
                let Some(id) = admit::target(&request) else {
                    return admit::missing();
                };
                if !self.dynamic
                    && first_agent.as_deref() != Some(id.as_ref())
                    && !self
                        .agents
                        .iter()
                        .any(|agent| agent.as_ref() == id.as_ref())
                {
                    return admit::missing();
                }
                let id = id.into_owned();
                return admit::post(
                    self.state.clone(),
                    &id,
                    request,
                    Some(&device),
                    &self.clients,
                    Some(&self.admission),
                    self.dynamic,
                    self.maintenance
                        .as_ref()
                        .is_some_and(|maintenance| !maintenance.running()),
                )
                .await;
            }
            if request.uri().path() == "/client" && request.method() == Method::PUT {
                return self.clients.report(&device, request).await;
            }
            if request.method() == Method::POST && request.uri().path().ends_with("/read") {
                return route(self.state.clone(), &self.readers, request).await;
            }
        }
        if request
            .uri()
            .path()
            .strip_prefix('/')
            .is_some_and(|segment| {
                percent_encoding::percent_decode_str(segment).eq(b"settings".iter().copied())
            })
        {
            match *request.method() {
                Method::GET | Method::HEAD => return self.settings.reply().await,
                Method::PATCH if self.maintenance.is_some() => {
                    return self.settings.patch(request).await;
                }
                _ => {}
            }
        }
        if let Some(route) = sidebar::parse(request.uri().path()) {
            let reply = sidebar::reply(
                &self.state,
                &self.turns,
                &self.data,
                &self.sweep_wake,
                &self.voices,
                route,
                request,
            )
            .await;
            return self
                .auth
                .clone()
                .guard_stream(reply, device, Some(self.admission.clone()));
        }
        if let Some(route) = notices::parse(request.uri().path()) {
            return notices::reply(self, device, route, request).await;
        }
        if crate::privacy::parse(request.uri().path()).is_some() {
            return crate::privacy::reply(request).await;
        }
        if let Some(target) = delete::parse(request.method(), request.uri().path()) {
            return delete::reply(
                self.state.clone(),
                &self.turns,
                &self.data,
                &self.sweep_wake,
                &self.voices,
                target,
            )
            .await;
        }
        if let Some(route) = agents_api::parse(request.method(), request.uri().path()) {
            if let Some(target) = route.write_target() {
                return agents_api::write(
                    &self.state,
                    &self.turns,
                    &self.settings,
                    &self.secrets,
                    &self.vault,
                    &self.data,
                    &self.shell_env(),
                    target,
                    request,
                )
                .await;
            }
            return agents_api::Route::reply(
                &self.state,
                &self.turns,
                request.uri().query(),
                route,
            );
        }
        if let Some(target) = threads_api::parse(request.method(), request.uri().path()) {
            return threads_api::reply(self, &device, target, request).await;
        }
        if let Some(id) = trigger_api::parse(request.method(), request.uri().path()) {
            return trigger_api::reply(&self.state, id, request).await;
        }
        if let Some(target) = client_api::parse(request.method(), request.uri().path()) {
            return client_api::reply(&self.clients, &device, target, request).await;
        }
        if let Some((thread_id, message)) =
            approval_api::parse(request.method(), request.uri().path())
        {
            return approval_api::reply(&self.state, &thread_id, &message, request).await;
        }
        if let Some(target) = network_api::parse(request.method(), request.uri().path()) {
            return network_api::reply(self, &device, target, request).await;
        }
        if let Some(route) = plugins_api::parse(request.method(), request.uri().path()) {
            return plugins_api::reply(&self.state, &self.data, &self.plugins, route, request)
                .await;
        }
        if let Some(route) = vault_api::parse(request.method(), request.uri().path())
            && (matches!(*request.method(), Method::GET | Method::HEAD)
                || self.maintenance.is_some())
        {
            return vault_api::reply(self, &device, route, request).await;
        }
        if matches!(*request.method(), Method::GET | Method::HEAD)
            && request.uri().path() == "/speech/live"
        {
            return speech::handle(
                request,
                &self.settings.store,
                &self.settings.key_dir,
                self.admission.clone(),
            )
            .await;
        }
        if let Some(reply) = misc_api::reply(request.method(), request.uri(), self).await {
            return reply;
        }
        if let Some(scope) = provider::scope::Scope::parse(request.method(), request.uri().path())
            && (scope.reads() || self.first.is_none() && self.maintenance.is_some())
        {
            return scope.reply(self, request).await;
        }
        if request.method() != Method::GET && request.method() != Method::HEAD {
            if self.first.is_some() {
                if request.method() == Method::POST
                    && matches!(
                        provider::Read::parse(request.uri().path()),
                        Some(provider::Read::Providers)
                    )
                {
                    return provider::create(self, request).await;
                }
                #[cfg(target_os = "linux")]
                if request.method() == Method::PUT
                    && let Some(path) = provider::KeyPath::parse(request.uri().path())
                {
                    return path.reply(self, request).await;
                }
                #[cfg(target_os = "linux")]
                if request.method() == Method::POST
                    && let Some(target) = &self.discovery
                    && let Some(id) = provider::discovery::provider(request.uri().path())
                {
                    return target
                        .reply(
                            self,
                            &request,
                            &id,
                            lane == Lane::Local && device == self.owner_id,
                        )
                        .await;
                }
            }
            if let Some(reply) = mux::refuse(mux::lookup(request.method(), request.uri().path())) {
                return reply;
            }
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "bootstrap_only",
                "Rust bootstrap serve does not admit writes.",
            );
        }
        if let Some(read) = provider::Read::parse(request.uri().path()) {
            return read.reply(&self.settings, &request).await;
        }
        if request.uri().path() == "/health" {
            let data = json!({
                "status": "ok", "runtime": if self.maintenance.is_some() { "Octet" } else { "bootstrap" }, "buildSHA": BUILD, "semanticSearch": false,
                "maintenance": self.maintenance.as_ref().map_or_else(
                    || json!({"state": "running", "active": 0, "blocked": 0}),
                    Maintenance::status,
                ),
            });
            return response(
                StatusCode::OK,
                "application/json",
                full(format!("{data}\n")),
            );
        }
        if let Some(item) = attachment::Item::parse(request.uri().path()) {
            return self.attachments.serve(&self.state, item, &request).await;
        }
        if let Some(reply) = mux::refuse(mux::lookup(request.method(), request.uri().path())) {
            return reply;
        }
        self.auth.clone().guard_stream(
            route(self.state.clone(), &self.readers, request).await,
            device,
            Some(self.admission.clone()),
        )
    }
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

#[cfg(test)]
mod tunnel_tests {
    use super::*;

    fn tunnel(args: &[&str]) -> Option<Binary> {
        let args = ["--data", "/nonexistent/polymux"].iter().chain(args);
        Config::parse(args.map(OsString::from))
            .unwrap()
            .unwrap()
            .tunnel
    }

    #[test]
    fn production_runs_the_tunnel_unless_disabled() {
        assert!(matches!(tunnel(&[]), Some(Binary::Find)));
        assert!(tunnel(&["--no-tunnel"]).is_none());
        assert!(tunnel(&["-no-tunnel=true"]).is_none());
        assert!(matches!(tunnel(&["--no-tunnel=false"]), Some(Binary::Find)));
    }

    #[test]
    fn a_fixture_runs_only_the_given_sidecar() {
        let fixture = ["--bootstrap-only", "--no-tunnel"];
        assert!(tunnel(&fixture).is_none());
    }
}

/// Live Bonjour check: advertise on a non-loopback address through the real
/// `dns-sd`, find the record with a second `dns-sd`, and require it to be gone
/// after the advertisement is dropped.
#[cfg(all(test, target_os = "macos"))]
mod bonjour_tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    fn browse() -> String {
        let mut child = Command::new("/usr/bin/dns-sd")
            .args(["-Z", "_polymux._tcp", "local."])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dns-sd -Z");
        std::thread::sleep(Duration::from_secs(4));
        child.kill().ok();
        let output = child.wait_with_output().expect("dns-sd output");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Go's `TestInstanceName`.
    #[test]
    fn instance_names_match_go() {
        for (hostname, want) in [
            ("cvmini.local", "cvmini"),
            ("cvmini", "cvmini"),
            ("cvmini.example.local", "cvmini"),
            ("", "Polymux"),
            (".local", "Polymux"),
        ] {
            assert_eq!(instance_for(hostname), want, "{hostname:?}");
        }
    }

    #[tokio::test]
    async fn advertises_a_lan_listener_and_withdraws_on_drop() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let key = format!("bonjour-test-{}-{port}", std::process::id());
        // A real server on this network may hold the host's name, which dns-sd refuses to share.
        // SAFETY: no other test in this binary reads the environment while this one runs.
        unsafe { env::set_var("POLYMUX_BONJOUR_INSTANCE", &key) };
        let device: SocketAddr = format!("0.0.0.0:{port}").parse().unwrap();
        let mut log =
            std::fs::File::create(std::env::temp_dir().join(format!("{key}.log"))).unwrap();
        let advert = advertisement(true, Some(device), &key, &mut log)
            .unwrap()
            .expect("a non-loopback listener is advertised");
        tokio::time::sleep(Duration::from_secs(2)).await;
        let found = browse();
        assert!(
            found.contains(&format!("k={key}")),
            "not advertised:\n{found}"
        );
        assert!(found.contains(&format!(" {port} ")), "wrong port:\n{found}");
        drop(advert);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let after = browse();
        assert!(
            !after.contains(&key),
            "still advertised after drop:\n{after}"
        );
        // Loopback is never advertised.
        let loopback: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        assert!(
            advertisement(true, Some(loopback), &key, &mut log)
                .unwrap()
                .is_none()
        );
        std::fs::remove_file(std::env::temp_dir().join(format!("{key}.log"))).ok();
    }
}
