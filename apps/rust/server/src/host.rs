use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use std::{
    env,
    error::Error,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Write},
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{Instant, sleep, timeout},
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub(crate) async fn run(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    let action = args.next().ok_or("expected host install or remove")?;
    if args.next().is_some() || !matches!(action.to_str(), Some("install" | "remove")) {
        return Err("expected host install or remove".into());
    }
    let job = Job::open()?;
    if action == "remove" {
        return job.remove().await;
    }
    job.install().await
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
        let data =
            fs::canonicalize(env::var_os("POLYMUX_DATA_DIR").ok_or("missing data directory")?)?;
        let base = data.parent().ok_or("invalid data directory")?;
        let temporary = fs::canonicalize(env::temp_dir())?;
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
        let unit = self.unit()?;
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

    fn loaded(&self) -> Result<Option<PathBuf>> {
        let result = launch(&["print", &self.target()])?;
        if result.status.success() {
            let output = String::from_utf8(result.stdout)?;
            let path = output
                .lines()
                .find_map(|line| line.trim_start().strip_prefix("path = "))
                .ok_or("launchd job did not report its source plist")?;
            return Ok(Some(PathBuf::from(path)));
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
            Some(path) if path == self.plist => Ok(true),
            Some(_) => Err("launchd label belongs to another fixture".into()),
        }
    }

    async fn ready(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(25);
        while Instant::now() < deadline {
            if !self.owned()? {
                return Err("disposable host job unloaded before readiness".into());
            }
            if let Ok(token) = fs::read_to_string(self.data.join("devices/local-token"))
                && token.len() == 43
                && token
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
                && timeout(Duration::from_secs(1), healthy(self.address, &token))
                    .await
                    .is_ok_and(|result| result.unwrap_or(false))
            {
                return Ok(());
            }
            sleep(Duration::from_millis(100)).await;
        }
        Err("disposable host did not reach authenticated readiness".into())
    }

    fn unit(&self) -> Result<String> {
        let binary = env::current_exe()?.canonicalize()?;
        let worker = env::var("POLYMUX_OCTET_HOST")?;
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
            &worker,
            "--octet-agent",
            &agent,
        ] {
            string(&mut plist, arg);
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
            ("POLYMUX_MODEL_URL", &provider),
            ("POLYMUX_MODEL", &model),
            ("POLYMUX_MODEL_KEY", "test-key"),
        ] {
            put(&mut plist, key, value);
        }
        plist.push_str("</dict></dict></plist>");
        Ok(plist)
    }
}

fn fixture_dir(base: &Path, name: &str, variable: &str) -> Result<PathBuf> {
    let expected = base.join(name);
    let dir = fs::canonicalize(env::var_os(variable).ok_or("missing fixture directory")?)?;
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

async fn http(address: SocketAddr, request: &str) -> io::Result<Option<serde_json::Value>> {
    let mut connection = TcpStream::connect(address).await?;
    connection.write_all(request.as_bytes()).await?;
    let mut reply = String::new();
    connection.take(4096).read_to_string(&mut reply).await?;
    Ok(reply
        .strip_prefix("HTTP/1.1 200 ")
        .and_then(|response| response.split_once("\r\n\r\n"))
        .and_then(|(_, body)| serde_json::from_str(body).ok()))
}

async fn healthy(address: SocketAddr, token: &str) -> Result<bool> {
    let mut random = [0u8; 16];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| "could not generate local proof nonce")?;
    let nonce: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let body = format!(r#"{{"nonce":"{nonce}"}}"#);
    let request = format!(
        "POST /local/proof HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    let key = hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes());
    let message = format!("polymux-local-proof:{}:{nonce}", address.port());
    let signed = hmac::sign(&key, message.as_bytes());
    let proof: String = signed
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if !http(address, &request)
        .await?
        .is_some_and(|reply| reply["proof"] == proof)
    {
        return Ok(false);
    }
    let request = format!(
        "GET /health HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    Ok(http(address, &request)
        .await?
        .is_some_and(|reply| reply["status"] == "ok" && reply["runtime"] == "Octet"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn unrelated_listener_never_gets_owner_bearer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let decoy = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            let request = String::from_utf8(request).unwrap();
            assert!(request.starts_with("POST /local/proof "));
            assert!(!request.to_ascii_lowercase().contains("authorization:"));
            let length: usize = request
                .lines()
                .find_map(|line| line.strip_prefix("Content-Length: "))
                .unwrap()
                .parse()
                .unwrap();
            socket.read_exact(&mut vec![0; length]).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
        };
        let (ready, ()) = timeout(Duration::from_secs(2), async {
            tokio::join!(healthy(address, "fixture owner token"), decoy)
        })
        .await
        .unwrap();
        assert!(!ready.unwrap());
    }
}
