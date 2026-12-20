//! Starts the real binary with the plugin environment and exercises its routes.

use polymux_plugin_kit::testing::{Running, TempDir};

const BINARY: &str = env!("CARGO_BIN_EXE_polymux-context");

fn start() -> (Running, TempDir) {
    let dir = TempDir::new("context-http");
    for tool in ["tailscale", "system_profiler"] {
        std::os::unix::fs::symlink("/usr/bin/false", dir.0.join(tool)).unwrap();
    }
    let path = dir.0.to_str().unwrap();
    (Running::start(BINARY, &dir, &[("PATH", path)]), dir)
}

fn linux_only() -> bool {
    !cfg!(target_os = "macos")
}

#[test]
fn answers_tools_over_http() {
    let (plugin, _dir) = start();
    let body = r#"{"chat":"c","agent":"a","args":{}}"#;
    let devices = plugin.call("POST", "/tools/devices", Some(body));
    assert_eq!(devices.status, 200);
    assert_eq!(devices.header("content-type"), Some("application/json"));
    assert!(devices.body.starts_with("{\"text\":\""), "{}", devices.body);
    assert!(devices.body.ends_with("}\n"));
    if linux_only() {
        let apps = plugin.call("POST", "/tools/apps", Some(body));
        assert!(
            apps.body.contains("only devices can be read here."),
            "{}",
            apps.body
        );
    }
    let unknown = plugin.call("POST", "/tools/nope", Some(body));
    assert_eq!(
        (unknown.status, unknown.body.as_str()),
        (404, "404 page not found\n")
    );
}

#[test]
fn refuses_bad_requests_and_callers_without_the_token() {
    let (plugin, _dir) = start();
    let bad = plugin.call("POST", "/tools/devices", Some("not json"));
    assert_eq!((bad.status, bad.body.as_str()), (400, "bad request\n"));
    assert_eq!(
        plugin.call("POST", "/tools/devices", Some("[1]")).status,
        400
    );
    assert_eq!(plugin.call("POST", "/tools/devices", Some("")).status, 400);
    assert_eq!(
        plugin.call("POST", "/tools/devices", Some("null")).status,
        200
    );
    let denied = plugin.request("POST", "/tools/summary", None, Some("{}"));
    assert_eq!((denied.status, denied.body.as_str()), (401, ""));
    assert_eq!(plugin.call("GET", "/health", None).status, 200);
    let wrong = plugin.call("GET", "/tools/summary", None);
    assert_eq!((wrong.status, wrong.header("allow")), (405, Some("POST")));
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
