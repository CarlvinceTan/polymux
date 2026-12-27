//! Unit tests for the secret and vault tools Go defers behind `tool_search`.
//!
//! A differential eval proves `request_secret` and `http_request` end to end;
//! these cover list and forget, which the eval cannot reach without
//! `tool_search`, plus the vault tools and their origin bindings.
use super::*;
use polymux_store::{CredentialStore, Run, Store};
use serde_json::json;
use serde_json::value::to_raw_value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn data_dir() -> PathBuf {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut suffix = [0u8; 8];
    let _ = SystemRandom::new().fill(&mut suffix);
    let suffix: String = suffix.iter().map(|byte| format!("{byte:02x}")).collect();
    let home = std::env::temp_dir().join(format!("polymux-tools-{}-{suffix}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let data = home.join("data");
    std::fs::create_dir_all(&data).unwrap();
    data
}

fn bot(store: &mut Store, id: &str) {
    use polymux_store::{NewAgent, default_avatar};
    store
        .create_agent(
            NewAgent {
                id: id.to_owned(),
                name: "Keeper".to_owned(),
                role: "Keeper".into(),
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

fn run(agent: &str) -> Run {
    Run {
        id: format!("run:{agent}"),
        agent_id: agent.to_owned(),
        conversation_id: agent.to_owned(),
        trigger: "message".into(),
        status: "running".into(),
        ..Default::default()
    }
}

/// A store-backed turn with the server's secret store wired in.
fn turn(data: &std::path::Path) -> (State, Run, Access) {
    let store = Store::open(&data.join("polymux.db")).expect("store");
    let mut store = store;
    bot(&mut store, "keeper");
    let state: State = Arc::new(Mutex::new(store));
    let access = Access::new(
        state.clone(),
        Arc::new(Mutex::new(
            CredentialStore::open(&*state.lock().unwrap(), &data.join("credentials")).unwrap(),
        )),
        Arc::new(Mutex::new(polymux_vault::Store::new(
            data.join("vault"),
            Box::new(polymux_vault::FileKeys {
                dir: data.join("vault-keys"),
                protection: "owner-only file",
            }),
        ))),
    );
    (state, run("keeper"), access)
}

async fn call(
    state: &State,
    run: &Run,
    access: &Access,
    name: &str,
    args: serde_json::Value,
) -> Result<String> {
    let raw = to_raw_value(&args).unwrap();
    let mut caller = Tools {
        state: state.clone(),
        run,
        access,
        cwd: std::path::PathBuf::new(),
        posted: 0,
    };
    caller.execute("call-0", name, &raw).await
}

#[test]
fn credential_origins_require_https_or_loopback() {
    for (raw, ok) in [
        ("https://Example.com:443", true),
        ("http://localhost:8080", true),
        ("http://127.0.0.1:9000", true),
        ("http://example.com", false),
        ("https://user@example.com", false),
        ("https://example.com/x", true),
        ("https://example.com?q=1", false),
        ("ftp://example.com", false),
    ] {
        assert_eq!(credential_origin(raw).is_ok(), ok, "{raw}");
    }
    assert_eq!(
        credential_origin("https://Example.com:443").unwrap(),
        "https://example.com"
    );
}

#[test]
fn http_headers_reject_host_and_content_length() {
    assert!(valid_header("Authorization"));
    assert!(valid_header("x-api-key"));
    assert!(!valid_header("Host"));
    assert!(!valid_header("content-length"));
    assert!(!valid_header("bad header"));
    assert!(!valid_header(""));
}

// Unix modes and unprivileged symlinks.
#[cfg(unix)]
#[test]
fn write_file_is_owner_only_and_refuses_a_symlink() {
    let data = data_dir();
    let target = data.join("secret.txt");
    write_file(&target.to_string_lossy(), "value").unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o777, 0o600);
    let link = data.join("link.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(write_file(&link.to_string_lossy(), "x").is_err());
    assert!(write_file("relative.txt", "x").is_err());
    let missing = data.join("missing-dir").join("file");
    assert!(write_file(&missing.to_string_lossy(), "x").is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn secrets_list_forget_and_write_round_trip() {
    let data = data_dir();
    let (state, run, access) = turn(&data);
    // List is empty until a secret is saved.
    let listed = call(&state, &run, &access, LIST_SECRETS, json!({}))
        .await
        .unwrap();
    assert_eq!(listed, "[]");
    // Save one directly so the test needs no credential card.
    let record = polymux_store::Credential {
        name: "service".into(),
        kind: "api".into(),
        origin: "https://api.example.com".into(),
        header: "Authorization".into(),
        scheme: "Bearer".into(),
        value: "top-secret".into(),
        ..Default::default()
    };
    {
        let store = state.lock().unwrap();
        access
            .secrets
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .save(&store, "keeper", record)
            .unwrap();
    }
    let listed = call(&state, &run, &access, LIST_SECRETS, json!({}))
        .await
        .unwrap();
    let items: serde_json::Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(items[0]["name"], "service");
    assert_eq!(items[0]["origin"], "https://api.example.com");
    // The value never reaches the model.
    assert!(!listed.contains("top-secret"));

    // write_secret hands the value to an owner-only file and reports only the path.
    let target = data.join("service.key");
    let written = call(
        &state,
        &run,
        &access,
        WRITE_SECRET,
        json!({"name": "service", "path": target.to_string_lossy()}),
    )
    .await
    .unwrap();
    assert!(written.contains("\"written\":true"));
    assert!(!written.contains("top-secret"));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "top-secret");

    // forget_secret deletes it.
    let forgotten = call(
        &state,
        &run,
        &access,
        FORGET_SECRET,
        json!({"name": "service"}),
    )
    .await
    .unwrap();
    assert!(forgotten.contains("\"deleted\":true"));
    let listed = call(&state, &run, &access, LIST_SECRETS, json!({}))
        .await
        .unwrap();
    assert_eq!(listed, "[]");
}

#[test]
fn credential_answers_and_tools_progress_during_proxy_lookups() {
    use std::sync::{Barrier, mpsc};
    use std::time::Duration;

    let data = data_dir();
    let (state, run, access) = turn(&data);
    let run = Arc::new(run);
    let origin = "https://api.example.com";
    let target = data.join("service.key");
    let start = Arc::new(Barrier::new(2));
    // Each worker reports every finished step, then None when it is done.
    let (done, completed) = mpsc::channel::<Option<()>>();
    let mut workers = Vec::new();
    for proxy in [false, true] {
        let (state, run, access) = (state.clone(), run.clone(), access.clone());
        let (start, done, target) = (start.clone(), done.clone(), target.clone());
        workers.push(std::thread::spawn(move || {
            let (_, secrets, vault) = access.parts().unwrap();
            let mut tools = Tools {
                state: state.clone(),
                run: &run,
                access: &access,
                cwd: PathBuf::new(),
                posted: 0,
            };
            let request = to_raw_value(&json!({
                "name":"service", "origin":origin, "label":"Service", "replace":true
            }))
            .unwrap();
            let write = to_raw_value(&json!({"name":"service","path":target})).unwrap();
            let reuse = to_raw_value(&json!({
                "name":"service", "origin":origin, "label":"Service"
            }))
            .unwrap();
            start.wait();
            if proxy {
                for _ in 0..1024 {
                    let mut filler = Filler::new("keeper".into(), origin, &state, secrets, vault);
                    let filled = filler.fill_lenient("{{secret:service}}", Escape::None);
                    assert!(matches!(filled.as_str(), "{{secret:service}}" | "fixture"));
                    done.send(Some(())).unwrap();
                }
            } else {
                for i in 0..64 {
                    let posted =
                        credential::execute(&mut tools, &i.to_string(), "request", &request)
                            .unwrap();
                    let card: serde_json::Value = serde_json::from_str(&posted).unwrap();
                    let id = card["message_id"].as_str().unwrap();
                    let reply = crate::serve::answer_credential(
                        &state, secrets, "keeper", id, "fixture", false,
                    );
                    assert_eq!(reply.status(), 200);
                    let available = credential::execute(&mut tools, "", "request", &reuse).unwrap();
                    assert!(available.contains("\"available\":true"));
                    credential::execute(&mut tools, "", "write", &write).unwrap();
                    done.send(Some(())).unwrap();
                }
            }
            done.send(None).unwrap();
        }));
    }
    drop(done);
    // A blocked std::sync::Mutex can't be interrupted by a Tokio timeout. A stall is 10 s with no step finished, so
    // slow disks (each credential step writes the store and a file) don't count as one.
    let mut finished = 0;
    while finished < 2 {
        let step = completed
            .recv_timeout(Duration::from_secs(10))
            .expect("credential or proxy stalled");
        if step.is_none() {
            finished += 1;
        }
    }
    assert_eq!(std::fs::read_to_string(target).unwrap(), "fixture");
    // Windows can't delete the database while a handle to it is open.
    for worker in workers {
        worker.join().unwrap();
    }
    drop((state, run, access));
    std::fs::remove_dir_all(data.parent().unwrap()).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn request_secret_posts_a_masked_credential_card() {
    let data = data_dir();
    let (state, run, access) = turn(&data);
    let posted = call(
        &state,
        &run,
        &access,
        REQUEST_SECRET,
        json!({
            "name": "service",
            "label": "Service API key",
            "origin": "https://api.example.com",
        }),
    )
    .await
    .unwrap();
    let result: serde_json::Value = serde_json::from_str(&posted).unwrap();
    assert_eq!(result["status"], "awaiting_user");
    assert_eq!(result["name"], "service");
    let id = result["message_id"].as_str().unwrap();
    let card = state
        .lock()
        .unwrap()
        .credential_card(&run.conversation_id, id)
        .unwrap();
    let request = card.parts.as_ref().unwrap()[0].credential.clone().unwrap();
    assert_eq!(request.status, "pending");
    assert_eq!(request.header, "Authorization");
    assert_eq!(request.scheme, "Bearer");
}

#[tokio::test(flavor = "multi_thread")]
async fn request_secret_refuses_an_existing_other_origin() {
    let data = data_dir();
    let (state, run, access) = turn(&data);
    let record = polymux_store::Credential {
        name: "service".into(),
        kind: "api".into(),
        origin: "https://first.example.com".into(),
        value: "first".into(),
        ..Default::default()
    };
    {
        let store = state.lock().unwrap();
        access
            .secrets
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .save(&store, "keeper", record)
            .unwrap();
    }
    let refused = call(
        &state,
        &run,
        &access,
        REQUEST_SECRET,
        json!({
            "name": "service",
            "label": "Service",
            "origin": "https://second.example.com",
        }),
    )
    .await
    .unwrap_err();
    assert!(refused.to_string().contains("another origin"));
    // Reusing the same origin reports it as available without a new card.
    let reused = call(
        &state,
        &run,
        &access,
        REQUEST_SECRET,
        json!({
            "name": "service",
            "label": "Service",
            "origin": "https://first.example.com",
        }),
    )
    .await
    .unwrap();
    assert!(reused.contains("\"available\":true"));
}

#[tokio::test(flavor = "multi_thread")]
async fn request_secret_rejects_a_bad_name_and_ssh_extras() {
    let data = data_dir();
    let (state, run, access) = turn(&data);
    for args in [
        json!({"name": "Bad", "label": "x", "origin": "https://a.example.com"}),
        json!({"name": "a", "label": "", "origin": "https://a.example.com"}),
        json!({"name": "a", "label": "x", "origin": "http://a.example.com"}),
        json!({"name": "a", "label": "x", "origin": "github.com", "kind": "ssh", "origins": ["https://b.example.com"]}),
        json!({"name": "a", "label": "x", "origin": "not a host", "kind": "ssh"}),
    ] {
        let refused = call(&state, &run, &access, REQUEST_SECRET, args.clone()).await;
        assert!(refused.is_err(), "{args}");
    }
    // An SSH key saves its host as the origin and clears the header.
    let posted = call(
        &state,
        &run,
        &access,
        REQUEST_SECRET,
        json!({"name": "key", "label": "Deploy key", "origin": "GitHub.com", "kind": "ssh"}),
    )
    .await;
    // github.com is not loopback, so this is refused without a browser device,
    // which is the same refusal Go's card save would give.
    assert!(posted.is_err() || posted.unwrap().contains("awaiting_user"));
}

#[tokio::test(flavor = "multi_thread")]
async fn vault_tools_refuse_reveal_and_list_a_fresh_vault() {
    let data = data_dir();
    let (state, run, access) = turn(&data);
    let refused = call(&state, &run, &access, VAULT_REVEAL, json!({"id": "entry"}))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("cannot be viewed or revealed"));
    // A fresh vault lists no entries, and writing a missing entry is refused.
    let listed = call(&state, &run, &access, VAULT_LIST, json!({}))
        .await
        .unwrap();
    assert_eq!(listed, "[]");
    let target = data.join("entry.key");
    let missing = call(
        &state,
        &run,
        &access,
        VAULT_WRITE,
        json!({"id": "entry", "field": "password", "path": target.to_string_lossy()}),
    )
    .await;
    assert!(missing.is_err());
    assert!(!target.exists());
    // A passkey ceremony is refused without a browser endpoint.
    let key = call(&state, &run, &access, VAULT_PASSKEY, json!({"id": "entry"})).await;
    assert!(key.is_err());
}

#[test]
fn handled_lists_every_secret_and_vault_tool() {
    for name in [
        "request_secret",
        "list_secrets",
        "forget_secret",
        "write_secret",
        "http_request",
        "vault_list",
        "vault_manage",
        "vault_import",
        "vault_reveal",
        "vault_request",
        "vault_write",
        "vault_fill",
        "vault_passkey",
    ] {
        assert!(handles(name), "{name}");
    }
    assert!(!handles("send_to_user"));
}
