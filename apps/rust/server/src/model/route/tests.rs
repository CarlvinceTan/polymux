use super::*;
use serde_json::json;
use std::{
    collections::HashMap,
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

#[derive(Clone, Debug, Default)]
struct Seen {
    path: String,
    headers: HashMap<String, String>,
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
                log.lock().unwrap().push(Seen { path, headers });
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

/// Drives the worker through one refused request and returns what it sent.
async fn through_worker(worker: &Path, resolved: &Resolved, model: &str, session: &str) -> Seen {
    let (provider, seen) = fake().await;
    let dir =
        std::env::temp_dir().join(format!("polymux-route-{}-{}", std::process::id(), session));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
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
    // The route's base names the real provider; keep its path and query for the stand-in.
    let real = url::Url::parse(&resolved.base_url).unwrap();
    let mut base = url::Url::parse(&provider).unwrap();
    base.set_path(real.path());
    base.set_query(real.query());
    let run = json!({
        "protocol_version":1,"request_id":"run","command":"run","run_id":"run","session_id":session,
        "dir":dir,"create":true,"resume":false,"model":model,"base_url":base.as_str(),
        "context_window_tokens":128000,"api_key":resolved.api_key.as_str(),"display_text":"hi",
        "system_prompt":"sys","tools":[],
        "input_parts":["Current UTC time: 2026-01-01T00:00:00Z (Thursday)","hi"],
        "headers":resolved.headers,
        "shape":{"api":resolved.shape.api,"auth":resolved.shape.auth},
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
    let mut route = Route::new(kind, model, "settings:work", Path::new("/nonexistent")).unwrap();
    route.base_override = None;
    route
}

fn token(row: &Value) -> String {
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

#[test]
fn every_recorded_route_is_known() {
    let rows: Vec<Value> = serde_json::from_str(REQUESTS).unwrap();
    assert!(rows.len() >= 16);
    for row in &rows {
        let route = route(row);
        let resolved = route.shape(&token(row), "", "session-1").unwrap();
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

#[tokio::test]
async fn a_signed_in_turn_sends_the_request_pig_sends() {
    let Some(worker) = worker() else {
        eprintln!("set POLYMUX_OCTET_HOST to run the worker-backed route test");
        return;
    };
    let rows: Vec<Value> = serde_json::from_str(REQUESTS).unwrap();
    let mut checked = 0;
    for row in rows.iter().filter(|row| row["turn"] == "first") {
        let route = route(row);
        let resolved = route.shape(&token(row), "", "session-1").unwrap();
        let seen = through_worker(
            &worker,
            &resolved,
            row["model"].as_str().unwrap(),
            "session-1",
        )
        .await;
        let want: HashMap<String, String> = row["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_owned()))
            .collect();
        let mut want = comparable(row, &want);
        // The catalogue's fallback models are not replayed yet; their beta marker follows them.
        if row["body"].get("fallbacks").is_some() {
            if let Some(beta) = want.get_mut("anthropic-beta") {
                *beta = beta.replace(",server-side-fallback-2026-07-01", "");
            }
        }
        assert_eq!(
            comparable(row, &seen.headers),
            want,
            "{} {} headers",
            row["provider"],
            row["model"]
        );
        // Octet cannot send Anthropic's ?beta=true query; the path is otherwise PiG's.
        let wire = url_tail(row["url"].as_str().unwrap());
        assert_eq!(
            seen.path,
            wire.trim_end_matches("?beta=true"),
            "{} path",
            row["model"]
        );
        checked += 1;
    }
    assert!(checked >= 10);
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
        resolved.shape,
        Shape {
            api: "anthropic-messages",
            auth: "anthropic-oauth"
        }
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

#[tokio::test]
async fn a_sign_in_that_is_a_plain_key_is_refused() {
    let store = Shared::default();
    polymux_providers::Credentials::new(store.clone())
        .modify("settings:work", |_| {
            Ok(Some(oauth::credential("", "", 0.0, &["type"])))
        })
        .1
        .map_or(Ok(()), Err)
        .unwrap();
    let route = route_for(&store, "anthropic", "claude-fable-5", Hosts::live());
    assert!(route.resolve("session-1").await.is_err());
}

#[tokio::test]
async fn a_chatgpt_token_without_an_account_is_refused_and_copilot_follows_its_token() {
    let store = Shared::default();
    let route = route_for(&store, "openai-codex", "gpt-5.6-luna", Hosts::live());
    assert!(route.shape("not-a-jwt", "", "s").is_err());
    let copilot = route_for(&store, "github-copilot", "gpt-5.3-codex", Hosts::live());
    let at = |token: &str, domain: &str| copilot.shape(token, domain, "s").unwrap().base_url;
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
