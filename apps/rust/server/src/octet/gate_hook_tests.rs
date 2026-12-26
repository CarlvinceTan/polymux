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

fn store_link(store: &mut Store, plugin: &str, handle: &str, code: &str) -> polymux_store::Linked {
    store.channel_link(plugin, handle, code).unwrap()
}

/// Approves an owner's pending link as the owner does in the app.
fn owned(store: &mut Store, linked: polymux_store::Linked) {
    if let polymux_store::Linked::Pending { id, thread } = linked {
        store.channel_decide(&thread, &format!("{}{id}", polymux_store::LINK_CARD), true).unwrap();
    }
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
    // Other tests running alongside retire the shared cache now and then, so a pair of the same call counts as
    // reused once it asks the gate only once, within a few tries.
    let reused = |command: &'static str| {
        let fixture = &fixture;
        let calls = &calls;
        async move {
            for _ in 0..5 {
                hotpath::policy_changed();
                let before = calls();
                let first = decide_bash(fixture, command).await;
                decide_bash(fixture, command).await;
                if calls() == before + 1 {
                    return first;
                }
            }
            panic!("{command} was asked again every time");
        }
    };
    assert!(matches!(reused("ls").await, Verdict::Allow(None)), "the second call reused the first answer");
    assert!(matches!(reused("rm").await, Verdict::Block(reason) if reason == "No deleting."), "a deny is reused too");
    // A request into the plugin's API, or a change to its row, retires what was kept.
    decide_bash(&fixture, "ls").await;
    hotpath::policy_changed();
    let before = calls();
    assert!(matches!(decide_bash(&fixture, "ls").await, Verdict::Allow(None)));
    assert_eq!(calls(), before + 1, "a policy change retires the kept answer");
    decide_bash(&fixture, "ls").await;
    let before = calls();
    fixture.state.lock().unwrap().save_plugin("t3-gate", &gate("Rules, renamed")).unwrap();
    assert!(matches!(decide_bash(&fixture, "ls").await, Verdict::Allow(None)));
    assert_eq!(calls(), before + 1, "a changed plugin row retires the kept answer");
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

fn channel(title: &str) -> String {
    json!({"title": title, "state": "ready", "kind": "global",
        "manifest": {"kind": "global", "provides": ["channel"], "engines": {"plugins": 8}, "service": "bin/s"}})
    .to_string()
}

async fn until<T>(mut found: impl FnMut() -> Option<T>) -> T {
    for _ in 0..500 {
        if let Some(value) = found() {
            return value;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("timed out waiting");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_linked_handle_answers_a_low_risk_approval_once_by_code() {
    let (gate_at, _) = stub(|_, body| match body.get("answer").and_then(Value::as_str) {
        Some(answer) => json!({ "allow": answer != "deny" }),
        None => json!({ "ask": { "title": "Run make?", "options": [
            { "id": "once", "label": "Allow once", "outcome": "allow_once" },
            { "id": "always", "label": "Always allow", "outcome": "allow" },
            { "id": "deny", "label": "Deny", "outcome": "deny" }] } }),
    })
    .await;
    let (channel_at, sent) = stub(|_, _| json!({})).await;
    let fixture = fixture("t9", &[("t9-gate", gate("Rules")), ("t9-chan", channel("Mail"))]);
    serve(&fixture, "t9-gate", gate_at);
    serve(&fixture, "t9-chan", channel_at);
    // Two of the owner's own handles and one allowed guest, who never gets approvals.
    for handle in ["owner", "tablet", "friend"] {
        let mut store = fixture.state.lock().unwrap();
        let code = store.channel_pair_code("bot", handle == "friend").unwrap();
        let linked = store_link(&mut store, "t9-chan", handle, &code);
        owned(&mut store, linked);
    }
    let state = fixture.state.clone();
    let decision = tokio::spawn(async move {
        decide(&state, &origin(), "/work", "bash", r#"{"command":"make"}"#, "call-9").await
    });
    let card = approval_id("run", "call-9");
    until(|| fixture.state.lock().unwrap().approval_card("bot", &card)).await;
    crate::serve::channel_api::deliver(&fixture.state, &PluginHost::current().unwrap(), "bot", &card);
    let sends = until(|| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let seen = sent.lock().unwrap();
        let sends: Vec<Value> = seen.iter().filter(|(path, _)| path == "/send").map(|(_, body)| body.clone()).collect();
        (sends.len() == 2).then_some(sends)
    })
    .await;
    let code_for = |handle: &str, option: &str| {
        let send = sends.iter().find(|send| send["handle"] == handle).unwrap();
        assert_eq!(send["type"], "approval");
        assert_eq!(send["approval"]["inApp"], json!(["Always allow"]), "an always answer stays in the app");
        let options = send["approval"]["options"].as_array().unwrap();
        assert_eq!(options.len(), 2);
        options.iter().find(|item| item["id"] == option).unwrap()["code"].as_str().unwrap().to_owned()
    };
    assert!(sends.iter().all(|send| send["handle"] != "friend"), "a guest gets no approval");
    let (owner_once, tablet_deny) = (code_for("owner", "once"), code_for("tablet", "deny"));
    let approve = |handle: &str, code: &str| fixture.state.lock().unwrap().channel_approve("t9-chan", handle, code);
    assert_eq!(approve("tablet", &owner_once), Err(polymux_store::ChannelError::Code), "bound to its handle");
    assert_eq!(approve("friend", &owner_once), Err(polymux_store::ChannelError::Code));
    let approved = approve("owner", &owner_once).unwrap();
    crate::serve::approval_api::answer(&fixture.state, &approved.thread, &approved.approval, &approved.option).unwrap();
    assert!(matches!(decision.await.unwrap(), Verdict::Allow(_)));
    assert_eq!(approve("owner", &owner_once), Err(polymux_store::ChannelError::Code), "single use");
    assert_eq!(approve("tablet", &tablet_deny), Err(polymux_store::ChannelError::Code), "the card's other codes retire");
    // Even a forged pick of the always option is refused outside the app.
    assert!(crate::serve::approval_api::answer(&fixture.state, "bot", &card, "always").is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bot_reply_goes_out_to_each_linked_handle_with_its_attachments() {
    let (channel_at, sent) = stub(|_, _| json!({})).await;
    let fixture = fixture("t10", &[("t10-chan", channel("Mail"))]);
    serve(&fixture, "t10-chan", channel_at);
    {
        let mut store = fixture.state.lock().unwrap();
        let code = store.channel_pair_code("bot", false).unwrap();
        let linked = store_link(&mut store, "t10-chan", "owner", &code);
        owned(&mut store, linked);
        let file = polymux_store::Attachment {
            id: "f1".into(),
            kind: "file".into(),
            name: "notes.txt".into(),
            mime_type: "text/plain".into(),
            size: 3,
            url: "/attachments/f1/content".into(),
            ..Default::default()
        };
        store.insert_attachment(&file, "/nowhere/f1").unwrap();
        let reply = polymux_store::Message {
            id: "reply-1".into(),
            thread_id: "bot".into(),
            role: "assistant".into(),
            status: "done".into(),
            agent_id: Some("bot".into()),
            created_at: store.timestamp().unwrap(),
            parts: Some(vec![
                polymux_store::Part { kind: "text".into(), text: Some("Here you go".into()), ..Default::default() },
                polymux_store::Part { kind: "attachment".into(), attachment: Some(file), ..Default::default() },
            ]),
            ..Default::default()
        };
        store.post_message(reply).unwrap();
        assert!(!store.channel_can_read("t10-chan", "f1"));
    }
    crate::serve::channel_api::deliver(&fixture.state, &PluginHost::current().unwrap(), "bot", "reply-1");
    let send = until(|| sent.lock().unwrap().iter().find(|(path, _)| path == "/send").map(|(_, body)| body.clone())).await;
    assert_eq!(send["type"], "message");
    assert_eq!(send["handle"], "owner");
    assert_eq!(send["text"], "Here you go");
    assert_eq!(send["attachments"][0]["id"], "f1");
    assert!(fixture.state.lock().unwrap().channel_can_read("t10-chan", "f1"), "the plugin may now fetch it");
}
