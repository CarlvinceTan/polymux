//! `polymux host` on Windows against the real Task Scheduler: install a task under
//! a label no install uses, see the server answer, then remove it. The guard deletes
//! the task even when an assertion fails.
#![cfg(windows)]

use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Scratch {
    label: String,
    root: PathBuf,
    listen: String,
}

impl Scratch {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let label = format!("polymux-test-{}-{nanos}", std::process::id());
        let root = std::env::temp_dir().join(&label);
        std::fs::create_dir_all(&root).unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        Scratch {
            label,
            root,
            listen: format!("127.0.0.1:{port}"),
        }
    }

    fn host(&self, action: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_polymux-server-fixture"))
            .args(["host", action])
            .env("POLYMUX_HOST_LABEL", &self.label)
            .env("POLYMUX_HOST_DIR", self.root.join("host"))
            .env("POLYMUX_LOG_DIR", self.root.join("logs"))
            .env("POLYMUX_DATA_DIR", self.root.join("data"))
            .env("POLYMUX_LISTEN", &self.listen)
            .env("POLYMUX_NO_MDNS", "1")
            .env("POLYMUX_TUNNEL", "0")
            .output()
            .expect("run polymux host")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("logs").join("host.log")).unwrap_or_default()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = schtasks(&["/End", "/TN", &self.label]);
        let _ = schtasks(&["/Delete", "/F", "/TN", &self.label]);
        for _ in 0..50 {
            if std::fs::remove_dir_all(&self.root).is_ok() || !self.root.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn schtasks(args: &[&str]) -> Output {
    let root = std::env::var_os("SystemRoot").unwrap();
    Command::new(Path::new(&root).join(r"System32\schtasks.exe"))
        .args(args)
        .output()
        .unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn answers(listen: &str) -> bool {
    std::net::TcpStream::connect_timeout(&listen.parse().unwrap(), Duration::from_secs(1)).is_ok()
}

#[test]
fn install_query_and_remove_a_logon_task() {
    let scratch = Scratch::new();
    let installed = scratch.host("install");
    assert!(
        installed.status.success(),
        "install: {}\nlog: {}",
        text(&installed),
        scratch.log()
    );
    assert!(
        schtasks(&["/Query", "/TN", &scratch.label])
            .status
            .success()
    );
    assert!(answers(&scratch.listen), "the server is not listening");

    let status = scratch.host("status");
    assert_eq!(
        String::from_utf8_lossy(&status.stdout).trim(),
        format!("{}: running", scratch.label),
        "{}",
        text(&status)
    );

    let asked = Instant::now();
    let removed = scratch.host("remove");
    assert!(removed.status.success(), "remove: {}", text(&removed));
    // Ending the task is the fallback after 40 seconds, so a quick stop came from the event.
    assert!(
        asked.elapsed() < Duration::from_secs(35),
        "the server ignored its stop event"
    );
    assert!(
        !schtasks(&["/Query", "/TN", &scratch.label])
            .status
            .success()
    );
    let end = Instant::now() + Duration::from_secs(10);
    while answers(&scratch.listen) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(!answers(&scratch.listen), "the server outlived remove");
    let status = scratch.host("status");
    assert_eq!(
        String::from_utf8_lossy(&status.stdout).trim(),
        format!("{}: not installed", scratch.label)
    );
}
