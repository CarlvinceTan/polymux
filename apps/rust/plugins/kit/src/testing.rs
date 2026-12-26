//! Starts a plugin binary with the Polymux plugin environment and talks HTTP to it.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A running plugin process, stopped when dropped.
pub struct Running {
    child: Child,
    /// The plugin's stop event, which `stop` sets as the server would.
    #[cfg(windows)]
    stop: std::os::windows::io::OwnedHandle,
    pub port: u16,
    pub token: String,
    pub dir: PathBuf,
}

/// A fresh private folder that is removed when dropped.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "polymux-{label}-{}-{}",
            std::process::id(),
            crate::random_text()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A program called `name` in `dir` that runs `body` with sh, standing in for a real
/// command. Windows gets a `.cmd` that hands the script to Git for Windows' bash.
pub fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let script = format!("#!/bin/sh\n{body}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
    #[cfg(windows)]
    {
        // Git's own tools, such as cat, live in its /usr/bin.
        let script = script.replacen('\n', "\nPATH=/usr/bin:$PATH\n", 1);
        std::fs::write(dir.join(format!("{name}.sh")), script).unwrap();
        let path = dir.join(format!("{name}.cmd"));
        // The plugin may run with a bare environment, so name bash by its full path.
        let programs =
            std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
        let bash = Path::new(&programs).join(r"Git\bin\bash.exe");
        let wrapper = format!("@\"{}\" \"%~dp0{name}.sh\" %*\r\n", bash.display());
        std::fs::write(&path, wrapper).unwrap();
        path
    }
}

/// `path` as sh writes it: forward slashes, which Git's bash reads on Windows too.
pub fn sh_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The port the OS hands out, for a plugin to listen on.
pub fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

impl Running {
    /// Starts `binary` with the plugin environment plus `extra`, and waits until it accepts connections.
    pub fn start(binary: &str, dir: &TempDir, extra: &[(&str, &str)]) -> Running {
        let port = free_port();
        let token = "test-token".to_string();
        let mut command = Command::new(binary);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &dir.0)
            .env("TMPDIR", &dir.0)
            .env("POLYMUX_PLUGIN_PORT", port.to_string())
            .env("POLYMUX_PLUGIN_TOKEN", &token)
            .env("POLYMUX_PLUGIN_DATA", dir.0.join("data"))
            .env("POLYMUX_PLUGIN_ROOT", &dir.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.0.join("stderr.log")).unwrap());
        // The server passes these on Windows, where programs need them to load system
        // libraries and find their profile.
        #[cfg(windows)]
        for name in [
            "SystemRoot",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "TEMP",
            "TMP",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        #[cfg(windows)]
        let stop = {
            let name = format!(r"Local\polymux-plugin-test-{}", crate::random_text());
            command.env("POLYMUX_STOP_EVENT", &name);
            crate::event::create(&name).expect("a stop event")
        };
        for (key, value) in extra {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("start the plugin");
        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "the plugin exited early: {}",
                std::fs::read_to_string(dir.0.join("stderr.log")).unwrap_or_default()
            );
            assert!(Instant::now() < deadline, "the plugin never listened");
            std::thread::sleep(Duration::from_millis(20));
        }
        Running {
            child,
            #[cfg(windows)]
            stop,
            port,
            token,
            dir: dir.0.clone(),
        }
    }

    /// Sends one request. `auth` is the Authorization header value, if any.
    pub fn request(
        &self,
        method: &str,
        path: &str,
        auth: Option<&str>,
        body: Option<&str>,
    ) -> Response {
        request(self.port, method, path, auth, body)
    }

    /// A request with the right bearer token.
    pub fn call(&self, method: &str, path: &str, body: Option<&str>) -> Response {
        self.request(method, path, Some(&format!("Bearer {}", self.token)), body)
    }

    /// Asks the process to stop and returns whether it exited cleanly in time.
    pub fn stop(&mut self) -> bool {
        #[cfg(unix)]
        let _ = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        #[cfg(windows)]
        crate::event::set(&self.stop);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn request(
    port: u16,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&str>,
) -> Response {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut text = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if let Some(auth) = auth {
        text.push_str(&format!("Authorization: {auth}\r\n"));
    }
    if let Some(body) = body {
        text.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    text.push_str("\r\n");
    text.push_str(body.unwrap_or(""));
    stream.write_all(text.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    parse(&raw)
}

fn parse(raw: &[u8]) -> Response {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a response head");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    let mut body = &raw[split + 4..];
    let chunked = headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("transfer-encoding") && value.contains("chunked")
    });
    let mut decoded = Vec::new();
    if chunked {
        while let Some(end) = body.windows(2).position(|w| w == b"\r\n") {
            let size = usize::from_str_radix(String::from_utf8_lossy(&body[..end]).trim(), 16)
                .unwrap_or(0);
            if size == 0 {
                break;
            }
            decoded.extend_from_slice(&body[end + 2..end + 2 + size]);
            body = &body[end + 2 + size + 2..];
        }
        body = &decoded;
    }
    Response {
        status,
        headers,
        body: String::from_utf8_lossy(body).into_owned(),
    }
}
