//! Starts the real binary with the plugin environment and exercises its routes.

use polymux_plugin_kit::testing::{Running, TempDir, script};
use std::fs;

const BINARY: &str = env!("CARGO_BIN_EXE_polymux-tailscale");

/// A tailscale command that reports a running node and accepts every serve call.
fn install_cli(dir: &TempDir) -> String {
    let root = dir.0.display();
    fs::write(
        dir.0.join("status"),
        r#"{"BackendState":"Running","Self":{"DNSName":"mini.tail1234.ts.net."}}"#,
    )
    .unwrap();
    let sh =
        format!("echo \"$@\" >> {root}/log\n[ \"$1\" = status ] && cat {root}/status\nexit 0\n");
    let cmd =
        format!(">>\"{root}\\log\" echo(%ARGS%\nif \"%1\"==\"status\" type \"{root}\\status\"\n");
    script(&dir.0, "tailscale", &sh, &cmd)
        .to_string_lossy()
        .into_owned()
}

fn wait_for_ready(plugin: &Running) -> String {
    for _ in 0..100 {
        let body = plugin.call("GET", "/transport", None).body;
        if body.contains("\"ready\"") {
            return body;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!(
        "never ready: {}",
        plugin.call("GET", "/transport", None).body
    );
}

#[test]
fn serves_transport_with_the_plugin_environment() {
    let dir = TempDir::new("tailscale-http");
    let cli = install_cli(&dir);
    let settings = dir.0.join("settings.json");
    fs::write(&settings, r#"{"https-port":"9443"}"#).unwrap();
    let mut plugin = Running::start(
        BINARY,
        &dir,
        &[
            ("POLYMUX_TAILSCALE_CLI", &cli),
            ("POLYMUX_PUBLISH_API", "127.0.0.1:7341"),
            ("POLYMUX_PUBLISH_DEVICE", "127.0.0.1:7339"),
            ("POLYMUX_PLUGIN_SETTINGS", &settings.to_string_lossy()),
        ],
    );
    let body = wait_for_ready(&plugin);
    assert_eq!(
        body,
        "{\"state\":\"ready\",\"api\":\"https://mini.tail1234.ts.net:9443\",\"device\":\"https://mini.tail1234.ts.net:7339\"}\n"
    );
    let response = plugin.call("GET", "/transport", None);
    assert_eq!(response.status, 200);
    assert_eq!(response.header("content-type"), Some("application/json"));
    assert_eq!(plugin.call("GET", "/health", None).status, 200);
    assert_eq!(plugin.call("GET", "/nope", None).status, 404);
    let wrong = plugin.call("POST", "/transport", None);
    assert_eq!(wrong.status, 405);
    assert_eq!(wrong.header("allow"), Some("GET, HEAD"));
    for auth in [None, Some("Bearer wrong"), Some("Bearer ")] {
        let denied = plugin.request("GET", "/transport", auth, None);
        assert_eq!((denied.status, denied.body.as_str()), (401, ""));
    }
    let bare = plugin.request("GET", "/health", Some(&plugin.token), None);
    assert_eq!(bare.status, 200, "a bare token passes, as in Go");
    assert!(plugin.stop());
    let log = fs::read_to_string(dir.0.join("log")).unwrap();
    for call in ["serve --https=9443 off", "serve --tcp=7339 off"] {
        assert!(
            log.lines().any(|line| line == call),
            "no {call:?} in\n{log}"
        );
    }
    assert!(request_refused(plugin.port));
}

fn request_refused(port: u16) -> bool {
    std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).is_err()
}

#[test]
fn refuses_to_run_outside_polymux() {
    let status = std::process::Command::new(BINARY)
        .env_remove("POLYMUX_PLUGIN_PORT")
        .env_remove("POLYMUX_PLUGIN_TOKEN")
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}
