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

/// A program called `name` in `dir` standing in for a real command: `sh` runs as a
/// shell script on Unix, `cmd` as a batch file on Windows. Windows avoids Git's
/// bash, whose processes can abort at startup when many start at once
/// (git-for-windows/git#6368). The batch file gets its arguments, unquoted, in
/// `%ARGS%`, since Rust quotes batch arguments such as `--https=443`.
pub fn script(dir: &Path, name: &str, sh: &str, cmd: &str) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = cmd;
        // cp writes the program, so this process never holds it open for writing: a
        // child forked meanwhile by another test would inherit that descriptor, and
        // Linux refuses to run a file open for writing (ETXTBSY).
        let path = dir.join(name);
        let source = dir.join(format!("{name}.src"));
        std::fs::write(&source, format!("#!/bin/sh\n{sh}")).unwrap();
        let copied = Command::new("/bin/cp").arg(&source).arg(&path).status();
        assert!(copied.is_ok_and(|status| status.success()), "cp {name}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
    #[cfg(windows)]
    {
        let _ = sh;
        let path = dir.join(format!("{name}.cmd"));
        let script =
            format!("@echo off\nset \"ARGS=%*\"\nif defined ARGS set \"ARGS=%ARGS:\"=%\"\n{cmd}");
        std::fs::write(&path, script.replace('\n', "\r\n")).unwrap();
        path
    }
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
    /// Starts `binary` with the plugin environment plus `extra`, and waits until it answers.
    /// Another test can take the free port before the plugin binds it, so the plugin is
    /// ready only once it answers its own token, and is started again on a new port if
    /// it exits.
    pub fn start(binary: &str, dir: &TempDir, extra: &[(&str, &str)]) -> Running {
        let mut command = Command::new(binary);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &dir.0)
            .env("TMPDIR", &dir.0)
            .env("POLYMUX_PLUGIN_DATA", dir.0.join("data"))
            .env("POLYMUX_PLUGIN_ROOT", &dir.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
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
        let deadline = Instant::now() + Duration::from_secs(10);
        for _ in 0..5 {
            let port = free_port();
            let token = format!("test-{}", crate::random_text());
            let mut child = command
                .env("POLYMUX_PLUGIN_PORT", port.to_string())
                .env("POLYMUX_PLUGIN_TOKEN", &token)
                .stderr(std::fs::File::create(dir.0.join("stderr.log")).unwrap())
                .spawn()
                .expect("start the plugin");
            let auth = format!("Bearer {token}");
            while child.try_wait().unwrap().is_none() {
                let health = try_request(port, "GET", "/health", Some(&auth), None);
                if health.is_ok_and(|response| response.status == 200) {
                    return Running {
                        child,
                        #[cfg(windows)]
                        stop,
                        port,
                        token,
                        dir: dir.0.clone(),
                    };
                }
                assert!(Instant::now() < deadline, "the plugin never listened");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        panic!(
            "the plugin exited early: {}",
            std::fs::read_to_string(dir.0.join("stderr.log")).unwrap_or_default()
        );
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
    try_request(port, method, path, auth, body)
        .unwrap_or_else(|error| panic!("{method} {path}: {error}"))
}

fn try_request(
    port: u16,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&str>,
) -> std::io::Result<Response> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(20)))?;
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
    stream.write_all(text.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    parse(&raw).ok_or_else(|| std::io::ErrorKind::UnexpectedEof.into())
}

fn parse(raw: &[u8]) -> Option<Response> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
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
    Some(Response {
        status,
        headers,
        body: String::from_utf8_lossy(body).into_owned(),
    })
}
