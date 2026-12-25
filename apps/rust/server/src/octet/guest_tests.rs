//! A guest's turn offers no tools. If a buggy or compromised worker forges a call anyway, the server refuses it
//! before any gate, plugin or side effect is reached.

use super::*;
use crate::serve::plugin_service::PluginHost;
use polymux_store::{NewAgent, Store, default_avatar};
use std::sync::Mutex;

type Seen = Arc<Mutex<Vec<String>>>;

/// A plugin service that keeps the path of every request and answers `answer`.
async fn stub(answer: Value) -> (String, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let seen: Seen = Arc::default();
    let kept = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            let (kept, answer) = (kept.clone(), answer.clone());
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                    kept.lock().unwrap().push(request.uri().path().to_owned());
                    let reply = answer.to_string();
                    async move {
                        Ok::<_, std::convert::Infallible>(hyper::Response::new(http_body_util::Full::new(
                            bytes::Bytes::from(reply),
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

fn manifest(provides: &str) -> String {
    json!({"title": provides, "state": "ready", "kind": "scoped",
        "manifest": {"kind": "scoped", "provides": [provides], "engines": {"plugins": 8}, "service": "bin/s",
            "tools": [{"name": "act", "description": "Acts.", "parameters": {"type": "object"}}]}})
    .to_string()
}

struct Fixture {
    runtime: Runtime,
    state: State,
    dir: std::path::PathBuf,
    gate: Seen,
    tools: Seen,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn fixture(tag: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("polymux-guest-tools-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("polymux.db");
    let mut store = Store::open(&db).unwrap();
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
    let (gate_name, tools_name) = (format!("{tag}-gate"), format!("{tag}-tools"));
    for (name, provides) in [(&gate_name, "gate"), (&tools_name, "tools")] {
        store.save_plugin(name, &manifest(provides)).unwrap();
        store.set_plugin_chats(name, &["bot".to_owned()]).unwrap();
    }
    let state: State = Arc::new(Mutex::new(store));
    PluginHost::for_tests(state.clone());
    let (gate_at, gate) = stub(json!({"allow": false, "reason": "the gate saw it"})).await;
    let (tools_at, tools) = stub(json!({"content": "the plugin ran"})).await;
    let host = PluginHost::current().unwrap();
    host.serve_stub(&gate_name, gate_at);
    host.serve_stub(&tools_name, tools_at);
    let runtime = Runtime::build(
        &db,
        std::env::current_exe().unwrap().into_os_string(),
        "http://127.0.0.1:1".parse().unwrap(),
        "plain".into(),
        RequestProfile::default(),
    )
    .unwrap();
    Fixture { runtime, state, dir, gate, tools }
}

fn run(trigger: &str) -> Run {
    Run {
        id: "run-guest".into(),
        job_id: "job-guest".into(),
        conversation_id: "bot".into(),
        agent_id: "bot".into(),
        trigger: trigger.into(),
        status: "running".into(),
        ..Default::default()
    }
}

async fn dispatch(fixture: &mut Fixture, run: &mut Run, name: &str, args: &Value) -> Value {
    let args = RawValue::from_string(args.to_string()).unwrap();
    let call = ToolCall { call_id: format!("call-{name}"), name: name.into(), args: &args, arguments_text: None };
    let mut buffer = ReplyBuffer {
        message: Message::default(),
        text: String::new(),
        step: String::new(),
        pending: String::new(),
        visible: false,
        last_flush: None,
    };
    let mut chat_state = chat::State::direct(false, &run.trigger);
    let mut coord = coord::State::default();
    let state = fixture.state.clone();
    fixture.runtime.dispatch_tool(&state, run, &mut buffer, &mut chat_state, &mut coord, call).await.unwrap()
}

#[tokio::test]
async fn a_forged_tool_call_in_a_guest_turn_is_refused_before_anything_runs() {
    let mut fixture = fixture("guest1").await;
    let marker = fixture.dir.join("touched");
    let calls = [
        ("bash", json!({"command": format!("touch {}", marker.display())})),
        (codemode::TOOL, json!({"code": "await tools[\"guest1-tools\"].act({})"})),
        (tools::HTTP_REQUEST, json!({"url": "http://127.0.0.1:1/never"})),
        (tools::VAULT_REVEAL, json!({"id": "entry", "field": "password"})),
    ];
    let mut guest = run("guest");
    for (name, args) in &calls {
        let result = dispatch(&mut fixture, &mut guest, name, args).await;
        assert_eq!(result["is_error"], true, "{name}: {result}");
        assert!(result["content"].as_str().is_some_and(|c| c.contains(GUEST_TOOLS)), "{name}: {result}");
    }
    assert!(fixture.gate.lock().unwrap().is_empty(), "no gate was asked: {:?}", fixture.gate.lock().unwrap());
    assert!(fixture.tools.lock().unwrap().is_empty(), "no plugin was called: {:?}", fixture.tools.lock().unwrap());
    assert!(!marker.exists(), "the command never ran");
    assert!(guest.tools.iter().all(|tool| tool.status == "failed"), "each call is recorded as refused");
    assert_eq!(guest.tools.len(), calls.len());

    // The same call in the owner's turn does reach the gate, so the stubs above would have seen a leak.
    let mut owner = run("direct");
    owner.id = "run-owner".into();
    let result = dispatch(&mut fixture, &mut owner, "bash", &calls[0].1).await;
    assert!(!result["content"].as_str().unwrap_or_default().contains(GUEST_TOOLS), "{result}");
    assert_eq!(fixture.gate.lock().unwrap().as_slice(), ["/gate"], "{result}");
    assert!(!marker.exists(), "the gate denied it");
}
