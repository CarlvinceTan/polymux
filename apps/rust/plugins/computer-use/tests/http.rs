//! Starts the real binary with the plugin environment and a fake cua-driver, and exercises its routes.

use polymux_plugin_kit::testing::{Running, TempDir};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;

const BINARY: &str = env!("CARGO_BIN_EXE_polymux-computer-use");

fn start(dir: &TempDir) -> Running {
    // The profile folder's examples: two levels up in Cargo's older layout, further in its newer one.
    let exe = std::env::current_exe().unwrap();
    let fake = exe
        .ancestors()
        .map(|dir| dir.join("examples").join("fake_cua"))
        .find(|path| path.is_file())
        .expect("the fake_cua example is built");
    let driver = dir.0.join("cua-driver");
    // cp writes the program, so this process never holds it open for writing (Linux's ETXTBSY).
    let source = dir.0.join("cua-driver.src");
    fs::write(
        &source,
        format!("#!/bin/sh\nexec {} \"$@\"\n", fake.display()),
    )
    .unwrap();
    let copied = std::process::Command::new("/bin/cp")
        .arg(&source)
        .arg(&driver)
        .status();
    assert!(copied.is_ok_and(|status| status.success()), "cp cua-driver");
    fs::set_permissions(&driver, fs::Permissions::from_mode(0o755)).unwrap();
    Running::start(
        BINARY,
        dir,
        &[
            ("POLYMUX_CUA_DRIVER", &driver.to_string_lossy()),
            ("POLYMUX_CUA_EMBEDDED", "0"),
        ],
    )
}

fn tool(plugin: &Running, name: &str, args: Value) -> Value {
    let body = json!({"chat": "c", "agent": "a", "args": args}).to_string();
    let response = plugin.call("POST", &format!("/tools/{name}"), Some(&body));
    assert_eq!(response.status, 200, "{name}: {}", response.body);
    assert_eq!(response.header("content-type"), Some("application/json"));
    assert!(response.body.ends_with('\n'));
    serde_json::from_str(&response.body).unwrap()
}

fn gate(plugin: &Running, body: Value) -> Value {
    let response = plugin.call("POST", "/gate", Some(&body.to_string()));
    assert_eq!(response.status, 200);
    serde_json::from_str(&response.body).unwrap()
}

#[test]
fn describes_and_calls_tools_over_http() {
    let dir = TempDir::new("cu-http");
    let plugin = start(&dir);
    let listed = tool(&plugin, "describe", json!({}));
    let text = listed["text"].as_str().unwrap();
    assert!(text.starts_with("Tools (call describe with a name for its arguments):\n- get_window_state: Snapshot a window."));
    assert!(!text.contains("set_config"));
    let shot = tool(
        &plugin,
        "call",
        json!({"tool": "get_window_state", "args": {"pid": 7, "window_id": 1}}),
    );
    assert!(shot["text"].as_str().unwrap().starts_with("pid 7 "));
    assert_eq!(
        shot["images"],
        json!([{"data": "aGk=", "mimeType": "image/png"}])
    );
    assert_eq!(shot["structured"], json!({"pid": 7}));
    assert!(shot.get("isError").is_none());
    let refused = tool(&plugin, "call", json!({"tool": "set_config", "args": {}}));
    assert_eq!(
        refused,
        json!({"text": "Computer Use doesn't offer that driver tool."})
    );
    let crashed = tool(
        &plugin,
        "call",
        json!({"tool": "get_window_state", "args": {"pid": 99, "window_id": 1}}),
    );
    assert_eq!(crashed["isError"], json!(true));
    assert!(
        crashed["text"]
            .as_str()
            .unwrap()
            .starts_with("get_window_state failed: cua-driver stopped. If a call says")
    );
}

#[test]
fn gates_actions_over_http() {
    let dir = TempDir::new("cu-gate");
    let plugin = start(&dir);
    let click = json!({"tool": "click", "args": {"pid": 7, "window_id": 1}});
    let asked = gate(
        &plugin,
        json!({"tool": "computer_use__call", "args": click}),
    );
    assert_eq!(
        asked,
        json!({"ask": {
            "title": "Allow Computer Use?",
            "detail": "click {\"pid\":7,\"window_id\":1}",
            "options": [
                {"id": "computer_use_once", "label": "Allow once", "outcome": "allow"},
                {"id": "deny", "label": "Deny", "outcome": "deny"},
            ],
        }})
    );
    let once = gate(
        &plugin,
        json!({"tool": "computer_use__call", "args": click, "answer": "computer_use_once"}),
    );
    assert_eq!(once, json!({"allow": true}));
    let denied = gate(
        &plugin,
        json!({"tool": "computer_use__call", "args": click, "answer": "deny"}),
    );
    assert_eq!(denied, json!({"reason": "Computer Use action declined."}));
    let read = json!({"tool": "get_window_state", "args": {"pid": 7, "window_id": 1}});
    assert_eq!(
        gate(&plugin, json!({"tool": "computer_use__call", "args": read})),
        json!({"allow": true})
    );
    assert_eq!(
        gate(&plugin, json!({"tool": "other"})),
        json!({"allow": true})
    );
}

#[test]
fn refuses_bad_requests_and_callers_without_the_token() {
    let dir = TempDir::new("cu-auth");
    let plugin = start(&dir);
    let denied = plugin.request("POST", "/tools/describe", None, Some("{}"));
    assert_eq!((denied.status, denied.body.as_str()), (401, ""));
    assert_eq!(
        plugin
            .request("POST", "/gate", Some("Bearer nope"), Some("{}"))
            .status,
        401
    );
    assert_eq!(plugin.call("GET", "/health", None).status, 200);
    let bad = plugin.call("POST", "/tools/describe", Some("nope"));
    assert_eq!((bad.status, bad.body.as_str()), (400, "bad request\n"));
    assert_eq!(plugin.call("POST", "/gate", Some("")).status, 400);
    assert_eq!(
        plugin.call("POST", "/gate", Some(r#"{"tool":5}"#)).status,
        400
    );
    assert_eq!(
        plugin
            .call("POST", "/tools/call", Some(r#"{"chat":5}"#))
            .status,
        400
    );
    let unknown = plugin.call("POST", "/tools/other", Some("{}"));
    assert_eq!(
        (unknown.status, unknown.body.as_str()),
        (404, "404 page not found\n")
    );
    assert_eq!(plugin.call("POST", "/nope", Some("{}")).status, 404);
    let wrong = plugin.call("GET", "/gate", None);
    assert_eq!((wrong.status, wrong.header("allow")), (405, Some("POST")));
}

#[test]
fn stops_the_driver_when_terminated() {
    let dir = TempDir::new("cu-stop");
    let mut plugin = start(&dir);
    tool(&plugin, "describe", json!({}));
    assert!(plugin.stop());
}

#[test]
fn refuses_to_run_outside_polymux_or_with_an_unknown_driver() {
    let outside = std::process::Command::new(BINARY)
        .env_remove("POLYMUX_PLUGIN_PORT")
        .env_remove("POLYMUX_PLUGIN_TOKEN")
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(outside.code(), Some(1));
    let unknown = std::process::Command::new(BINARY)
        .env("POLYMUX_COMPUTER_DRIVER", "nope")
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        stderr.contains("polymux-computer-use can't start"),
        "{stderr}"
    );
    assert!(
        stderr.contains("use cua-driver or agent-desktop"),
        "{stderr}"
    );
}
