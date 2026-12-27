use super::*;
use cua::{Cua, DEADLINE, SPEC as CUA_SPEC};
use desktop::{Desktop, SPEC as DESKTOP_SPEC};
use polymux_plugin_kit::testing::TempDir;
use serde_json::json;
use spec::Input;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::time::sleep;

/// The fake cua-driver built beside the tests: in the profile folder's `examples`, which is two levels above the
/// test binary in Cargo's older layout and further up, past `build/<package>/<hash>/out`, in its newer one.
pub fn fake_binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .map(|dir| dir.join("examples").join("fake_cua"))
        .find(|path| path.is_file())
        .expect("the fake_cua example is built")
}

/// cp writes the program, so this process never holds it open for writing: a child another test forks meanwhile
/// would inherit that descriptor, and Linux refuses to run a file open for writing (ETXTBSY).
fn script(path: &Path, body: &str) {
    let source = path.with_extension("src");
    fs::write(&source, body).unwrap();
    let copied = std::process::Command::new("/bin/cp")
        .arg(&source)
        .arg(path)
        .status();
    assert!(
        copied.is_ok_and(|status| status.success()),
        "cp {}",
        path.display()
    );
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn fake_driver(dir: &TempDir, embedded: bool) -> Cua {
    let path = dir.0.join("cua-driver");
    script(
        &path,
        &format!("#!/bin/sh\nexec {} \"$@\"\n", fake_binary().display()),
    );
    Cua::new(path.to_string_lossy().into_owned(), embedded)
}

fn soon(millis: u64) -> Instant {
    Instant::now() + Duration::from_millis(millis)
}

fn later() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn service(dir: &TempDir) -> Service {
    Service {
        driver: Driver::Cua(Box::new(fake_driver(dir, false))),
    }
}

async fn ask(s: &Service, tool: &str, args: Value) -> ToolResult {
    match tool {
        "describe" => s.describe(later(), Some(&args)).await,
        _ => s.call(later(), Some(&args)).await,
    }
}

fn input(raw: &str) -> Input {
    let value: Value = serde_json::from_str(raw).unwrap();
    parse_input(Some(&value)).0
}

#[tokio::test]
async fn canceled_call_releases_driver() {
    let dir = TempDir::new("cu-cancel");
    let d = Arc::new(fake_driver(&dir, false));
    let slow = tokio::spawn({
        let d = d.clone();
        async move {
            let params = json!({"name": "get_window_state", "arguments": {"pid": 98}});
            d.request(soon(300), "tools/call", params).await
        }
    });
    sleep(Duration::from_millis(30)).await;
    // A call queued behind it with an expired deadline gives up without waiting.
    let queued = d.request(Instant::now(), "tools/list", Value::Null).await;
    assert_eq!(queued.unwrap_err(), DEADLINE);
    let error = slow.await.unwrap().unwrap_err();
    assert!(error.contains("canceled"), "canceled driver call: {error}");
    assert!(
        d.request(later(), "tools/list", Value::Null).await.is_ok(),
        "the next call starts a fresh driver"
    );
}

#[tokio::test]
async fn concurrent_startup() {
    let dir = TempDir::new("cu-startup");
    let d = Arc::new(fake_driver(&dir, false));
    let calls: Vec<_> = (0..10)
        .map(|_| {
            let d = d.clone();
            tokio::spawn(async move { d.request(later(), "tools/list", Value::Null).await })
        })
        .collect();
    for call in calls {
        call.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn describe_hides_blocked_tools() {
    let dir = TempDir::new("cu-describe");
    let s = service(&dir);
    let listed = ask(&s, "describe", json!({})).await;
    assert!(
        listed
            .text
            .contains("- get_window_state: Snapshot a window.")
            && !listed.text.contains("set_config"),
        "list {:?}",
        listed.text
    );
    let one = ask(&s, "describe", json!({"tool": "get_window_state"})).await;
    assert!(one.text.contains("More detail here."), "one {:?}", one.text);
    assert!(
        one.text
            .contains("Accepted arguments: pid window_id query since"),
        "{:?}",
        one.text
    );
    assert!(
        one.text
            .ends_with("Driver input schema:\n{\"type\":\"object\"}"),
        "{:?}",
        one.text
    );
    let hidden = ask(&s, "describe", json!({"tool": "set_config"})).await;
    assert!(
        hidden.text.starts_with("No tool named"),
        "hidden {:?}",
        hidden.text
    );
}

// Calls return the driver's text and pictures, blocked tools never reach it, and a driver that
// exits is started again on the next call.
#[tokio::test]
async fn call_passes_pictures_and_restarts() {
    let dir = TempDir::new("cu-call");
    let s = service(&dir);
    let first = ask(
        &s,
        "call",
        json!({"tool": "get_window_state", "args": {"pid": 7, "window_id": 1}}),
    )
    .await;
    assert!(first.text.starts_with("pid 7 "), "first {first:?}");
    assert_eq!(first.images.len(), 1);
    assert_eq!(first.images[0].mime_type, "image/png");
    assert_eq!(
        first.structured.as_ref().map(|s| s.get()),
        Some(r#"{"pid":7}"#)
    );
    let refused = ask(&s, "call", json!({"tool": "set_config", "args": {}})).await;
    assert!(
        refused.text.contains("doesn't offer"),
        "refused {:?}",
        refused.text
    );
    let failed = ask(&s, "call", json!({"tool": "nope"})).await;
    assert!(
        failed.text.contains("doesn't offer"),
        "failed {:?}",
        failed.text
    );
    let crashed = ask(
        &s,
        "call",
        json!({"tool": "get_window_state", "args": {"pid": 99, "window_id": 1}}),
    )
    .await;
    assert!(
        crashed.is_error && crashed.text.contains("stopped"),
        "crashed {:?}",
        crashed.text
    );
    let again = ask(
        &s,
        "call",
        json!({"tool": "get_window_state", "args": {"pid": 8, "window_id": 1}}),
    )
    .await;
    let word = |text: &str| text.split_whitespace().nth(3).unwrap().to_string();
    assert!(
        again.text.starts_with("pid 8 ") && word(&again.text) != word(&first.text),
        "again {:?} after {:?}",
        again.text,
        first.text
    );
}

#[tokio::test]
async fn call_names_what_is_missing() {
    let dir = TempDir::new("cu-missing");
    let s = service(&dir);
    for raw in [
        Value::Null,
        json!({}),
        json!({"args": {}}),
        json!({"tool": 5}),
        json!("x"),
    ] {
        let result = s.call(later(), Some(&raw)).await;
        assert_eq!(
            result.text, "Name a cua-driver tool in `tool`, with its arguments in `args`.",
            "{raw}"
        );
    }
    assert!(
        s.call(later(), None)
            .await
            .text
            .starts_with("Name a cua-driver tool")
    );
    let args = json!({"tool": "get_window_state", "args": {"pid": 7, "window_id": 1, "x": 1}});
    assert_eq!(
        s.call(later(), Some(&args)).await.text,
        "Unsupported Computer Use argument: x"
    );
    let missing = Service {
        driver: Driver::Cua(Box::new(Cua::new("/nonexistent/cua-driver".into(), false))),
    };
    let args = json!({"tool": "list_apps"});
    let failed = missing.call(later(), Some(&args)).await;
    assert!(failed.is_error);
    assert!(
        failed.text.starts_with("list_apps failed: can't start cua-driver: fork/exec /nonexistent/cua-driver: no such file or directory. If a call says cua-driver lacks permission"),
        "{:?}",
        failed.text
    );
    let unavailable = missing.describe(later(), None).await;
    assert!(
        unavailable
            .text
            .starts_with("Computer Use isn't available: can't start cua-driver"),
        "{:?}",
        unavailable.text
    );
}

#[test]
fn browser_policy() {
    for (raw, ok) in [
        (
            r#"{"tool":"browser_prepare","args":{"allow_launch":true}}"#,
            true,
        ),
        (
            r#"{"tool":"browser_prepare","args":{"pid":7,"window_id":1,"strategy":{"kind":"existing_profile"}}}"#,
            true,
        ),
        (
            r#"{"tool":"browser_prepare","args":{"pid":7,"window_id":1,"strategy":{"kind":"existing_profile","other":true}}}"#,
            false,
        ),
        (
            r#"{"tool":"browser_navigate","args":{"target_id":"target","tab_id":"tab","url":"https://example.com"}}"#,
            true,
        ),
        (
            r#"{"tool":"browser_navigate","args":{"target_id":"target","url":"https://example.com"}}"#,
            false,
        ),
        (
            r#"{"tool":"browser_navigate","args":{"target_id":"target","tab_id":"tab","url":"file:///example"}}"#,
            false,
        ),
        (
            r#"{"tool":"browser_navigate","args":{"target_id":"target","tab_id":"tab","url":"https://u:p@example.com"}}"#,
            false,
        ),
        (r#"{"tool":"run_steps","args":{}}"#, false),
    ] {
        let reason = CUA_SPEC.check(&input(raw));
        assert_eq!(reason.is_empty(), ok, "{raw}: {reason:?}");
    }
}

#[test]
fn exact_window_is_required_for_actions() {
    let click =
        |args: &str| CUA_SPEC.check(&input(&format!(r#"{{"tool":"click","args":{args}}}"#)));
    assert_eq!(click(r#"{"pid":7,"window_id":1,"x":3,"y":4}"#), "");
    assert_eq!(
        click(r#"{"pid":7}"#),
        "An exact pid and window_id are required."
    );
    assert_eq!(
        click(r#"{"pid":0,"window_id":1}"#),
        "An exact pid and window_id are required."
    );
    assert_eq!(
        click(r#"{"pid":7.5,"window_id":1}"#),
        "An exact pid and window_id are required."
    );
    assert_eq!(
        click(r#"{"pid":"7","window_id":1}"#),
        "An exact pid and window_id are required."
    );
    assert_eq!(
        click(r#"{"pid":4294967296,"window_id":1}"#),
        "An exact pid and window_id are required."
    );
    let long = "x".repeat(4000);
    let reason = CUA_SPEC.check(&input(&format!(
        r#"{{"tool":"type_text","args":{{"pid":7,"window_id":1,"text":"{long}"}}}}"#
    )));
    assert_eq!(
        reason,
        "Shorten the action so its full arguments fit on the approval card."
    );
}

// An embedded driver starts its daemon as its own child, talks to it over a private socket, and
// leaves no process or folder behind once closed.
#[tokio::test]
async fn embedded_driver_starts_and_cleans_up_its_daemon() {
    let dir = TempDir::new("cu-embedded");
    let d = fake_driver(&dir, true);
    d.request(later(), "tools/list", Value::Null)
        .await
        .expect("embedded call");
    let (pid, socket_dir) = {
        let lane = d.lane.lock().await;
        let child = lane.as_ref().expect("a running driver");
        let daemon = child.daemon.as_ref().expect("an embedded daemon");
        let socket_dir = child
            .dir
            .as_ref()
            .expect("a socket folder")
            .path()
            .to_path_buf();
        let mode = fs::metadata(&socket_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "socket folder mode");
        (daemon.id().expect("a running daemon"), socket_dir)
    };
    d.close().await;
    assert!(!socket_dir.exists(), "socket folder left behind");
    let alive = |pid: u32| {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    for _ in 0..40 {
        if !alive(pid) {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("daemon {pid} still running");
}

#[test]
fn embedded_is_the_default_and_can_be_turned_off() {
    let Ok(Driver::Cua(on)) = new_driver("", "") else {
        panic!("cua-driver is the default")
    };
    assert!(
        on.embedded,
        "cua-driver should run embedded by default, so Polymux Server's grants apply"
    );
    let Ok(Driver::Cua(off)) = new_driver("cua-driver", "0") else {
        panic!("cua-driver")
    };
    assert!(!off.embedded, "POLYMUX_CUA_EMBEDDED=0 should turn it off");
}

#[test]
fn driver_is_chosen_by_name() {
    assert_eq!(
        new_driver("agent-desktop", "").map(|d| d.name()).ok(),
        Some("agent-desktop")
    );
    assert_eq!(
        new_driver("", "").map(|d| d.name()).ok(),
        Some("cua-driver")
    );
    assert_eq!(
        new_driver("nope", "").err().as_deref(),
        Some("unknown driver \"nope\"; use cua-driver or agent-desktop")
    );
}

#[test]
fn gate_asks_for_actions_only() {
    let call =
        |args: Value, answer: &str| gate(&CUA_SPEC, "computer_use__call", Some(&args), answer);
    let click = json!({"tool": "click", "args": {"pid": 7, "window_id": 1}});
    let asked = call(click.clone(), "");
    assert_eq!(asked["ask"]["title"], "Allow Computer Use?");
    assert_eq!(asked["ask"]["detail"], r#"click {"pid":7,"window_id":1}"#);
    assert_eq!(asked["ask"]["options"][0]["id"], "computer_use_once");
    assert_eq!(asked["ask"]["options"][1]["outcome"], "deny");
    assert_eq!(
        call(click.clone(), "computer_use_once"),
        json!({"allow": true})
    );
    assert_eq!(
        call(click, "deny"),
        json!({"reason": "Computer Use action declined."})
    );
    let read = json!({"tool": "get_window_state", "args": {"pid": 7, "window_id": 1}});
    assert_eq!(call(read, ""), json!({"allow": true}));
    assert_eq!(
        call(json!({"tool": "set_config"}), ""),
        json!({"reason": "Computer Use doesn't offer that driver tool."})
    );
    assert_eq!(
        gate(&CUA_SPEC, "other__tool", None, ""),
        json!({"allow": true})
    );
    // A call that isn't an object is judged as no tool at all.
    assert_eq!(
        call(json!("x"), ""),
        json!({"reason": "Computer Use doesn't offer that driver tool."})
    );
}

// ---- agent-desktop ----

/// A stand-in for agent-desktop that records its arguments and stdin.
fn fake_desktop(dir: &TempDir, answer: &str) -> (Desktop, PathBuf) {
    let log = dir.0.join("log");
    let path = dir.0.join("agent-desktop");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\ncat >> {log}.stdin\nprintf '%s' '{answer}'\n",
        log = log.display()
    );
    script(&path, &body);
    (Desktop::new(path.to_string_lossy().into_owned()), log)
}

#[test]
fn desktop_refuses_what_it_should_not_run() {
    for (raw, ok) in [
        (
            r#"{"tool":"snapshot","args":{"app":"Finder","skeleton":true}}"#,
            true,
        ),
        (r#"{"tool":"click","args":{"ref":"@s8f3k2p9:e8"}}"#, true),
        (r#"{"tool":"click","args":{"ref":"e8"}}"#, false), // refs belong to a snapshot
        (r#"{"tool":"click","args":{}}"#, false),           // an action needs its target
        (
            r#"{"tool":"click","args":{"ref":"@s8f3k2p9:e8","headed":true}}"#,
            false,
        ), // never physical input
        (
            r#"{"tool":"press","args":{"combo":"cmd+c","force":true}}"#,
            false,
        ), // never forced shortcuts
        (r#"{"tool":"launch","args":{"app":"--help"}}"#, false), // no flag injection
        (r#"{"tool":"list_windows","args":{"app":"-x"}}"#, false),
        (
            r#"{"tool":"scroll","args":{"ref":"@s8f3k2p9:e8","direction":"sideways"}}"#,
            false,
        ),
        (
            r#"{"tool":"scroll","args":{"ref":"@s8f3k2p9:e8","amount":500}}"#,
            false,
        ),
        (
            r#"{"tool":"click","args":{"ref":"@s8f3k2p9:e8","window_id":"../x"}}"#,
            false,
        ),
        (r#"{"tool":"run_steps","args":{}}"#, false),
        (r#"{"tool":"clipboard_set","args":{"text":"x"}}"#, false),
    ] {
        let reason = DESKTOP_SPEC.check(&input(raw));
        assert_eq!(reason.is_empty(), ok, "{raw}: {reason:?}");
    }
}

#[test]
fn desktop_actions_need_approval_and_reads_dont() {
    for tool in [
        "snapshot",
        "find",
        "get",
        "is",
        "screenshot",
        "list_apps",
        "list_windows",
    ] {
        assert!(!DESKTOP_SPEC.is_action(tool), "{tool} only reads");
    }
    for tool in [
        "click",
        "type",
        "press",
        "scroll",
        "set_value",
        "select",
        "toggle",
        "check",
        "uncheck",
        "launch",
    ] {
        assert!(
            DESKTOP_SPEC.is_action(tool),
            "{tool} acts and needs approval"
        );
    }
}

#[tokio::test]
async fn desktop_sends_text_on_stdin_and_never_headed_or_forced() {
    let dir = TempDir::new("cu-desktop");
    let (d, log) = fake_desktop(&dir, r#"{"ok":true,"data":{"done":true}}"#);
    for (tool, args) in [
        ("type", json!({"ref": "@s1:e2", "text": "--headed secret"})),
        ("press", json!({"combo": "cmd+c", "app": "Notes"})),
        ("snapshot", json!({"app": "Finder", "skeleton": true})),
    ] {
        d.call(later(), tool, args.as_object().unwrap().clone())
            .await
            .unwrap();
    }
    let data = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = data.trim().split('\n').collect();
    assert_eq!(lines.len(), 3, "commands: {lines:?}");
    assert!(
        !data.contains("secret") && !data.contains("--headed") && !data.contains("--force"),
        "text or physical flags reached the command line:\n{data}"
    );
    let stdin = fs::read_to_string(format!("{}.stdin", log.display())).unwrap();
    assert_eq!(stdin, "--headed secret");
    assert!(
        lines[0].starts_with("type --session polymux-") && lines[0].contains("--stdin -- @s1:e2"),
        "type: {:?}",
        lines[0]
    );
    assert!(
        lines[2].contains("--skeleton") && lines[2].contains("--app Finder"),
        "snapshot: {:?}",
        lines[2]
    );
    // One session for the driver's life, so refs from one call work in the next.
    let session = lines[0].split_whitespace().nth(2).unwrap();
    for line in &lines {
        assert!(
            line.split_whitespace().any(|word| word == session),
            "session changed: {line:?}"
        );
    }
}

#[tokio::test]
async fn desktop_returns_pictures_and_errors() {
    let dir = TempDir::new("cu-desktop-pics");
    let (d, _) = fake_desktop(&dir, r#"{"ok":true,"data":{"data":"aGk="}}"#);
    let shot = d
        .call(
            later(),
            "screenshot",
            json!({"app": "Finder"}).as_object().unwrap().clone(),
        )
        .await
        .unwrap();
    assert!(
        shot.images.len() == 1
            && shot.images[0].mime_type == "image/png"
            && shot.images[0].data == "aGk=",
        "screenshot {shot:?}"
    );
    let dir = TempDir::new("cu-desktop-err");
    let (d, _) = fake_desktop(
        &dir,
        r#"{"ok":false,"error":{"code":"STALE_REF","message":"take a new snapshot"}}"#,
    );
    let failed = d
        .call(
            later(),
            "click",
            json!({"ref": "@s1:e2"}).as_object().unwrap().clone(),
        )
        .await
        .unwrap();
    assert!(
        failed.is_error && failed.text == "Error: STALE_REF: take a new snapshot",
        "failed {failed:?}"
    );
    let missing = Desktop::new("/nonexistent/agent-desktop".into());
    let error = missing
        .call(later(), "list_apps", spec::Args::new())
        .await
        .unwrap_err();
    assert!(
        error.starts_with("can't start agent-desktop: fork/exec /nonexistent/agent-desktop"),
        "missing binary: {error}"
    );
    let nothing = Desktop::new("true".into());
    let error = nothing
        .call(later(), "list_apps", spec::Args::new())
        .await
        .unwrap_err();
    assert_eq!(error, "agent-desktop gave no answer: ");
    assert_eq!(
        missing
            .call(later(), "nope", spec::Args::new())
            .await
            .unwrap_err(),
        "agent-desktop has no tool nope"
    );
}

#[tokio::test]
async fn desktop_cuts_long_text_and_says_done_for_nothing() {
    let dir = TempDir::new("cu-desktop-long");
    let long = "x".repeat(130_000);
    let (d, _) = fake_desktop(&dir, &format!(r#"{{"ok":true,"data":"{long}"}}"#));
    let result = d
        .call(later(), "list_apps", spec::Args::new())
        .await
        .unwrap();
    assert!(
        result.text.starts_with("\"xxx")
            && result
                .text
                .ends_with("\n[cut: read a smaller region with root, or a skeleton]")
    );
    assert_eq!(
        result.text.len(),
        120_000 + "\n[cut: read a smaller region with root, or a skeleton]".len()
    );
    assert!(result.structured.is_none());
    let dir = TempDir::new("cu-desktop-null");
    let (d, _) = fake_desktop(&dir, r#"{"ok":true}"#);
    let result = d
        .call(later(), "list_apps", spec::Args::new())
        .await
        .unwrap();
    assert_eq!(result.text, "Done.");
}

#[test]
fn desktop_commands_match_the_original() {
    let args = |value: Value| value.as_object().unwrap().clone();
    let (name, argv, stdin) = desktop::command(
        "scroll",
        &args(json!({"ref": "@s1:e2", "direction": "down", "amount": 3})),
    );
    assert_eq!(
        (name, argv.join(" "), stdin.as_str()),
        (
            "scroll",
            "--direction down --amount 3 -- @s1:e2".to_string(),
            ""
        )
    );
    let (name, argv, stdin) =
        desktop::command("set_value", &args(json!({"ref": "@s1:e2", "value": "v"})));
    assert_eq!(
        (name, argv.join(" "), stdin.as_str()),
        ("set-value", "--stdin -- @s1:e2".to_string(), "v")
    );
    let (name, argv, _) = desktop::command("select", &args(json!({"ref": "@s1:e2", "value": "v"})));
    assert_eq!(
        (name, argv.join(" ")),
        ("select", "-- @s1:e2 v".to_string())
    );
    let (name, argv, _) = desktop::command(
        "snapshot",
        &args(json!({"app": "Finder", "window_id": "w-1", "root": "@s1:e2"})),
    );
    assert_eq!(
        (name, argv.join(" ")),
        (
            "snapshot",
            "-i --compact --app Finder --window-id w-1 --root @s1:e2".to_string()
        )
    );
    assert_eq!(desktop::command("nope", &spec::Args::new()).0, "");
    let tools = desktop::tools();
    assert_eq!(tools.len(), 17);
    let schema = tools[0].schema.as_ref().unwrap().get();
    assert_eq!(
        schema,
        r#"{"type":"object","additionalProperties":false,"properties":{"app":{"type":"string","description":"An application name."}},"required":null}"#
    );
}
