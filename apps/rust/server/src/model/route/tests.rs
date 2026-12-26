use super::*;
use serde_json::json;
use std::{
    collections::HashMap,
    io::Read as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    time::timeout,
};

const REQUESTS: &str = include_str!("../../../tests/oauth-requests.json");
const KEY_REQUESTS: &str = include_str!("../../../tests/key-requests.json");

#[derive(Clone, Debug, Default)]
struct Seen {
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// A loopback server that records the first request and refuses it.
async fn fake() -> (String, Arc<Mutex<Vec<Seen>>>) {
    fake_replying(401, r#"{"error":{"message":"fixture rejection"}}"#).await
}

/// A loopback server that records each request and answers it the same way.
async fn fake_replying(code: u16, reply: &'static str) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let log = log.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, mut body) = loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break (
                            String::from_utf8_lossy(&raw[..at]).into_owned(),
                            raw[at + 4..].to_vec(),
                        );
                    }
                };
                let mut lines = head.lines();
                let path = lines
                    .next()
                    .unwrap_or_default()
                    .split(' ')
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let headers: HashMap<String, String> = lines
                    .filter_map(|line| line.split_once(':'))
                    .map(|(name, value)| (name.trim().to_lowercase(), value.trim().to_owned()))
                    .collect();
                let length: usize = headers
                    .get("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                while body.len() < length {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..n]);
                }
                if headers.get("content-encoding").is_some_and(|v| v == "zstd") {
                    let mut plain = Vec::new();
                    ruzstd::decoding::StreamingDecoder::new(body.as_slice())
                        .unwrap()
                        .read_to_end(&mut plain)
                        .unwrap();
                    body = plain;
                }
                log.lock().unwrap().push(Seen {
                    path,
                    headers,
                    body,
                });
                let _ = stream
                    .write_all(
                        format!(
                            "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                            reply.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });
    (base, seen)
}

/// One recorded conversation, as the worker is given it.
struct Case<'a> {
    row: &'a Value,
    session: &'a str,
}

/// Drives the worker through one refused request and returns what it sent.
async fn through_worker(worker: &Path, resolved: &Resolved, case: &Case<'_>) -> Seen {
    let (row, session) = (case.row, case.session);
    let model = row["model"].as_str().unwrap();
    let (provider, seen) = fake().await;
    let dir =
        std::env::temp_dir().join(format!("polymux-route-{}-{}", std::process::id(), session));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = crate::sys::canonicalize(&dir).unwrap();
    let history = row["history"].as_array().filter(|h| !h.is_empty());
    if let Some(history) = history {
        let mut import = Command::new(worker)
            .current_dir(&dir)
            .env_clear()
            .env("HOME", &dir)
            .env("PATH", "/usr/bin:/bin")
            .args([
                "--import-pig",
                &format!("{session}.jsonl"),
                "durable:1",
                "agent",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut input = import.stdin.take().unwrap();
        input
            .write_all(serde_json::to_string(history).unwrap().as_bytes())
            .await
            .unwrap();
        drop(input);
        assert!(
            import.wait().await.unwrap().success(),
            "history import failed"
        );
    }
    let mut child = Command::new(worker)
        .current_dir(&dir)
        .env_clear()
        .env("HOME", &dir)
        .env("PATH", "/usr/bin:/bin")
        .env("OCTET_CACHE_WARMING", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    input
        .write_all(b"{\"protocol_version\":1,\"request_id\":\"hello\",\"command\":\"hello\"}\n")
        .await
        .unwrap();
    let hello = output.next_line().await.unwrap().unwrap();
    assert!(
        hello.contains("\"provider_shapes\":true"),
        "worker lacks provider shapes: {hello}"
    );
    // The route's base names the real provider; keep its path for the stand-in.
    let real = url::Url::parse(&resolved.base_url).unwrap();
    let mut base = url::Url::parse(&provider).unwrap();
    base.set_path(real.path());
    base.set_query(real.query());
    let tools: Vec<Value> = row["tools"].as_array().cloned().unwrap_or_default();
    let prompt = row["prompt"].as_str().unwrap();
    let run = json!({
        "protocol_version":1,"request_id":"run","command":"run","run_id":"run","session_id":session,
        "dir":dir,"create":history.is_none(),"resume":history.is_some(),"model":model,"base_url":base.as_str(),
        "context_window_tokens":resolved.window,"api_key":resolved.api_key.as_str(),"display_text":prompt,
        "system_prompt":row["system"],"tools":tools,"image_input":resolved.shape.facts["image"].as_bool().unwrap_or(false),
        "input_parts":[row["clock"], prompt],
        "headers":resolved.headers,
        "shape":resolved.shape,
        "output_cap":resolved.max_output_tokens,
        "thinking":resolved.thinking,
    });
    input
        .write_all(format!("{run}\n").as_bytes())
        .await
        .unwrap();
    let mut last = String::new();
    let _ = timeout(Duration::from_secs(20), async {
        while let Ok(Some(line)) = output.next_line().await {
            last = line.clone();
            if line.contains("final_result") {
                break;
            }
        }
    })
    .await;
    drop(input);
    let _ = child.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
    let got = seen.lock().unwrap().first().cloned();
    got.unwrap_or_else(|| panic!("the worker sent no request: {last}"))
}

fn worker() -> Option<PathBuf> {
    std::env::var_os("POLYMUX_OCTET_HOST").map(PathBuf::from)
}

fn route(row: &Value) -> Route {
    let (kind, model) = (
        row["provider"].as_str().unwrap(),
        row["model"].as_str().unwrap(),
    );
    let mut route = Route::new(kind, model, "settings:work", Path::new("/nonexistent"))
        .unwrap()
        .with_reasoning(row["thinking"].as_str().unwrap_or(""));
    route.base_override = None;
    route
}

fn token(row: &Value) -> String {
    if row["refused"].is_string() {
        return format!("key-{}", row["provider"].as_str().unwrap());
    }
    let headers = &row["headers"];
    if let Some(key) = headers["x-api-key"].as_str() {
        return key.to_owned();
    }
    headers["authorization"]
        .as_str()
        .unwrap()
        .trim_start_matches("Bearer ")
        .to_owned()
}

/// What the recorded request and the worker's must agree on.
fn comparable(row: &Value, headers: &HashMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter(|(name, _)| {
            !["host", "content-length", "accept-encoding", "connection"].contains(&name.as_str())
        })
        .map(|(name, value)| {
            let value = match value.find(" (") {
                Some(at) if name == "user-agent" && value.starts_with("pig/") => {
                    format!("{} (os)", &value[..at])
                }
                _ => value.clone(),
            };
            (name.clone(), value)
        })
        .chain(std::iter::empty())
        .filter(|_| row.is_object())
        .collect()
}

fn url_tail(url: &str) -> String {
    let parsed = url::Url::parse(url).unwrap();
    match parsed.query() {
        Some(query) => format!("{}?{query}", parsed.path()),
        None => parsed.path().to_owned(),
    }
}

fn recorded() -> Vec<Value> {
    let mut rows: Vec<Value> = serde_json::from_str(REQUESTS).unwrap();
    let keyed: Vec<Value> = serde_json::from_str(KEY_REQUESTS).unwrap();
    assert!(keyed.iter().any(|row| row["provider"] == "deepseek"));
    rows.extend(
        keyed
            .into_iter()
            .filter(|row| known(row["provider"].as_str().unwrap())),
    );
    rows
}

fn oauth(row: &Value) -> bool {
    row["cred"] == "oauth"
}

#[test]
fn sol_routes_keep_provider_limits_and_auth_separate() {
    let sol = |kind| route(&json!({"provider":kind,"model":"gpt-6.2-sol","thinking":"minimal"}));
    let api = sol("openai").shape("test", "", "", false).unwrap();
    assert_eq!(api.shape.api, "openai-responses");
    assert_eq!(api.window, 272_000);
    assert_eq!(api.thinking.as_deref(), Some("low"));
    assert_eq!(api.max_output_tokens, 128_000);
    let codex = sol("openai-codex");
    assert!(codex.shape("test", "", "", false).is_err());
    let sample = recorded()
        .into_iter()
        .find(|row| row["provider"] == "openai-codex" && oauth(row) && !row["refused"].is_string())
        .unwrap();
    let signed_in = codex.shape(&token(&sample), "", "", true).unwrap();
    assert_eq!(signed_in.shape.api, "codex-responses");
    assert_eq!(signed_in.window, 500_000);
    assert_eq!(signed_in.thinking.as_deref(), Some("minimal"));
    assert_eq!(signed_in.max_output_tokens, 128_000);
    assert!(Route::new("github-copilot", "gpt-6.2-sol", "work", Path::new(".")).is_err());
}

#[test]
fn every_recorded_route_is_known() {
    let rows = recorded();
    assert!(rows.len() >= 100);
    for row in &rows {
        let route = route(row);
        let shaped = route.shape(&token(row), "", "session-1", oauth(row));
        // A stored key on a provider PiG has no key for is no request at all.
        if row["refused"].is_string() {
            assert!(
                shaped.is_err(),
                "{} {} {}",
                row["provider"],
                row["model"],
                row["cred"]
            );
            continue;
        }
        let resolved = shaped.unwrap();
        assert_eq!(resolved.api_key.as_str(), token(row));
        // The base the route names is the one the recorded request went to.
        let wire = url_tail(row["url"].as_str().unwrap());
        let host = url::Url::parse(row["url"].as_str().unwrap()).unwrap();
        let base = url::Url::parse(&resolved.base_url).unwrap();
        assert_eq!(base.host_str(), host.host_str(), "{}", row["model"]);
        assert!(
            wire.starts_with(base.path().trim_end_matches('/')),
            "{} {wire}",
            base.path()
        );
    }
}

/// Every difference between a recorded PiG request and what the worker sent for the same conversation.
async fn differences(worker: &Path, row: &Value) -> Vec<String> {
    let route = route(row);
    let resolved = route
        .shape(&token(row), "", "session-1", oauth(row))
        .unwrap();
    let case = Case {
        row,
        session: "session-1",
    };
    let seen = through_worker(worker, &resolved, &case).await;
    let mut out = Vec::new();
    let want: HashMap<String, String> = row["headers"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_owned()))
        .collect();
    let want = comparable(row, &want);
    let got = comparable(row, &seen.headers);
    for name in want
        .keys()
        .chain(got.keys().filter(|n| !want.contains_key(*n)))
    {
        if want.get(name) != got.get(name) {
            out.push(format!(
                "header {name}: pig {:?} rust {:?}",
                want.get(name),
                got.get(name)
            ));
        }
    }
    let wire = url_tail(row["url"].as_str().unwrap());
    if seen.path != wire {
        out.push(format!("path: pig {wire} rust {}", seen.path));
    }
    let got: Value = serde_json::from_slice(&seen.body).unwrap_or(Value::Null);
    json_diff("", &row["body"], &got, &mut out);
    out
}

/// A loopback provider that answers each request with the next canned stream.
async fn fake_streaming(replies: Vec<String>) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let log = seen.clone();
    tokio::spawn(async move {
        for reply in replies {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let (head, mut body) = loop {
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                raw.extend_from_slice(&chunk[..n]);
                if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break (
                        String::from_utf8_lossy(&raw[..at]).into_owned(),
                        raw[at + 4..].to_vec(),
                    );
                }
            };
            let headers: HashMap<String, String> = head
                .lines()
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.trim().to_lowercase(), value.trim().to_owned()))
                .collect();
            let length: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            while body.len() < length {
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            log.lock().unwrap().push(Seen {
                path: String::new(),
                headers,
                body,
            });
            let _ = stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                    .as_bytes(),
                )
                .await;
        }
    });
    (base, seen)
}

/// A turn that calls a tool and then answers makes two provider requests; the
/// worker asks the host for the sign-in before every request after the first, so
/// a token that ran out in between is never sent.
#[tokio::test]
async fn a_long_turn_asks_for_the_sign_in_before_every_request() {
    let Some(worker) = worker() else { return };
    let call = r#"data: {"id":"c","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{\"q\":\"x\"}"}}]},"finish_reason":null}]}

data: {"id":"c","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
    let answer = r#"data: {"id":"c","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"done"},"finish_reason":null}]}

data: {"id":"c","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]

"#;
    let (provider, seen) = fake_streaming(vec![call.to_owned(), answer.to_owned()]).await;
    let row = recorded()
        .into_iter()
        .find(|row| {
            row["provider"] == "kimi-coding" && row["cred"] == "key" && row["turn"] == "first"
        })
        .unwrap();
    let resolved = route(&row)
        .shape("key-one", "", "session-1", false)
        .unwrap();
    let dir = std::env::temp_dir().join(format!("polymux-refresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = crate::sys::canonicalize(&dir).unwrap();
    let mut child = Command::new(&worker)
        .current_dir(&dir)
        .env_clear()
        .env("HOME", &dir)
        .env("PATH", "/usr/bin:/bin")
        .env("OCTET_CACHE_WARMING", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    input
        .write_all(b"{\"protocol_version\":1,\"request_id\":\"hello\",\"command\":\"hello\"}\n")
        .await
        .unwrap();
    let hello = output.next_line().await.unwrap().unwrap();
    assert!(hello.contains("\"credential_refresh\":true"), "{hello}");
    let mut base = url::Url::parse(&provider).unwrap();
    base.set_path(url::Url::parse(&resolved.base_url).unwrap().path());
    let run = json!({
        "protocol_version":1,"request_id":"run","command":"run","run_id":"run","session_id":"session-1",
        "dir":dir,"create":true,"resume":false,"model":row["model"],"base_url":base.as_str(),
        "context_window_tokens":resolved.window,"api_key":resolved.api_key.as_str(),"display_text":"hi",
        "system_prompt":"sys",
        "tools":[{"name":"lookup","description":"Look a thing up.","parameters":{"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}}],
        "input_parts":[row["clock"], "hi"],
        "headers":resolved.headers,"shape":resolved.shape,
        "output_cap":resolved.max_output_tokens,"refresh_credentials":true,
    });
    input
        .write_all(format!("{run}\n").as_bytes())
        .await
        .unwrap();
    let mut asked = 0;
    let finished = timeout(Duration::from_secs(30), async {
        while let Ok(Some(line)) = output.next_line().await {
            let frame: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            match frame["type"].as_str() {
                Some("credential") => {
                    asked += 1;
                    let reply = json!({"type":"credential","api_key":format!("key-{}", asked + 1)});
                    input
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                }
                Some("tool_call") => {
                    let reply =
                        json!({"type":"tool_result","call_id":frame["call_id"],"content":"found"});
                    input
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                }
                Some("final_result") => return frame,
                _ => {}
            }
        }
        Value::Null
    })
    .await
    .unwrap();
    let _ = child.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(finished["data"]["status"], "completed", "{finished}");
    assert_eq!(
        asked, 1,
        "the first request keeps the sign-in the run began with; the next asks again"
    );
    let seen = seen.lock().unwrap();
    let bearers: Vec<_> = seen
        .iter()
        .map(|s| s.headers["authorization"].clone())
        .collect();
    assert_eq!(bearers, ["Bearer key-one", "Bearer key-2"]);
}

#[tokio::test]
async fn a_signed_in_turn_sends_the_request_pig_sends() {
    let Some(worker) = worker() else {
        eprintln!("set POLYMUX_OCTET_HOST to run the worker-backed route test");
        return;
    };
    let only = std::env::var("POLYMUX_ROUTE_ONLY").ok();
    let mut checked = 0;
    let mut failures = Vec::new();
    for row in recorded().iter().filter(|row| !row["refused"].is_string()) {
        let name = format!(
            "{} {} {} {}",
            row["provider"].as_str().unwrap(),
            row["model"].as_str().unwrap(),
            row["cred"].as_str().unwrap(),
            row["turn"].as_str().unwrap()
        );
        if only
            .as_ref()
            .is_some_and(|only| !name.contains(only.as_str()))
        {
            continue;
        }
        let diff = differences(&worker, row).await;
        if !diff.is_empty() {
            failures.push(format!("== {name}\n   {}", diff.join("\n   ")));
        }
        checked += 1;
    }
    assert!(checked >= if only.is_some() { 1 } else { 10 });
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Every path where two JSON values differ.
fn json_diff(path: &str, want: &Value, got: &Value, out: &mut Vec<String>) {
    match (want, got) {
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
                let at = format!("{path}/{key}");
                // A gateway message carries the moment it was made; PiG's recorder stamps zero.
                if key == "timestamp" && path.starts_with("/context/messages/") {
                    continue;
                }
                match (a.get(key), b.get(key)) {
                    (Some(x), Some(y)) => json_diff(&at, x, y, out),
                    (Some(x), None) => out.push(format!("body {at}: pig {x} rust missing")),
                    (None, Some(y)) => out.push(format!("body {at}: pig missing rust {y}")),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                json_diff(&format!("{path}/{i}"), x, y, out);
            }
        }
        _ if want != got => out.push(format!("body {path}: pig {want} rust {got}")),
        _ => {}
    }
}

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<polymux_providers::MemoryStore>>);

impl polymux_providers::SecretStore for Shared {
    fn set(&mut self, id: &str, value: &[u8]) -> std::result::Result<(), String> {
        self.0.lock().unwrap().set(id, value)
    }
    fn get(&mut self, id: &str) -> std::result::Result<Vec<u8>, String> {
        self.0.lock().unwrap().get(id)
    }
    fn delete(&mut self, id: &str) -> std::result::Result<(), String> {
        self.0.lock().unwrap().delete(id)
    }
}

fn signed_in(store: &Shared, kind: &str, access: &str, expires: f64) {
    let credential = oauth::credential(
        access,
        "refresh-1",
        expires,
        &["type", "refresh", "access", "expires"],
    );
    polymux_providers::Credentials::new(store.clone())
        .modify("settings:work", |_| Ok(Some(credential)))
        .1
        .map_or(Ok(()), Err)
        .unwrap();
    let _ = kind;
}

fn route_for(store: &Shared, kind: &str, model: &str, hosts: Hosts) -> Route {
    let handle = store.clone();
    Route {
        source: Source::custom(move || Box::new(handle.clone())),
        hosts,
        ..Route::new(kind, model, "work", Path::new("/nonexistent")).unwrap()
    }
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64
}

#[tokio::test]
async fn a_turn_refreshes_a_sign_in_about_to_expire_and_keeps_the_new_one() {
    let (token, asked) = fake_replying(
        200,
        r#"{"access_token":"fresh-access","refresh_token":"refresh-2","expires_in":3600}"#,
    )
    .await;
    let mut hosts = Hosts::live();
    hosts.anthropic_token = format!("{token}/token");
    let store = Shared::default();
    // Inside the five-minute margin: PiG refreshes before the request.
    signed_in(&store, "anthropic", "stale-access", now_ms() + 60_000.0);
    let route = route_for(&store, "anthropic", "claude-fable-5", hosts.clone());
    let resolved = route.resolve("session-1").await.unwrap();
    assert_eq!(resolved.api_key.as_str(), "fresh-access");
    assert_eq!(
        (resolved.shape.api, resolved.shape.auth),
        ("anthropic-messages", "anthropic-oauth")
    );
    assert_eq!(asked.lock().unwrap().len(), 1);
    // The rotated credential was stored: the next turn needs no refresh.
    let again = route.resolve("session-1").await.unwrap();
    assert_eq!(again.api_key.as_str(), "fresh-access");
    assert_eq!(asked.lock().unwrap().len(), 1);
    let stored = polymux_providers::Credentials::new(store)
        .read("work")
        .unwrap()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&stored.refresh), "refresh-2");
}

#[tokio::test]
async fn a_failed_refresh_stops_the_turn_and_keeps_the_old_sign_in() {
    let (token, _) = fake_replying(400, r#"{"error":"invalid_grant"}"#).await;
    let mut hosts = Hosts::live();
    hosts.anthropic_token = format!("{token}/token");
    let store = Shared::default();
    signed_in(&store, "anthropic", "stale-access", now_ms() - 1000.0);
    let route = route_for(&store, "anthropic", "claude-fable-5", hosts);
    assert!(route.resolve("session-1").await.is_err());
    let stored = polymux_providers::Credentials::new(store)
        .read("work")
        .unwrap()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&stored.access), "stale-access");
}

/// A stored API key on a built-in provider, as PiG reads it.
fn keyed(store: &Shared, key: &str) {
    polymux_providers::Credentials::new(store.clone())
        .modify("settings:work", |_| {
            Ok(Some(polymux_providers::Credential::api_key(key)))
        })
        .1
        .map_or(Ok(()), Err)
        .unwrap();
}

#[tokio::test]
async fn a_stored_api_key_is_the_credential_of_a_built_in_provider() {
    let store = Shared::default();
    keyed(&store, "sk-ant-api03-plain");
    let route = route_for(&store, "anthropic", "claude-fable-5", Hosts::live());
    let resolved = route.resolve("session-1").await.unwrap();
    assert_eq!(resolved.api_key.as_str(), "sk-ant-api03-plain");
    // A key is no subscription: no Claude Code identity, and the key rides x-api-key.
    assert_eq!(resolved.shape.auth, "x-api-key");
    assert!(!resolved.headers.contains_key("x-app"));
    assert!(resolved.headers["user-agent"].starts_with("pig/"));
    // PiG's Codex backend has only a sign-in.
    let codex = route_for(&store, "openai-codex", "gpt-5.6-luna", Hosts::live());
    assert!(codex.resolve("session-1").await.is_err());
    // A credential of no type is no credential.
    polymux_providers::Credentials::new(store.clone())
        .modify("settings:work", |_| {
            Ok(Some(polymux_providers::Credential::default()))
        })
        .1
        .map_or(Ok(()), Err)
        .unwrap();
    assert!(route.resolve("session-1").await.is_err());
}

#[tokio::test]
async fn a_chatgpt_token_without_an_account_is_refused_and_copilot_follows_its_token() {
    let store = Shared::default();
    let route = route_for(&store, "openai-codex", "gpt-5.6-luna", Hosts::live());
    assert!(route.shape("not-a-jwt", "", "s", true).is_err());
    let copilot = route_for(&store, "github-copilot", "gpt-5.3-codex", Hosts::live());
    let at = |token: &str, domain: &str| copilot.shape(token, domain, "s", true).unwrap().base_url;
    assert_eq!(
        at("proxy-ep=proxy.example.test;x", ""),
        "https://api.example.test"
    );
    assert_eq!(
        at("plain", "corp.example"),
        "https://copilot-api.corp.example"
    );
    assert_eq!(at("plain", ""), "https://api.individual.githubcopilot.com");
}
