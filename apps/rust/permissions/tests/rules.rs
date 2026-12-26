//! The Go plugin's main_test.go, ported case for case.

use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;

use permissions::book::Book;
use permissions::json::J;
use permissions::rules::{
    Call, EFFECT_ALLOW, EFFECT_ASK, EFFECT_DENY, KIND_COMMAND, KIND_READ, KIND_TOOL, KIND_WRITE,
    Rule, evaluate,
};
use permissions::service::{Service, present};

fn rule(effect: &str, kind: &str, pattern: &str) -> Rule {
    Rule::new(effect, kind, pattern)
}

fn call(tool: &str, args: &[(&str, J)], dir: &str) -> Call {
    let entries = args
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    Call {
        tool: tool.to_string(),
        dir: dir.to_string(),
        args: if args.is_empty() {
            None
        } else {
            Some(J::Obj(entries))
        },
        ..Call::default()
    }
}

fn text(value: &str) -> J {
    J::Str(value.to_string())
}

fn bash(line: &str) -> Call {
    call("bash", &[("command", text(line))], "/work")
}

fn path_call(tool: &str, path: &str, dir: &str) -> Call {
    call(tool, &[("path", text(path))], dir)
}

#[test]
fn tools() {
    let rules = [
        rule(EFFECT_DENY, KIND_TOOL, "message_agent"),
        rule(EFFECT_DENY, KIND_TOOL, "github__*"),
    ];
    for (tool, allowed) in [
        ("message_agent", false),
        ("github__create_issue", false),
        ("gitlab__x", true),
        ("read", true),
    ] {
        assert_eq!(
            evaluate(&rules, &call(tool, &[], "/work")).allow,
            allowed,
            "{tool}"
        );
    }
    let only = [rule(EFFECT_ALLOW, KIND_TOOL, "read")];
    assert!(evaluate(&only, &call("read", &[], "/work")).allow);
    assert!(
        !evaluate(&only, &call("bash", &[], "/work")).allow,
        "allow rules should make a tool allow list"
    );
}

// HOME is read by the rules, so the path tests run in one test that owns it.
// Unix only: it reads $HOME and makes unprivileged symlinks.
#[cfg(unix)]
#[test]
fn paths() {
    let home = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(home.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    // SAFETY: nothing else in this test binary reads HOME, and this is the only test that sets it.
    unsafe { std::env::set_var("HOME", &home) };
    let dir = format!("{home}/work");
    for folder in [
        format!("{home}/.ssh"),
        format!("{dir}/src"),
        format!("{dir}/docs"),
    ] {
        fs::create_dir_all(folder).unwrap();
    }
    symlink(format!("{home}/.ssh"), format!("{dir}/keys")).unwrap();
    symlink(format!("{home}/.ssh"), format!("{dir}/src/keys")).unwrap();
    let denied = [rule(EFFECT_DENY, KIND_READ, "~/.ssh/**")];
    for path in [
        "~/.ssh/id".to_string(),
        "../.ssh/id".to_string(),
        "@~/.ssh/id".to_string(),
        format!("{home}/.ssh"),
        "keys/id".to_string(),
        "src/../../.ssh/id".to_string(),
        format!("file://{home}/.ssh/id"),
        format!("file://{home}/%2Essh/id"),
        "keys/new/id".to_string(),
    ] {
        assert!(
            !evaluate(&denied, &path_call("read", &path, &dir)).allow,
            "read {path} got through"
        );
    }
    assert!(
        evaluate(&denied, &path_call("read", "src/a", &dir)).allow,
        "an unrelated read was blocked"
    );
    assert!(
        !evaluate(&denied, &path_call("ls", &format!("{home}/.ssh"), &dir)).allow,
        "ls reached a denied folder"
    );
    assert!(
        evaluate(&denied, &path_call("write", "~/.ssh/id", &dir)).allow,
        "a read rule bound a write"
    );
    let written = [
        rule(EFFECT_ALLOW, KIND_WRITE, "src/**"),
        rule(EFFECT_DENY, KIND_WRITE, "src/secret.*"),
    ];
    for (path, allowed) in [
        ("src/a/b.go", true),
        ("src", true),
        ("src/secret.env", false),
        ("docs/a", false),
        ("../src/a", false),
        ("src/keys/id", false),
    ] {
        assert_eq!(
            evaluate(&written, &path_call("edit", path, &dir)).allow,
            allowed,
            "edit {path}"
        );
    }
    let nested = [rule(EFFECT_DENY, KIND_READ, "**/.env")];
    for (path, allowed) in [(".env", false), ("src/.env", false), ("src/env", true)] {
        assert_eq!(
            evaluate(&nested, &path_call("read", path, &dir)).allow,
            allowed,
            "read {path}"
        );
    }
}

#[test]
fn command_allow_list() {
    let rules = [
        rule(EFFECT_ALLOW, KIND_COMMAND, "git *"),
        rule(EFFECT_ALLOW, KIND_COMMAND, "npm test"),
        rule(EFFECT_DENY, KIND_COMMAND, "git push *"),
    ];
    let cases: &[(&str, bool)] = &[
        ("git status", true),
        ("git", true),
        ("git log | git tag", true),
        ("git log 2>/dev/null", true),
        ("git log 2>&1", true),
        ("npm test", true),
        (r#""git" log"#, true),
        (r"gi\t log", true),
        ("git log $REF", true),
        ("", true),
        ("npm test --watch", false),
        ("git push origin main", false),
        ("git status; rm -rf x", false),
        ("git status && rm -rf x", false),
        ("git log $(rm x)", false),
        ("git log `rm x`", false),
        ("(rm x)", false),
        ("if true; then git log; fi", false),
        ("FOO=1 git log", false),
        ("PATH=/tmp; git log", false),
        ("git log > ~/.ssh/key", false),
        ("git log >> notes", false),
        ("$(echo git) log", false),
        ("$CMD log", false),
        ("{g,}it log", false),
        ("gi? log", false),
        ("/tmp/git log", false),
        ("./git log", false),
        ("git() { rm x; }; git log", false),
        ("export PATH=/tmp", false),
        ("git log <<< $(rm x)", false),
        ("git log (", false),
    ];
    for (line, allowed) in cases {
        assert_eq!(evaluate(&rules, &bash(line)).allow, *allowed, "{line:?}");
    }
}

#[test]
fn command_deny() {
    let rules = [rule(EFFECT_DENY, KIND_COMMAND, "rm *")];
    for (line, allowed) in [
        ("ls", true),
        ("rm x", false),
        ("rm", false),
        ("/bin/rm x", false),
        ("r'm' x", false),
        (r"r\m x", false),
        ("ls && rm x", false),
        ("FOO=1 make", true),
    ] {
        assert_eq!(evaluate(&rules, &bash(line)).allow, allowed, "{line:?}");
    }
    assert!(
        !evaluate(&[rule(EFFECT_DENY, KIND_COMMAND, "")], &bash("ls")).allow,
        "an empty pattern should cover every command"
    );
    let remote = call(
        "run_device",
        &[("command", text("rm")), ("args", J::Arr(vec![text("x")]))],
        "/work",
    );
    assert!(
        !evaluate(&rules, &remote).allow,
        "run_device got past a command rule"
    );
}

#[test]
fn ask_needs_a_person() {
    let mut rules = vec![rule(EFFECT_ASK, KIND_COMMAND, "rm *")];
    let decision = evaluate(&rules, &bash("rm -rf build"));
    let ask = decision.ask.as_ref().expect("an ask");
    assert!(!decision.allow);
    assert_eq!(
        (ask.title.as_str(), ask.detail.as_str(), ask.options.len()),
        ("Run this command?", "rm -rf build", 3)
    );
    let mut with_deny = rules.clone();
    with_deny.push(rule(EFFECT_DENY, KIND_COMMAND, "rm *"));
    assert!(
        evaluate(&with_deny, &bash("rm -rf build")).ask.is_none(),
        "a deny rule should beat ask"
    );
    // An allow list doesn't silently approve a call an ask rule covers.
    rules = vec![
        rule(EFFECT_ALLOW, KIND_COMMAND, "git *"),
        rule(EFFECT_ASK, KIND_COMMAND, "git push *"),
    ];
    let decision = evaluate(&rules, &bash("git push origin"));
    assert!(
        decision.ask.is_some() && !decision.allow,
        "ask lost to the allow list: {decision:?}"
    );
    let decision = evaluate(&rules, &bash("git status"));
    assert!(
        decision.allow && decision.ask.is_none(),
        "an unrelated command was held: {decision:?}"
    );
}

fn served() -> (tempfile::TempDir, Service, String) {
    let root = tempfile::tempdir().unwrap();
    // Windows' canonical form starts with \\?\, which takes no forward slashes.
    let real = fs::canonicalize(root.path()).unwrap().display().to_string();
    let home = format!("{}/permissions", real.trim_start_matches(r"\\?\"));
    let data = format!("{home}/data");
    fs::create_dir_all(&data).unwrap();
    let book = Book::open(format!("{data}/rules.json").into()).unwrap();
    (root, Service::new(book, home, "token".to_string()), data)
}

#[test]
fn always_remembers_the_call() {
    let (_root, service, _) = served();
    service
        .book
        .set(
            "a",
            vec![Rule {
                id: "1".into(),
                ..rule(EFFECT_ASK, KIND_COMMAND, "rm *")
            }],
        )
        .unwrap();
    let mut call = bash("rm -rf build");
    call.chat = "a".to_string();
    assert!(service.decide(&call).unwrap().ask.is_some());
    call.answer = "allow_once".to_string();
    let decision = service.decide(&call).unwrap();
    assert!(
        decision.allow && service.book.rules("a").len() == 1,
        "allow once changed the rules"
    );
    call.answer = "allow_always".to_string();
    let decision = service.decide(&call).unwrap();
    assert!(
        decision.allow && service.book.rules("a").len() == 2,
        "always didn't remember the call"
    );
    let rules = service.book.rules("a");
    assert_eq!(
        (
            rules[1].effect.as_str(),
            rules[1].kind.as_str(),
            rules[1].pattern.as_str()
        ),
        (EFFECT_ALLOW, KIND_COMMAND, "rm -rf build")
    );
    call.answer = String::new();
    let decision = service.decide(&call).unwrap();
    assert!(
        decision.allow && decision.ask.is_none(),
        "the remembered call asked again"
    );
    call.answer = "deny".to_string();
    let decision = service.decide(&call).unwrap();
    assert!(
        !decision.allow && decision.reason.contains("declined"),
        "deny ran the call"
    );
}

#[test]
fn reason_tells_the_bot_to_stop() {
    let decision = evaluate(
        &[rule(EFFECT_DENY, KIND_READ, "/secret")],
        &path_call("read", "/secret/a", "/work"),
    );
    for part in ["deny read /secret", "/secret/a", "Don't try another way"] {
        assert!(decision.reason.contains(part), "{}", decision.reason);
    }
}

#[test]
fn unreadable_rules_stop_the_service() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rules.json");
    fs::write(&path, "{").unwrap();
    assert!(Book::open(path).is_err(), "damaged rules were accepted");
}

// No chat can open the plugin's own folder to a bot, whatever its rules say.
#[test]
fn bots_cant_reach_the_plugin() {
    let (_root, service, data) = served();
    let path = format!("{data}/rules.json");
    service
        .book
        .set(
            "a",
            vec![Rule {
                id: "1".into(),
                ..rule(EFFECT_ALLOW, KIND_WRITE, "**")
            }],
        )
        .unwrap();
    for tool in ["read", "write", "edit"] {
        let mut input = path_call(tool, &path, "/work");
        input.chat = "a".to_string();
        assert!(
            !service.decide(&input).unwrap().allow,
            "{tool} reached the rules"
        );
    }
    let mut free = path_call("read", &path, "/work");
    free.chat = "b".to_string();
    assert!(
        !service.decide(&free).unwrap().allow,
        "the plugin's folder needs guarding with no rules set"
    );
}

#[test]
fn exposed_follows_commands() {
    let read = rule(EFFECT_DENY, KIND_READ, "~/.ssh/**");
    let cases: BTreeMap<&str, (Vec<Rule>, bool)> = BTreeMap::from([
        ("no rules", (vec![], false)),
        (
            "tool only",
            (vec![rule(EFFECT_DENY, KIND_TOOL, "message_agent")], false),
        ),
        ("open", (vec![read.clone()], true)),
        (
            "bash denied",
            (
                vec![read.clone(), rule(EFFECT_DENY, KIND_TOOL, "bash")],
                false,
            ),
        ),
        (
            "all denied",
            (
                vec![read.clone(), rule(EFFECT_DENY, KIND_COMMAND, "")],
                false,
            ),
        ),
        (
            "allow listed",
            (
                vec![read.clone(), rule(EFFECT_ALLOW, KIND_COMMAND, "git *")],
                false,
            ),
        ),
        (
            "deny listed",
            (
                vec![read.clone(), rule(EFFECT_DENY, KIND_COMMAND, "rm *")],
                true,
            ),
        ),
    ]);
    for (name, (rules, want)) in cases {
        assert_eq!(present(rules).exposed, want, "{name}");
    }
}

/// The outcome each ask option carries for a call every rule kind asks about.
#[cfg(unix)]
fn outcomes(call: &Call) -> Vec<(String, String)> {
    let rules = [
        rule(EFFECT_ASK, KIND_TOOL, ""),
        rule(EFFECT_ASK, KIND_READ, ""),
        rule(EFFECT_ASK, KIND_WRITE, ""),
        rule(EFFECT_ASK, KIND_COMMAND, ""),
    ];
    let decision = evaluate(&rules, call);
    let ask = decision.ask.expect("the rules ask");
    ask.options.into_iter().map(|option| (option.id, option.outcome)).collect()
}

#[cfg(unix)]
fn remote(call: &Call) -> bool {
    let options = outcomes(call);
    assert_eq!(options[1], ("allow_always".to_string(), "allow".to_string()), "always is never answered by code");
    assert_eq!(options[2], ("deny".to_string(), "deny".to_string()));
    match options[0].1.as_str() {
        "allow_once" => true,
        "allow" => false,
        other => panic!("unexpected outcome {other}"),
    }
}

// Unix only: it makes an unprivileged symlink.
#[cfg(unix)]
#[test]
fn only_low_risk_asks_can_be_allowed_once_away_from_the_app() {
    let dir = std::env::temp_dir().join(format!("permissions-risk-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    let dir = dir.canonicalize().unwrap();
    let work = dir.to_str().unwrap();
    // Reads inside the workspace.
    for (tool, path) in [("read", "src/main.rs"), ("ls", ""), ("find", "src"), ("grep", "src")] {
        assert!(remote(&path_call(tool, path, work)), "{tool} {path}");
    }
    // Reads outside the workspace, of secrets, or through a link out of it.
    symlink("/etc", dir.join("etc-link")).unwrap();
    for (tool, path) in [
        ("read", "/etc/hosts"),
        ("read", "../outside"),
        ("read", "~/notes"),
        ("read", ".env"),
        ("read", "config/.ENV.local"),
        ("ls", ".ssh"),
        ("read", "keys/server.pem"),
        ("read", "my-vault.kdbx"),
        ("grep", "secrets"),
        ("read", "etc-link/hosts"),
        ("attach_file", "src/main.rs"),
    ] {
        assert!(!remote(&path_call(tool, path, work)), "{tool} {path}");
    }
    // A workspace that isn't an absolute folder can't vouch for anything.
    assert!(!remote(&path_call("read", "a", "")));
    // Writes, commands and other tools.
    assert!(!remote(&path_call("write", "src/a", work)));
    assert!(!remote(&path_call("edit", "src/a", work)));
    assert!(!remote(&call("bash", &[("command", text("ls"))], work)));
    assert!(!remote(&call("vault_list", &[], work)));
    assert!(!remote(&call("delete_file", &[("path", text("src/a"))], work)));
    // Network fetches: a plain GET or HEAD only.
    let fetch = |extra: &[(&str, J)]| {
        let mut args = vec![("url", text("https://new.example.com/page"))];
        args.extend(extra.iter().cloned());
        call("http_request", &args, work)
    };
    assert!(remote(&fetch(&[])));
    assert!(remote(&fetch(&[("method", text("GET"))])));
    assert!(remote(&fetch(&[("method", text("HEAD")), ("headers", J::Obj(Vec::new()))])));
    for extra in [
        vec![("method", text("POST"))],
        vec![("method", text("DELETE"))],
        vec![("body", text("x"))],
        vec![("credential", text("github"))],
        vec![("basic", text("me:{{secret:pw}}"))],
        vec![("headers", J::Obj(vec![("Authorization".to_string(), text("Bearer x"))]))],
        vec![("url", text("https://x.example/?k={{secret:key}}"))],
        vec![("method", J::Num)],
        vec![("future", text("field"))],
    ] {
        assert!(!remote(&fetch(&extra)), "{:?}", extra.iter().map(|(k, _)| *k).collect::<Vec<_>>());
    }
    assert!(!remote(&call("http_request", &[("url", text("file:///etc/hosts"))], work)));
    assert!(!remote(&call("http_request", &[], work)));
    let _ = fs::remove_dir_all(&dir);
}
