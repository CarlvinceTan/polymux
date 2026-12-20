//! A pass-through proxy between the server's model client and tear's `llm` stand-in.
//! It counts requests, so `settle` can wait until every request the server started has
//! reached tear: a call tear sees late would change the next step's choices and break replay.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;

#[derive(Default)]
struct Counts {
    accepted: AtomicU64,
    forwarded: AtomicU64,
}

pub struct Proxy {
    pub url: String,
    counts: Arc<Counts>,
    stop: Arc<AtomicBool>,
    port: u16,
}

impl Proxy {
    /// Listens on a free loopback port and forwards each request to `upstream` ("host:port").
    pub fn start(upstream: String) -> std::io::Result<Proxy> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let counts = Arc::new(Counts::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (c, s) = (counts.clone(), stop.clone());
        thread::spawn(move || {
            for conn in listener.incoming() {
                if s.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let (c, up) = (c.clone(), upstream.clone());
                thread::spawn(move || {
                    c.accepted.fetch_add(1, Ordering::SeqCst);
                    let ok = forward(conn, &up, &c);
                    if !ok {
                        // Count a failed forward as done so settle doesn't wait on it forever.
                        c.forwarded.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        Ok(Proxy {
            url: format!("http://127.0.0.1:{port}"),
            counts,
            stop,
            port,
        })
    }

    /// Requests accepted from the server but not yet written to tear.
    pub fn pending(&self) -> u64 {
        let forwarded = self.counts.forwarded.load(Ordering::SeqCst);
        self.counts.accepted.load(Ordering::SeqCst) - forwarded
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// Reads one request (head plus Content-Length body), writes it upstream, then copies the
/// response back until upstream closes. tear answers with `Connection: close`.
fn forward(client: TcpStream, upstream: &str, counts: &Counts) -> bool {
    let mut reader = BufReader::new(client.try_clone().expect("clone"));
    let mut head = Vec::new();
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {}
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            length = v.trim().parse().unwrap_or(0);
        }
        // One request per connection: tear closes after each response.
        if lower.starts_with("connection:") {
            continue;
        }
        if line == "\r\n" {
            head.extend_from_slice(b"Connection: close\r\n\r\n");
            break;
        }
        head.extend_from_slice(line.as_bytes());
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return false;
    }
    let Ok(mut up) = TcpStream::connect(upstream) else {
        return false;
    };
    let _ = up.set_nodelay(true);
    if up
        .write_all(&head)
        .and_then(|_| up.write_all(&body))
        .and_then(|_| up.flush())
        .is_err()
    {
        return false;
    }
    counts.forwarded.fetch_add(1, Ordering::SeqCst);
    let mut client = client;
    let _ = std::io::copy(&mut up, &mut client);
    let _ = client.shutdown(Shutdown::Both);
    true
}

/// A whole OpenAI-style streamed chat completion that says `text`, as one tear `respond` part.
pub fn completion(text: &str) -> serde_json::Value {
    let chunk = |delta: serde_json::Value, finish: serde_json::Value| {
        serde_json::json!({
            "id": "tear", "object": "chat.completion.chunk", "created": 0, "model": "isolated",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
        })
    };
    let mut body = String::new();
    for frame in [
        chunk(
            serde_json::json!({ "role": "assistant", "content": text }),
            serde_json::Value::Null,
        ),
        chunk(serde_json::json!({}), serde_json::json!("stop")),
    ] {
        body.push_str(&format!("data: {frame}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    serde_json::json!({ "kind": "respond", "text": response })
}

/// A provider error response (429 or 5xx) as one tear `respond` part.
pub fn error(status: u16) -> serde_json::Value {
    let body = r#"{"error":{"message":"stand-in error","type":"server_error"}}"#;
    let reason = if status == 429 {
        "Too Many Requests"
    } else {
        "Internal Server Error"
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    serde_json::json!({ "kind": "respond", "text": response })
}

/// Cuts the connection, as a provider dropping mid-request.
pub fn cut() -> serde_json::Value {
    serde_json::json!({ "kind": "cut" })
}
