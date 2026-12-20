//! Starts one isolated Polymux Rust server per trial: its own data, home, port and process
//! group, file-backed secrets (never the Keychain) and the model pointed at tear's `llm`
//! stand-in through the counting proxy.

use super::llm::Proxy;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tear_host::{Failure, HostCtx};

pub struct Server {
    child: Child,
    pub base: String,
    token: String,
    http: ureq::Agent,
    pub proxy: Proxy,
    pub data: PathBuf,
}

/// The server binary: `POLYMUX_TEAR_SERVER`, or `POLYMUX_TEAR_SERVER_BUG` when tear plants
/// the bug named `bug` (a server built from a patch in tear/bugs/).
fn binary(ctx: &HostCtx) -> Result<String, Failure> {
    let name = if ctx.bug.is_some() {
        "POLYMUX_TEAR_SERVER_BUG"
    } else {
        "POLYMUX_TEAR_SERVER"
    };
    std::env::var(name).map_err(|_| {
        Failure::assert(
            "harness",
            format!("{name} is not set; start through tear/run.sh"),
        )
    })
}

impl Server {
    pub fn start(ctx: &HostCtx) -> Result<Server, Failure> {
        let fail = |what: &str, e: &dyn std::fmt::Display| {
            Failure::assert("harness", format!("{what}: {e}"))
        };
        let llm = ctx
            .services
            .get("llm")
            .ok_or_else(|| Failure::assert("harness", "the test declares no llm service"))?;
        let upstream = llm
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_owned();
        let proxy = Proxy::start(upstream).map_err(|e| fail("proxy", &e))?;
        let data = PathBuf::from(&ctx.data_dir).join("polymux");
        if !data.is_absolute() {
            return Err(Failure::assert(
                "harness",
                "expected a private absolute trial directory",
            ));
        }
        std::fs::create_dir(&data).map_err(|e| fail("create fresh trial", &e))?;
        for dir in ["data", "logs", "home"] {
            std::fs::create_dir_all(data.join(dir)).map_err(|e| fail("data dir", &e))?;
        }
        let mut cmd = Command::new(binary(ctx)?);
        cmd.args([
            "serve",
            "-dev",
            "-listen",
            "127.0.0.1:0",
            "-device-listen",
            "127.0.0.1:0",
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("TMPDIR", data.join("home"))
        .env("HOME", data.join("home"))
        .env("POLYMUX_DATA_DIR", data.join("data"))
        .env("POLYMUX_LOG_DIR", data.join("logs"))
        .env("POLYMUX_NO_MDNS", "1")
        .env("POLYMUX_TUNNEL", "0")
        .env("POLYMUX_PROVIDER_TEST_FILES", "1")
        .env("POLYMUX_VAULT_TEST_KEYS", data.join("vault-keys"))
        .env("POLYMUX_MODEL_URL", format!("{}/v1", proxy.url))
        .env("POLYMUX_MODEL_KEY", "unused")
        .env("POLYMUX_MODEL", "isolated")
        .env("POLYMUX_DEFAULT_BOT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own group, so close stops the runtime workers it starts too.
        .process_group(0);
        let mut child = cmd.spawn().map_err(|e| fail("spawn server", &e))?;
        let (tx, rx) = mpsc::channel();
        let log = data.join("server.log");
        for pipe in [
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let (tx, log) = (tx.clone(), log.clone());
            std::thread::spawn(move || {
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log)
                    .ok();
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    if let Some(f) = file.as_mut() {
                        let _ = writeln!(f, "{line}");
                    }
                    if line.contains("Polymux is listening")
                        && let Some(addr) = line.split("address=").nth(1)
                    {
                        let _ = tx.send(addr.split_whitespace().next().unwrap_or("").to_owned());
                    }
                }
            });
        }
        drop(tx);
        let addr = rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|e| fail("server never listened", &e));
        let mut server = Server {
            child,
            base: String::new(),
            token: String::new(),
            http: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(20))
                .build(),
            proxy,
            data,
        };
        let addr = addr?;
        server.base = format!("http://{addr}");
        let token_file = server.data.join("data/devices/local-token");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(t) = std::fs::read_to_string(&token_file)
                && !t.trim().is_empty()
            {
                server.token = t.trim().to_owned();
                break;
            }
            if Instant::now() > deadline {
                return Err(Failure::assert(
                    "harness",
                    "the server wrote no local token",
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(server)
    }

    /// Sends a request; returns the status and the JSON body (Null when empty or not JSON).
    pub fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), Failure> {
        let req = self
            .http
            .request(method, &format!("{}{path}", self.base))
            .set("Authorization", &format!("Bearer {}", self.token));
        let res = match body {
            Some(b) => req.send_json(b),
            None => req.call(),
        };
        let res = match res {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => {
                return Err(Failure::assert(
                    "transport",
                    format!("{method} {path}: {e}"),
                ));
            }
        };
        let status = res.status();
        let text = res.into_string().unwrap_or_default();
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
    }

    pub fn get(&self, path: &str) -> Result<Value, String> {
        match self.call("GET", path, None) {
            Ok((200, v)) => Ok(v),
            Ok((s, v)) => Err(format!("GET {path}: {s} {v}")),
            Err(f) => Err(f.message),
        }
    }

    /// Waits until no request is on its way to tear and `read` returns the same value
    /// three polls in a row; returns that value.
    pub fn settle<F: Fn(&Server) -> Result<Value, String>>(
        &self,
        read: F,
    ) -> Result<Value, String> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let (mut last, mut same) = (Value::Null, 0);
        loop {
            std::thread::sleep(Duration::from_millis(30));
            if self.proxy.pending() == 0 {
                let now = read(self)?;
                if now == last && self.proxy.pending() == 0 {
                    same += 1;
                    if same >= 3 {
                        return Ok(now);
                    }
                } else {
                    same = 0;
                    last = now;
                }
            }
            if Instant::now() > deadline {
                return Err(format!("the server never went quiet; last read {last}"));
            }
        }
    }

    /// Stops the server and deletes its data. With `POLYMUX_TEAR_LOGS=DIR`, its log is kept
    /// first as DIR/<seed>-<n>.log for reading a failure.
    pub fn stop(mut self, seed: u64) {
        self.halt();
        if let Ok(dir) = std::env::var("POLYMUX_TEAR_LOGS") {
            let _ = std::fs::create_dir_all(&dir);
            let n = (0..)
                .find(|n| !PathBuf::from(&dir).join(format!("{seed}-{n}.log")).exists())
                .unwrap_or(0);
            let _ = std::fs::copy(
                self.data.join("server.log"),
                PathBuf::from(&dir).join(format!("{seed}-{n}.log")),
            );
        }
        let _ = std::fs::remove_dir_all(&self.data);
    }

    fn halt(&mut self) {
        let pid = self.child.id() as i32;
        unsafe { libc::kill(-pid, libc::SIGTERM) };
        // Pending model calls may never finish once the trial has ended.
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // Workers left in the group, or a server that ignored TERM.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.halt();
        }
    }
}
