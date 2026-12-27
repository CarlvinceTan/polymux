//! The tool-call hot path: reading which gates bind a chat, and one gate round trip to a stub plugin on loopback.
//! `cargo bench --bench hotpath` prints divan's table, then p50/p99 over many round trips.

#![allow(dead_code)]

#[path = "../src/serve/hotpath.rs"]
mod hotpath;

use polymux_store::{NewAgent, Store, default_avatar};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const RECORD: &str = r#"{"title":"Permissions","state":"ready","kind":"scoped","manifest":{"name":"permissions","version":"0.3.0","kind":"scoped","provides":["gate"],"engines":{"plugins":7},"service":"bin/permissions"}}"#;

fn data_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("polymux-hotpath-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A store with four plugins, one of them a gate, active in 50 chats.
fn store() -> &'static Mutex<Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE.get_or_init(|| {
        let mut store = Store::open(&data_dir().join("polymux.db")).unwrap();
        let chats: Vec<String> = (0..50).map(|n| format!("bot{n}")).collect();
        for chat in &chats {
            store
                .create_agent(
                    NewAgent {
                        id: chat.clone(),
                        name: chat.clone(),
                        role: "Bot".into(),
                        prompt: String::new(),
                        provider: String::new(),
                        model: String::new(),
                        reasoning: String::new(),
                        avatar: default_avatar(),
                        creator: None,
                    },
                    None,
                    None,
                )
                .unwrap();
        }
        for name in ["canvas", "context", "permissions", "tailscale"] {
            store.save_plugin(name, RECORD).unwrap();
            store.set_plugin_chats(name, &chats).unwrap();
        }
        Mutex::new(store)
    })
}

static ROWS: hotpath::Rows<serde_json::Value> = hotpath::Rows::new();

fn parse(data: &str) -> Option<serde_json::Value> {
    serde_json::from_str(data).ok()
}

fn gates(rows: &[hotpath::Row<serde_json::Value>], chats: &[String]) -> usize {
    rows.iter()
        .filter(|row| chats.iter().any(|chat| row.chats.contains(chat)))
        .filter(|row| {
            row.info.as_ref().is_some_and(|info| {
                info["manifest"]["provides"]
                    .as_array()
                    .is_some_and(|p| p.iter().any(|p| p == "gate"))
            })
        })
        .count()
}

#[divan::bench]
fn gate_dispatch_cached() -> usize {
    let chats = ["bot7".to_owned(), "bot9".to_owned()];
    let store = store().lock().unwrap();
    let (_, rows) = ROWS.read(&store, parse).unwrap();
    gates(&rows, &chats)
}

#[divan::bench]
fn gate_dispatch_uncached() -> usize {
    let chats = ["bot7".to_owned(), "bot9".to_owned()];
    let store = store().lock().unwrap();
    let rows = hotpath::load(&store, &parse).unwrap();
    gates(&rows, &chats)
}

/// A plugin service that allows every call, on a free loopback port.
fn stub() -> &'static (tokio::runtime::Runtime, String) {
    static STUB: OnceLock<(tokio::runtime::Runtime, String)> = OnceLock::new();
    STUB.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let address = listener.local_addr().unwrap().to_string();
        runtime.spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { continue };
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(|_request| async {
                        Ok::<_, std::convert::Infallible>(hyper::Response::new(
                            http_body_util::Full::new(bytes::Bytes::from_static(b"{\"allow\":true}")),
                        ))
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (runtime, address)
    })
}

const BODY: &str = r#"{"chat":"bot7","agent":"bot7","dir":"/tmp/work","tool":"bash","args":{"command":"git status --short"}}"#;

async fn round_trip(address: &str) -> usize {
    hotpath::post(address, "token", "/gate", BODY.to_owned(), Duration::from_secs(3), 64 << 10)
        .await
        .map_or(0, |bytes| bytes.len())
}

#[divan::bench]
fn gate_round_trip(bencher: divan::Bencher) {
    let (runtime, address) = stub();
    bencher.bench_local(|| runtime.block_on(round_trip(address)));
}

const ARGS: &str = r#"{"command":"git status --short"}"#;

fn decisions() -> &'static hotpath::Decisions {
    static DECISIONS: OnceLock<hotpath::Decisions> = OnceLock::new();
    DECISIONS.get_or_init(|| {
        let decisions = hotpath::Decisions::new();
        let ticket = hotpath::Decisions::ticket(7, &[("permissions", "bot7")], &["bot7", "/tmp/work", "bash", ARGS]);
        decisions.settle(ticket, hotpath::Settled::Allow, 7);
        decisions
    })
}

/// A cached decision: cutting the call's ticket and finding it.
#[divan::bench]
fn decision_cache_hit() -> bool {
    let ticket = hotpath::Decisions::ticket(7, &[("permissions", "bot7")], &["bot7", "/tmp/work", "bash", ARGS]);
    decisions().get(&ticket).is_some()
}

/// Queuing one event for delivery, and the delivery side taking it.
#[divan::bench]
fn event_enqueue(bencher: divan::Bencher) {
    let (events, mut queue) = hotpath::Events::new();
    bencher.bench_local(|| {
        let queued = events.enqueue(hotpath::Event {
            event: "message.created",
            chat: "bot7".to_owned(),
            agent: String::new(),
            run: String::new(),
            message: "msg:0123456789abcdef".to_owned(),
            role: "assistant".to_owned(),
            status: String::new(),
        });
        let _ = queue.try_recv();
        queued
    });
}

/// What each gate call did before the shared client: build a client, then post.
async fn round_trip_new_client(address: &str) -> usize {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let Ok(response) = client
        .post(format!("http://{address}/gate"))
        .header("Authorization", "Bearer token")
        .body(BODY)
        .send()
        .await
    else {
        return 0;
    };
    response.bytes().await.map_or(0, |bytes| bytes.len())
}

#[divan::bench]
fn gate_round_trip_new_client(bencher: divan::Bencher) {
    let (runtime, address) = stub();
    bencher.bench_local(|| runtime.block_on(round_trip_new_client(address)));
}

/// p50 and p99 of `samples` timed calls, after a warm-up.
fn percentiles(samples: usize, mut call: impl FnMut()) -> (Duration, Duration) {
    for _ in 0..200 {
        call();
    }
    let mut times: Vec<Duration> = (0..samples)
        .map(|_| {
            let began = Instant::now();
            call();
            began.elapsed()
        })
        .collect();
    times.sort();
    (times[samples / 2], times[samples * 99 / 100])
}

fn main() {
    // Seeds on another thread, then runs untimed reads for 200 ms: macOS runs slower for a while after waiting on
    // F_FULLFSYNC, which every bench here would otherwise time.
    std::thread::scope(|scope| {
        scope.spawn(|| drop(store()));
    });
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(200) {
        std::hint::black_box(gate_dispatch_cached());
    }
    divan::main();
    let (runtime, address) = stub();
    let (p50, p99) = percentiles(5000, || {
        runtime.block_on(round_trip(address));
    });
    println!("gate round trip over loopback: p50 {p50:?}, p99 {p99:?}");
    let (p50, p99) = percentiles(2000, || {
        runtime.block_on(round_trip_new_client(address));
    });
    println!("gate round trip, a client per call (before): p50 {p50:?}, p99 {p99:?}");
    let (p50, p99) = percentiles(20000, || {
        std::hint::black_box(gate_dispatch_cached());
    });
    println!("gate dispatch (cached rows): p50 {p50:?}, p99 {p99:?}");
    let (p50, p99) = percentiles(20000, || {
        std::hint::black_box(decision_cache_hit());
    });
    println!("decision cache hit: p50 {p50:?}, p99 {p99:?}");
}
