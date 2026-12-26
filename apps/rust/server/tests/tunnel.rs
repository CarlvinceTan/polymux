//! Production `serve` runs the dumbpipe tunnel as Go did: at once when the data already has a
//! tunnel identity, otherwise on the first invite, never with `--no-tunnel` or POLYMUX_TUNNEL=0,
//! and never past the server's own exit.

// The fake sidecars are shell scripts with Unix execute bits.
#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const TICKET: &str = "endpointaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Server {
    root: PathBuf,
    child: Child,
    address: String,
}

impl Server {
    fn start(name: &str, identity: bool, extra: &[&str], env: &[(&str, &str)]) -> Self {
        let root =
            std::env::temp_dir().join(format!("polymux-tunnel-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data")).unwrap();
        let fake = root.join("dumbpipe");
        fs::write(
            &fake.with_extension("src"),
            format!(
                "#!/bin/sh\necho $$ >> '{}'\necho \"connect with: dumbpipe connect-tcp {TICKET}\" >&2\nexec /bin/sleep 60\n",
                root.join("starts").display()
            ),
        )
        .unwrap();
        // cp writes the program, so this process never holds it open for writing: a child
        // another test forks meanwhile would inherit that descriptor, and Linux refuses to
        // run a file open for writing (ETXTBSY).
        let copied = Command::new("/bin/cp")
            .arg(fake.with_extension("src"))
            .arg(&fake)
            .status();
        assert!(copied.is_ok_and(|status| status.success()), "cp fake");
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        if identity {
            let tunnel = root.join("data/tunnel");
            fs::create_dir(&tunnel).unwrap();
            fs::set_permissions(&tunnel, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(tunnel.join("secret"), format!("{}\n", "ab".repeat(32))).unwrap();
            fs::set_permissions(tunnel.join("secret"), fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_polymux-server-fixture"));
        command
            .args([
                "serve",
                "-dev",
                "--listen",
                "127.0.0.1:0",
                "--device-listen",
                "127.0.0.1:0",
            ])
            .arg("--data")
            .arg(root.join("data"))
            .arg("--log-dir")
            .arg(root.join("logs"))
            .args(extra)
            .env_remove("POLYMUX_TUNNEL")
            .env("POLYMUX_DUMBPIPE", &fake)
            .env("POLYMUX_NO_MDNS", "1")
            .env("POLYMUX_KEYCHAIN_BACKEND", "file")
            .env("POLYMUX_VAULT_TEST_KEYS", root.join("keys"))
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let address = loop {
            let line = lines
                .next()
                .expect("server exited before listening")
                .unwrap();
            if let Some(rest) = line.split("msg=\"Polymux is listening\" address=").nth(1) {
                break rest.split_whitespace().next().unwrap().to_owned();
            }
        };
        std::thread::spawn(move || lines.for_each(drop));
        Self {
            root,
            child,
            address,
        }
    }

    fn starts(&self) -> Vec<i32> {
        fs::read_to_string(self.root.join("starts"))
            .unwrap_or_default()
            .lines()
            .map(|pid| pid.parse().unwrap())
            .collect()
    }

    fn wait_for_start(&self) -> i32 {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if let Some(pid) = self.starts().first() {
                return *pid;
            }
            sleep(Duration::from_millis(100));
        }
        panic!("the tunnel sidecar never started");
    }

    fn invite(&self) -> String {
        let token = fs::read_to_string(self.root.join("data/devices/local-token")).unwrap();
        let mut stream = TcpStream::connect(&self.address).unwrap();
        write!(
            stream,
            "GET /network/invite HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            self.address,
            token.trim()
        )
        .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    }

    fn stop(mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        self.child.wait().unwrap();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn an_existing_identity_starts_the_tunnel_with_the_server() {
    let server = Server::start("eager", true, &[], &[]);
    let pid = server.wait_for_start();
    assert!(alive(pid));
    server.stop();
    sleep(Duration::from_millis(200));
    assert!(!alive(pid), "the sidecar outlived the server");
}

#[test]
fn no_tunnel_never_starts_the_sidecar() {
    for (name, flags, env) in [
        ("flag", &["--no-tunnel"][..], &[][..]),
        ("env", &[][..], &[("POLYMUX_TUNNEL", "0")][..]),
    ] {
        let server = Server::start(name, true, flags, env);
        sleep(Duration::from_secs(1));
        let reply = server.invite();
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(!reply.contains("\"ticket\""), "{reply}");
        assert!(server.starts().is_empty(), "{name}: sidecar started");
        server.stop();
    }
}

#[test]
fn without_an_identity_the_first_invite_starts_the_tunnel() {
    let server = Server::start("lazy", false, &[], &[]);
    sleep(Duration::from_secs(1));
    assert!(server.starts().is_empty(), "started before any invite");
    assert!(!server.root.join("data/tunnel/secret").exists());
    let reply = server.invite();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(
        reply.contains(&format!("\"ticket\":\"{TICKET}\"")),
        "{reply}"
    );
    assert!(
        reply.contains(&format!("\"url\":\"http://{}\"", server.address)),
        "{reply}"
    );
    assert!(server.root.join("data/tunnel/secret").exists());
    let pid = server.wait_for_start();
    server.stop();
    sleep(Duration::from_millis(200));
    assert!(!alive(pid), "the sidecar outlived the server");
}
