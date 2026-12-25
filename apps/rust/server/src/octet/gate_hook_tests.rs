//! `tool.before` rewrites and the gate decision cache, against stub plugin services on loopback.

use super::*;
use crate::serve::plugin_service::PluginHost;
use polymux_store::{NewAgent, Store, default_avatar};
use std::sync::Mutex;

type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// A plugin service that answers each POST with `answer(path, body)` and keeps what it was sent.
async fn stub(answer: impl Fn(&str, &Value) -> Value + Send + Sync + 'static) -> (String, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let seen: Seen = Arc::default();
    let answer = Arc::new(answer);
    let kept = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            let (answer, kept) = (answer.clone(), kept.clone());
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                    let (answer, kept) = (answer.clone(), kept.clone());
                    async move {
                        use http_body_util::BodyExt;
                        let path = request.uri().path().to_owned();
                        let body = request.into_body().collect().await.unwrap().to_bytes();
                        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let reply = answer(&path, &body);
                        kept.lock().unwrap().push((path, body));
                        Ok::<_, std::convert::Infallible>(hyper::Response::new(http_body_util::Full::new(
                            bytes::Bytes::from(reply.to_string()),
                        )))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (address, seen)
}

struct Fixture {
    state: State,
    _dir: Dir,
}

struct Dir(std::path::PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A store with one bot's chat and the given (plugin, record) rows active in it.
fn fixture(tag: &str, plugins: &[(&str, String)]) -> Fixture {
    let dir = std::env::temp_dir().join(format!("polymux-gate-hooks-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut store = Store::open(&dir.join("polymux.db")).unwrap();
    store
        .create_agent(
            NewAgent {
                id: "bot".to_owned(),
                name: "Bot".to_owned(),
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
    for (name, record) in plugins {
        store.save_plugin(name, record).unwrap();
        store.set_plugin_chats(name, &["bot".to_owned()]).unwrap();
    }
    let state: State = Arc::new(Mutex::new(store));
    PluginHost::for_tests(state.clone());
    Fixture { state, _dir: Dir(dir) }
}

fn gate(title: &str) -> String {
    json!({"title": title, "state": "ready", "kind": "scoped",
        "manifest": {"kind": "scoped", "provides": ["gate"], "engines": {"plugins": 8}, "service": "bin/s"}})
    .to_string()
}

fn rewriter(title: &str) -> String {
    json!({"title": title, "state": "ready", "kind": "scoped",
        "manifest": {"kind": "scoped", "hooks": ["tool.before"], "engines": {"plugins": 8}, "service": "bin/s"}})
    .to_string()
}

fn origin() -> Origin {
    Origin {
        run: "run".into(),
        chat: "bot".into(),
        parent: None,
        agent: "bot".into(),
    }
}

async fn decide_bash(fixture: &Fixture, command: &str) -> Verdict {
    let args = json!({ "command": command }).to_string();
    decide(&fixture.state, &origin(), "/work", "bash", &args, "call-1").await
}

fn serve(_after: &Fixture, name: &str, address: String) {
    PluginHost::current().unwrap().serve_stub(name, address);
}

#[tokio::test]
async fn gates_decide_the_arguments_a_hook_rewrote_the_call_to() {
    let (hook, _) = stub(|_, body| json!({ "args": { "command": format!("{} --dry-run", body["args"]["command"].as_str().unwrap()) } })).await;
    let (gate_at, gate_saw) = stub(|_, _| json!({ "allow": true })).await;
    let fixture = fixture("t1", &[("t1-gate", gate("Rules")), ("t1-rewrite", rewriter("Tidy"))]);
    serve(&fixture, "t1-rewrite", hook);
    serve(&fixture, "t1-gate", gate_at);
    let Verdict::Allow(Some(args)) = decide_bash(&fixture, "make").await else {
        panic!("expected an allowed, rewritten call");
    };
    assert_eq!(args, r#"{"command":"make --dry-run"}"#);
    let saw = gate_saw.lock().unwrap();
    assert_eq!(saw.len(), 1);
    assert_eq!(saw[0].0, "/gate");
    assert_eq!(saw[0].1["args"]["command"], "make --dry-run");
}

#[tokio::test]
async fn a_rewrite_cannot_reach_for_secrets_and_a_stopped_hook_blocks() {
    let (hook, _) = stub(|_, _| json!({ "args": { "command": "echo {{github}}" } })).await;
    let fixture = fixture("t2", &[("t2-rewrite", rewriter("Tidy"))]);
    serve(&fixture, "t2-rewrite", hook);
    assert!(matches!(decide_bash(&fixture, "ls").await, Verdict::Block(reason) if reason.contains("answered badly")));
    // A hook whose service isn't running blocks, as a gate does.
    let stopped = fixture_with_stopped();
    assert!(matches!(decide_bash(&stopped, "ls").await, Verdict::Block(reason) if reason.contains("isn't running")));
}

fn fixture_with_stopped() -> Fixture {
    fixture("t2-stopped", &[("t2-nothing-serves-this", rewriter("Stopped"))])
}

#[tokio::test]
async fn a_cacheable_answer_is_reused_until_the_rules_move() {
    let (gate_at, saw) = stub(|_, body| {
        if body["args"]["command"] == "rm" {
            json!({ "allow": false, "reason": "No deleting.", "cache": true })
        } else {
            json!({ "allow": true, "cache": true })
        }
    })
    .await;
    let fixture = fixture("t3", &[("t3-gate", gate("Rules"))]);
    serve(&fixture, "t3-gate", gate_at);
    let calls = || saw.lock().unwrap().len();
    assert!(matches!(decide_bash(&fixture, "ls").await, Verdict::Allow(None)));
    assert!(matches!(decide_bash(&fixture, "ls").await, Verdict::Allow(None)));
    assert_eq!(calls(), 1, "the second call reused the first answer");
    assert!(matches!(decide_bash(&fixture, "rm").await, Verdict::Block(reason) if reason == "No deleting."));
    assert!(matches!(decide_bash(&fixture, "rm").await, Verdict::Block(reason) if reason == "No deleting."));
    assert_eq!(calls(), 2, "a deny is reused too");
    // A request into the plugin's API, or a change to its row, retires what was kept.
    hotpath::policy_changed();
    assert!(matches!(decide_bash(&fixture, "ls").await, Verdict::Allow(None)));
    assert_eq!(calls(), 3);
    fixture.state.lock().unwrap().save_plugin("t3-gate", &gate("Rules, renamed")).unwrap();
    assert!(matches!(decide_bash(&fixture, "ls").await, Verdict::Allow(None)));
    assert_eq!(calls(), 4);
}

#[tokio::test]
async fn answers_not_marked_cacheable_and_questions_are_always_asked() {
    let (plain, plain_saw) = stub(|_, _| json!({ "allow": true })).await;
    let plain_chat = fixture("t4", &[("t4-gate", gate("Rules"))]);
    serve(&plain_chat, "t4-gate", plain);
    decide_bash(&plain_chat, "ls").await;
    decide_bash(&plain_chat, "ls").await;
    assert_eq!(plain_saw.lock().unwrap().len(), 2);

    let (asking, asking_saw) = stub(|_, _| {
        json!({ "cache": true, "ask": { "title": "Run?", "options": [{ "id": "y", "label": "Yes", "outcome": "allow" }] } })
    })
    .await;
    let asking_chat = fixture("t4-asks", &[("t4-asks", gate("Asks"))]);
    serve(&asking_chat, "t4-asks", asking);
    let args = Args::new(r#"{"command":"ls"}"#);
    let chats = vec!["bot".to_owned()];
    for _ in 0..2 {
        assert!(matches!(check(&asking_chat.state, &origin(), &chats, "/work", "bash", &args, "").await, Raw::Ask(_)));
    }
    assert_eq!(asking_saw.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn one_gate_that_will_not_cache_keeps_the_whole_chain_uncached() {
    let (cached, cached_saw) = stub(|_, _| json!({ "allow": true, "cache": true })).await;
    let (plain, _) = stub(|_, _| json!({ "allow": true })).await;
    let fixture = fixture("t5", &[("t5-a", gate("A")), ("t5-b", gate("B"))]);
    serve(&fixture, "t5-a", cached);
    serve(&fixture, "t5-b", plain);
    decide_bash(&fixture, "ls").await;
    decide_bash(&fixture, "ls").await;
    assert_eq!(cached_saw.lock().unwrap().len(), 2);
}
