//! The binary over HTTP, started the way Polymux starts a plugin.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Plugin {
    child: Child,
    port: u16,
    data: std::path::PathBuf,
    _root: tempfile::TempDir,
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(token: &str) -> Plugin {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("permissions").join("data");
    std::fs::create_dir_all(&data).unwrap();
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_polymux-permissions"))
        .env("POLYMUX_PLUGIN_DATA", &data)
        .env("POLYMUX_PLUGIN_PORT", port.to_string())
        .env("POLYMUX_PLUGIN_TOKEN", token)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let plugin = Plugin {
        child,
        port,
        data,
        _root: root,
    };
    let until = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
        assert!(Instant::now() < until, "the plugin never listened");
        std::thread::sleep(Duration::from_millis(20));
    }
    plugin
}

struct Answer {
    status: u16,
    headers: String,
    body: String,
}

fn send(plugin: &Plugin, method: &str, path: &str, body: &str, token: &str) -> Answer {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, plugin.port)).unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    Answer {
        status,
        headers: head.to_ascii_lowercase(),
        body: body.to_string(),
    }
}

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap()
}

#[test]
fn rules_belong_to_their_chat() {
    let plugin = start("token");
    assert_eq!(
        send(&plugin, "GET", "/chats/a/rules", "", "wrong").status,
        401
    );
    assert_eq!(send(&plugin, "GET", "/health", "", "token").status, 200);
    let body = r#"{"rules":[{"id":"1","effect":"deny","kind":"tool","pattern":"bash"}]}"#;
    let saved = send(&plugin, "PUT", "/chats/a/rules", body, "token");
    assert_eq!(saved.status, 200);
    assert!(saved.headers.contains("content-type: application/json"));
    assert_eq!(json(&saved.body)["exposed"], false);
    assert!(saved.body.ends_with("}\n"));
    let gate = |chat: &str| {
        let input = format!(r#"{{"chat":"{chat}","tool":"bash","args":{{"command":"ls"}}}}"#);
        json(&send(&plugin, "POST", "/gate", &input, "token").body)["allow"]
            .as_bool()
            .unwrap()
    };
    assert!(!gate("a") && gate("b"), "rules reached the wrong chat");
    let file = std::fs::read_to_string(plugin.data.join("rules.json")).unwrap();
    assert!(
        file.starts_with("{\n  \"a\": [\n    {\n      \"id\": \"1\""),
        "{file}"
    );
    assert_eq!(
        send(&plugin, "PUT", "/chats/a/rules", r#"{"rules":[]}"#, "token").status,
        200
    );
    let listed = json(&send(&plugin, "GET", "/chats/a/rules", "", "token").body);
    assert_eq!(listed, serde_json::json!({"rules": [], "exposed": false}));
    assert!(gate("a"));
}

#[test]
fn bad_rules_are_refused() {
    let plugin = start("token");
    for (name, body) in [
        (
            "effect",
            r#"{"rules":[{"id":"1","effect":"maybe","kind":"tool","pattern":"x"}]}"#,
        ),
        (
            "kind",
            r#"{"rules":[{"id":"1","effect":"deny","kind":"mail","pattern":"x"}]}"#,
        ),
        (
            "no tool",
            r#"{"rules":[{"id":"1","effect":"deny","kind":"tool"}]}"#,
        ),
        ("no id", r#"{"rules":[{"effect":"deny","kind":"read"}]}"#),
        (
            "same id",
            r#"{"rules":[{"id":"1","effect":"deny","kind":"read"},{"id":"1","effect":"deny","kind":"write"}]}"#,
        ),
        ("not rules", "["),
    ] {
        let answer = send(&plugin, "PUT", "/chats/a/rules", body, "token");
        assert_eq!(answer.status, 400, "{name}");
    }
    let answer = send(
        &plugin,
        "PUT",
        "/chats/a/rules",
        r#"{"rules":[{"id":"1","effect":"maybe","kind":"tool","pattern":"x"}]}"#,
        "token",
    );
    assert_eq!(answer.body, "unknown effect \"maybe\"\n");
    assert!(answer.headers.contains("text/plain; charset=utf-8"));
}

#[test]
fn routes_and_errors() {
    let plugin = start("token");
    let unauthorised = send(&plugin, "GET", "/health", "", "nope");
    assert_eq!((unauthorised.status, unauthorised.body.as_str()), (401, ""));
    assert_eq!(
        send(&plugin, "GET", "/nothing", "", "token").body,
        "404 page not found\n"
    );
    let wrong = send(&plugin, "GET", "/gate", "", "token");
    assert_eq!(wrong.status, 405);
    assert!(wrong.headers.contains("allow: post"));
    let bad = send(&plugin, "POST", "/gate", "nope", "token");
    assert_eq!((bad.status, bad.body.as_str()), (400, "bad call\n"));
}

#[test]
fn rules_survive_a_restart_and_damage_stops_it() {
    let plugin = start("token");
    let body = r#"{"rules":[{"id":"1","effect":"deny","kind":"tool","pattern":"bash"}]}"#;
    assert_eq!(
        send(&plugin, "PUT", "/chats/a/rules", body, "token").status,
        200
    );
    let data = plugin.data.clone();
    let mut plugin = plugin;
    let _ = plugin.child.kill();
    let _ = plugin.child.wait();
    let mut again = Command::new(env!("CARGO_BIN_EXE_polymux-permissions"))
        .env("POLYMUX_PLUGIN_DATA", &data)
        .env("POLYMUX_PLUGIN_PORT", "0")
        .env("POLYMUX_PLUGIN_TOKEN", "t")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        again.try_wait().unwrap().is_none(),
        "a valid rules file stopped the service"
    );
    let _ = again.kill();
    let _ = again.wait();
    std::fs::write(data.join("rules.json"), "{").unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_polymux-permissions"))
        .env("POLYMUX_PLUGIN_DATA", &data)
        .env("POLYMUX_PLUGIN_PORT", "0")
        .env("POLYMUX_PLUGIN_TOKEN", "t")
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn needs_polymux_env() {
    let status = Command::new(env!("CARGO_BIN_EXE_polymux-permissions"))
        .env_clear()
        .env("POLYMUX_PLUGIN_DATA", std::env::temp_dir())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}
