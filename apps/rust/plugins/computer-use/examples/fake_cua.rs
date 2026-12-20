//! A stand-in for `cua-driver`, used by the tests: `mcp` speaks JSON-RPC on stdio and `serve`
//! listens on the socket it is given.

use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::os::unix::net::UnixListener;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("serve") {
        daemon(&args);
    } else {
        driver();
    }
}

/// Stands in for `cua-driver serve --embedded`: it listens on the socket it is given.
fn daemon(args: &[String]) {
    let socket = args
        .iter()
        .position(|arg| arg == "--socket")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_default();
    if std::env::var("CUA_DRIVER_EMBEDDED").as_deref() != Ok("1")
        || std::env::var("CUA_DRIVER_HOST_BUNDLE_ID")
            .unwrap_or_default()
            .is_empty()
    {
        std::process::exit(3);
    }
    let Ok(listener) = UnixListener::bind(&socket) else {
        std::process::exit(4);
    };
    for stream in listener.incoming() {
        drop(stream);
    }
}

fn driver() {
    let stdin = std::io::stdin();
    let mut ready = false;
    let answer = |id: &Value, result: Value| {
        println!("{}", json!({"jsonrpc": "2.0", "id": id, "result": result}));
        let _ = std::io::stdout().flush();
    };
    for line in stdin.lock().lines().map_while(Result::ok) {
        let message: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let id = &message["id"];
        let pid = &message["params"]["arguments"]["pid"];
        match message["method"].as_str().unwrap_or("") {
            "initialize" => {
                std::thread::sleep(Duration::from_millis(15));
                answer(
                    id,
                    json!({"instructions": "Read narrowly.", "capabilities": {"tools": {}}}),
                );
            }
            "notifications/initialized" => ready = true,
            "tools/list" => {
                if !ready {
                    std::process::exit(2);
                }
                answer(
                    id,
                    json!({"tools": [
                        {"name": "get_window_state", "description": "Snapshot a window. More detail here.", "inputSchema": {"type": "object"}},
                        {"name": "set_config", "description": "Change the driver.", "inputSchema": {"type": "object"}},
                    ]}),
                );
            }
            "tools/call" => match message["params"]["name"].as_str().unwrap_or("") {
                "get_window_state" => {
                    if pid == 98 {
                        std::thread::sleep(Duration::from_secs(10));
                    }
                    if pid == 99 {
                        std::process::exit(1);
                    }
                    answer(
                        id,
                        json!({
                            "content": [
                                {"type": "text", "text": format!("pid {pid} pid-of-process {}", std::process::id())},
                                {"type": "image", "data": "aGk=", "mimeType": "image/png"},
                            ],
                            "structuredContent": {"pid": pid},
                        }),
                    );
                }
                _ => answer(
                    id,
                    json!({"content": [{"type": "text", "text": "no such tool"}], "isError": true}),
                ),
            },
            _ => {}
        }
    }
}
