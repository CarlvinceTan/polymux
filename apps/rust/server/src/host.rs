use crate::drain::bound::BoundConnection;
use hyper::Method;
use std::{
    env,
    error::Error,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Write},
    net::SocketAddr,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};
use tokio::time::{Instant, sleep};

mod service;
pub(crate) use service::retire;
mod update;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[cfg(target_os = "macos")]
pub(crate) fn supervised() -> bool {
    service::supervised()
}

pub(crate) async fn run(args: impl Iterator<Item = OsString>) -> Result<()> {
    if env::var("POLYMUX_RUST_HOST_FIXTURE").as_deref() == Ok("1") {
        return fixture(args).await;
    }
    service::run(args).await
}

async fn fixture(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    const USAGE: &str = "expected host install, remove, or update";
    let action = args.next().ok_or(USAGE)?;
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let job = Job::open()?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(job.plist.with_extension("lock"))?;
    if !lock.metadata()?.is_file()
        || unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
    {
        return Err("disposable host operation already in progress".into());
    }
    if matches!(action.to_str(), Some("install" | "remove")) {
        match job.intent_path().symlink_metadata() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            _ => {
                return Err(
                    "disposable update intent is pending; refusing install or remove".into(),
                );
            }
        }
    }
    match action.to_str() {
        Some("install") => job.install().await,
        Some("remove") => job.remove().await,
        Some("update") => job.update().await,
        _ => Err(USAGE.into()),
    }
}

struct Job {
    label: String,
    domain: String,
    plist: PathBuf,
    data: PathBuf,
    logs: PathBuf,
    address: SocketAddr,
}

impl Job {
    fn intent_path(&self) -> PathBuf {
        self.plist.with_extension("update")
    }

    fn open() -> Result<Self> {
        if env::var("POLYMUX_RUST_HOST_FIXTURE").as_deref() != Ok("1") {
            return Err("Rust host requires an explicit disposable app fixture".into());
        }
        let label = env::var("POLYMUX_HOST_LABEL")?;
        let name = label
            .strip_prefix("com.flarehq.polymux.server.test.")
            .ok_or("expected a disposable launchd label")?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
        {
            return Err("invalid disposable launchd label".into());
        }
        let data = crate::sys::canonicalize(
            env::var_os("POLYMUX_DATA_DIR").ok_or("missing data directory")?,
        )?;
        let base = data.parent().ok_or("invalid data directory")?;
        let temporary = crate::sys::canonicalize(env::temp_dir())?;
        if data.file_name().is_none_or(|name| name != "data")
            || base == temporary
            || base == Path::new("/private/tmp")
            || !(base.starts_with(&temporary) || base.starts_with("/private/tmp/"))
        {
            return Err("host requires data under a disposable temporary directory".into());
        }
        let dir = fixture_dir(base, "agents", "POLYMUX_HOST_DIR")?;
        let logs = fixture_dir(base, "logs", "POLYMUX_LOG_DIR")?;
        let address: SocketAddr = env::var("POLYMUX_LISTEN")?.parse()?;
        if address.ip() != std::net::Ipv4Addr::LOCALHOST || address.port() == 0 {
            return Err("host requires a fixed loopback listener".into());
        }
        Ok(Self {
            domain: format!("gui/{}", unsafe { libc::getuid() }),
            plist: dir.join(format!("{label}.plist")),
            label,
            data,
            logs,
            address,
        })
    }

    async fn install(&self) -> Result<()> {
        if self.loaded()?.is_some() {
            return Err("the disposable host job is already loaded".into());
        }
        let unit = self.unit(None)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.plist)?;
        let started = (|| {
            file.write_all(unit.as_bytes())?;
            checked(launch(&["bootstrap", &self.domain, text(&self.plist)?])?)
        })();
        if started.is_err() {
            fs::remove_file(&self.plist)?;
            return started;
        }
        let result = self.ready().await;
        if result.is_err() {
            self.remove().await?;
        }
        result
    }

    async fn remove(&self) -> Result<()> {
        if self.owned()? {
            checked(launch(&["bootout", &self.target()])?)?;
            let deadline = Instant::now() + Duration::from_secs(8);
            while self.owned()? {
                if Instant::now() >= deadline {
                    return Err("disposable host job did not unload".into());
                }
                sleep(Duration::from_millis(100)).await;
            }
        }
        match fs::remove_file(&self.plist) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn target(&self) -> String {
        format!("{}/{}", self.domain, self.label)
    }

    fn loaded(&self) -> Result<Option<String>> {
        let result = launch(&["print", &self.target()])?;
        if result.status.success() {
            return Ok(Some(String::from_utf8(result.stdout)?));
        }
        if String::from_utf8_lossy(&result.stderr).contains("Could not find service") {
            return Ok(None);
        }
        checked(result)?;
        unreachable!()
    }

    fn owned(&self) -> Result<bool> {
        match self.loaded()? {
            None => Ok(false),
            Some(output) if self.owns(&output) => Ok(true),
            Some(_) => Err("launchd label belongs to another fixture".into()),
        }
    }

    fn owns(&self, output: &str) -> bool {
        field(output, "path").is_some_and(|path| Path::new(path) == self.plist)
    }

    fn token(&self) -> Result<zeroize::Zeroizing<String>> {
        let token = zeroize::Zeroizing::new(update::read_regular(
            &self.data.join("devices/local-token"),
            43,
        )?);
        if token.len() != 43
            || !token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        {
            return Err("invalid disposable owner token".into());
        }
        Ok(token)
    }

    async fn ready(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(25);
        while Instant::now() < deadline {
            let Some(job) = self.loaded()? else {
                return Err("disposable host job unloaded before readiness".into());
            };
            if !self.owns(&job) {
                return Err("launchd label belongs to another fixture".into());
            }
            if let Some(pid) = pid(&job)
                && let Ok(token) = self.token()
                && let Ok(mut conn) = BoundConnection::connect(self.address, pid, &token).await
                && let Ok(health) = update::health(&mut conn).await
                && health.runtime == "Octet"
            {
                return Ok(());
            }
            sleep(Duration::from_millis(100)).await;
        }
        Err("disposable host did not reach authenticated readiness".into())
    }

    fn unit(&self, update: Option<&str>) -> Result<String> {
        let binary = env::current_exe()?.canonicalize()?;
        let worker = worker_path()?;
        let agent = env::var("POLYMUX_HOST_OCTET_AGENT")?;
        let provider = env::var("POLYMUX_MODEL_URL")?;
        let uri: hyper::Uri = provider.parse()?;
        if uri.scheme_str() != Some("http")
            || uri.host() != Some("127.0.0.1")
            || uri.port_u16().is_none()
            || uri
                .path_and_query()
                .is_none_or(|value| value.as_str() != "/v1")
            || uri
                .authority()
                .is_some_and(|value| value.as_str().contains('@'))
        {
            return Err("host requires a literal loopback /v1 fixture provider".into());
        }
        let model = env::var("POLYMUX_MODEL")?;
        let log = self.logs.join("launchd.log");
        let mut plist =
            String::from(r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>"#);
        put(&mut plist, "Label", &self.label);
        plist.push_str("<key>ProgramArguments</key><array>");
        for arg in [
            text(&binary)?,
            "serve",
            "--octet-worker",
            text(&worker)?,
            "--octet-agent",
            &agent,
        ] {
            string(&mut plist, arg);
        }
        if env::var("POLYMUX_HOST_IMPORT_PIG").as_deref() == Ok("1") {
            string(&mut plist, "--import-pig");
        }
        plist.push_str("</array><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>10</integer>");
        put(&mut plist, "StandardOutPath", text(&log)?);
        put(&mut plist, "StandardErrorPath", text(&log)?);
        plist.push_str("<key>EnvironmentVariables</key><dict>");
        for (key, value) in [
            ("POLYMUX_DATA_DIR", text(&self.data)?),
            ("POLYMUX_LOG_DIR", text(&self.logs)?),
            ("POLYMUX_LISTEN", &self.address.to_string()),
            ("POLYMUX_NO_MDNS", "1"),
            ("POLYMUX_TUNNEL", "0"),
            ("POLYMUX_RUST_HOST_FIXTURE", "1"),
            ("POLYMUX_MODEL_URL", &provider),
            ("POLYMUX_MODEL", &model),
            ("POLYMUX_MODEL_KEY", "test-key"),
        ] {
            put(&mut plist, key, value);
        }
        if cfg!(debug_assertions)
            && env::var("POLYMUX_TEST_HOST_FAIL_MARKER_SYNC").as_deref() == Ok("1")
        {
            put(&mut plist, "POLYMUX_TEST_HOST_FAIL_MARKER_SYNC", "1");
        }
        if let Some(update) = update {
            put(&mut plist, crate::maintenance::UPDATE_ENV, update);
        }
        plist.push_str("</dict></dict></plist>");
        Ok(plist)
    }
}

fn worker_path() -> Result<PathBuf> {
    let worker = PathBuf::from(env::var_os("POLYMUX_OCTET_HOST").ok_or("missing fixture worker")?);
    if !worker.is_absolute() || crate::sys::canonicalize(&worker)?.as_os_str() != worker.as_os_str()
    {
        return Err("host requires an absolute canonical fixture worker path".into());
    }
    Ok(worker)
}

fn field<'a>(output: &'a str, key: &str) -> Option<&'a str> {
    output.lines().find_map(|line| {
        let (name, value) = line.trim_start_matches('\t').split_once(" = ")?;
        (name == key).then_some(value)
    })
}

fn pid(output: &str) -> Option<u32> {
    field(output, "pid")?.parse().ok().filter(|pid| *pid != 0)
}

fn fixture_dir(base: &Path, name: &str, variable: &str) -> Result<PathBuf> {
    let expected = base.join(name);
    let dir = crate::sys::canonicalize(env::var_os(variable).ok_or("missing fixture directory")?)?;
    if dir != expected {
        return Err("fixture directories must be siblings under one temporary directory".into());
    }
    Ok(dir)
}

fn launch(args: &[&str]) -> io::Result<Output> {
    Command::new("/bin/launchctl").args(args).output()
}

fn checked(output: Output) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "launchctl: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )
    .into())
}

fn text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| "expected a UTF-8 job path".into())
}

fn put(xml: &mut String, key: &str, value: &str) {
    xml.push_str("<key>");
    xml.push_str(key);
    xml.push_str("</key>");
    string(xml, value);
}

fn string(xml: &mut String, value: &str) {
    xml.push_str("<string>");
    for c in value.chars() {
        match c {
            '&' => xml.push_str("&amp;"),
            '<' => xml.push_str("&lt;"),
            '>' => xml.push_str("&gt;"),
            c => xml.push(c),
        }
    }
    xml.push_str("</string>");
}
