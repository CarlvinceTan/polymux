//! Starts the real binary with the plugin environment and exercises its routes.

use polymux_plugin_kit::testing::{Running, TempDir};
use std::fs;

const BINARY: &str = env!("CARGO_BIN_EXE_polymux-opentunnel");
const URL: &str = "https://polymux.abcdefghijkl.opentunnel.xyz";

fn install_cli(dir: &TempDir) -> String {
    let path = dir.0.join("opentunnel");
    let root = dir.0.display();
    let script = format!("#!/bin/sh\necho \"$@\" >> {root}/log\necho 'Added route'\necho {URL}\n");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path.to_string_lossy().into_owned()
}

fn start(dir: &TempDir) -> Running {
    let cli = install_cli(dir);
    let settings = dir.0.join("settings.json");
    fs::write(&settings, r#"{"profile":"work","route":"api"}"#).unwrap();
    Running::start(
        BINARY,
        dir,
        &[
            ("POLYMUX_OPENTUNNEL_CLI", &cli),
            ("POLYMUX_PUBLISH_API", "127.0.0.1:7341"),
            ("POLYMUX_PLUGIN_SETTINGS", &settings.to_string_lossy()),
        ],
    )
}

#[test]
fn publishes_a_route_and_withdraws_it_on_stop() {
    let dir = TempDir::new("opentunnel-http");
    let mut plugin = start(&dir);
    let mut body = String::new();
    for _ in 0..100 {
        body = plugin.call("GET", "/transport", None).body;
        if body.contains("\"ready\"") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(body, format!("{{\"state\":\"ready\",\"api\":\"{URL}\"}}\n"));
    let response = plugin.call("GET", "/transport", None);
    assert_eq!(
        (response.status, response.header("content-type")),
        (200, Some("application/json"))
    );
    assert!(plugin.stop());
    let log = fs::read_to_string(dir.0.join("log")).unwrap();
    assert!(
        log.lines()
            .any(|l| l == "--profile work route add 127.0.0.1:7341 --name api"),
        "{log}"
    );
    assert!(
        log.lines().any(|l| l == "--profile work route remove api"),
        "{log}"
    );
}

#[test]
fn transport_needs_the_token() {
    let dir = TempDir::new("opentunnel-auth");
    let plugin = start(&dir);
    for auth in [None, Some("Bearer wrong"), Some("Bearer ")] {
        let denied = plugin.request("GET", "/transport", auth, None);
        assert_eq!((denied.status, denied.body.as_str()), (401, ""));
    }
    assert_eq!(plugin.call("GET", "/health", None).status, 200);
    assert_eq!(plugin.call("GET", "/health", None).body, "");
    assert_eq!(plugin.call("GET", "/nope", None).status, 404);
    let wrong = plugin.call("POST", "/health", None);
    assert_eq!(
        (wrong.status, wrong.header("allow")),
        (405, Some("GET, HEAD"))
    );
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
