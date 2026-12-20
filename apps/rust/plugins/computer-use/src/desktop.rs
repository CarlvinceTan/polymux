//! The agent-desktop driver. It reads each app's accessibility tree and runs one command at a time,
//! always headless: it never passes --headed or --force, so it can't take focus, move the pointer
//! or send a shortcut the tool calls dangerous.

use crate::cua::{DEADLINE, DriverTool};
use crate::spec::{Args, Image, Spec, ToolResult};
use polymux_plugin_kit::json::{go_json, go_numbers, raw_field};
use polymux_plugin_kit::proc::spawn_error;
use polymux_plugin_kit::random_text;
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use std::process::Stdio;
use std::sync::OnceLock;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout_at};

/// Keeps one snapshot from filling the model's context.
const MAX_TEXT: usize = 120_000;

pub struct Desktop {
    pub command: String,
    session: OnceLock<String>,
    lane: Mutex<()>,
}

pub fn desktop_path() -> String {
    std::env::var("POLYMUX_AGENT_DESKTOP")
        .ok()
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| "agent-desktop".into())
}

/// `^@[a-z0-9]{1,32}:e[0-9]{1,6}$`
fn is_ref(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('@') else {
        return false;
    };
    let Some((snapshot, element)) = rest.split_once(":e") else {
        return false;
    };
    (1..=32).contains(&snapshot.len())
        && snapshot
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && (1..=6).contains(&element.len())
        && element.bytes().all(|b| b.is_ascii_digit())
}

/// `^w-[0-9]{1,12}$`
fn is_window(value: &str) -> bool {
    value.strip_prefix("w-").is_some_and(|digits| {
        (1..=12).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

/// What the model may ask agent-desktop for. Argument names are the driver's own.
pub static SPEC: Spec = Spec {
    reads: &[
        ("list_apps", "app"),
        ("list_windows", "app"),
        ("snapshot", "app window_id root skeleton"),
        ("find", "app window_id role name"),
        ("get", "ref property"),
        ("is", "ref property"),
        ("screenshot", "app window_id"),
    ],
    actions: &[
        ("launch", "app"),
        ("click", "ref"),
        ("type", "ref text"),
        ("press", "combo app window_id"),
        ("scroll", "ref direction amount"),
        ("set_value", "ref value"),
        ("select", "ref value"),
        ("toggle", "ref"),
        ("check", "ref"),
        ("uncheck", "ref"),
    ],
    check,
    missing: "If a call says agent-desktop isn't found or lacks permission, tell the user to run `agent-desktop permissions --guide` on that computer.",
};

/// The tools that act on one element of a snapshot.
const NEEDS_REF: &[&str] = &[
    "get",
    "is",
    "click",
    "type",
    "scroll",
    "set_value",
    "select",
    "toggle",
    "check",
    "uncheck",
];

fn check(tool: &str, args: &Args) -> String {
    let text = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    if NEEDS_REF.contains(&tool) && !is_ref(&text("ref")) {
        return "ref must be a qualified ref from snapshot, like @s8f3k2p9:e8.".into();
    }
    if let Some(root) = args.get("root")
        && !root.as_str().is_some_and(is_ref)
    {
        return "root must be a qualified ref from snapshot.".into();
    }
    if let Some(id) = args.get("window_id")
        && !id.as_str().is_some_and(is_window)
    {
        return "window_id must come from list_windows, like w-2263.".into();
    }
    for key in ["app", "role", "name", "combo", "property"] {
        if let Some(value) = args.get(key) {
            let short = value
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.len() <= 200 && !s.starts_with('-'));
            if !short {
                return format!("{key} must be a short text that doesn't start with a dash.");
            }
        }
    }
    for key in ["text", "value"] {
        if let Some(value) = args.get(key)
            && !value.as_str().is_some_and(|s| s.len() <= 10000)
        {
            return format!("{key} must be text of at most 10,000 bytes.");
        }
    }
    match tool {
        "launch" if text("app").is_empty() => return "Name the app to launch.".into(),
        "press" if text("combo").is_empty() => {
            return "Name the key combo to press, like cmd+c.".into();
        }
        "scroll" => {
            if let Some(direction) = args.get("direction")
                && !matches!(direction.as_str(), Some("up" | "down" | "left" | "right"))
            {
                return "direction must be up, down, left or right.".into();
            }
            if let Some(amount) = args.get("amount") {
                let value = amount.as_f64().unwrap_or(0.0);
                if !(1.0..=50.0).contains(&value) || value.fract() != 0.0 {
                    return "amount must be a whole number from 1 to 50.".into();
                }
            }
        }
        _ => {}
    }
    String::new()
}

/// The tools agent-desktop offers, with the schemas the model reads. The schema text keeps the
/// property order the Go plugin printed.
pub fn tools() -> Vec<DriverTool> {
    fn object(properties: &str, required: &[&str]) -> String {
        let required = if required.is_empty() {
            "null".to_string()
        } else {
            go_json(required)
        };
        format!(
            r#"{{"type":"object","additionalProperties":false,"properties":{{{properties}}},"required":{required}}}"#
        )
    }
    fn text(description: &str) -> String {
        format!(r#"{{"type":"string","description":"{description}"}}"#)
    }
    let reference = format!(
        r#""ref":{}"#,
        text("A qualified ref from snapshot, like @s8f3k2p9:e8.")
    );
    let app = format!(r#""app":{}"#, text("An application name."));
    let window = format!(
        r#""window_id":{}"#,
        text("A window id from list_windows, like w-2263.")
    );
    let list: Vec<(&str, &str, String)> = vec![
        (
            "list_apps",
            "List running apps. Pass app to filter.",
            object(&app, &[]),
        ),
        (
            "list_windows",
            "List windows with their ids, titles and bounds. Pass app to filter.",
            object(&app, &[]),
        ),
        (
            "snapshot",
            "Read an app's accessibility tree as JSON, with a ref for every element you can act on. Refs belong to their snapshot. Map a dense app with skeleton:true, then drill into a region with root.",
            object(
                &format!(
                    r#"{app},{window},"root":{},"skeleton":{{"type":"boolean"}}"#,
                    text("A ref to start from.")
                ),
                &[],
            ),
        ),
        (
            "find",
            "Search elements by role or name.",
            object(
                &format!(
                    r#"{app},{window},"role":{},"name":{}"#,
                    text("An accessibility role, like button."),
                    text("An accessible name or label.")
                ),
                &[],
            ),
        ),
        (
            "get",
            "Read one property of a ref: text, value, title, bounds, role or states.",
            object(
                &format!(
                    r#"{reference},"property":{}"#,
                    text("The property to read.")
                ),
                &["ref"],
            ),
        ),
        (
            "is",
            "Check one state of a ref: visible, enabled, checked, focused, expanded or selected.",
            object(
                &format!(r#"{reference},"property":{}"#, text("The state to check.")),
                &["ref"],
            ),
        ),
        (
            "screenshot",
            "Take a picture of an app's window.",
            object(&format!("{app},{window}"), &[]),
        ),
        (
            "launch",
            "Open an app by name or bundle id, in the background.",
            object(&app, &["app"]),
        ),
        ("click", "Press an element.", object(&reference, &["ref"])),
        (
            "type",
            "Insert text into a text element.",
            object(
                &format!(r#"{reference},"text":{}"#, text("The text to insert.")),
                &["ref", "text"],
            ),
        ),
        (
            "press",
            "Send a key combo such as return, escape or cmd+c to an app, without focusing it.",
            object(
                &format!(r#""combo":{},{app},{window}"#, text("The key combo.")),
                &["combo"],
            ),
        ),
        (
            "scroll",
            "Scroll an element.",
            object(
                &format!(
                    r#"{reference},"direction":{{"type":"string","enum":["up","down","left","right"]}},"amount":{{"type":"integer","minimum":1,"maximum":50}}"#
                ),
                &["ref"],
            ),
        ),
        (
            "set_value",
            "Set an element's value directly.",
            object(
                &format!(r#"{reference},"value":{}"#, text("The new value.")),
                &["ref", "value"],
            ),
        ),
        (
            "select",
            "Choose an option in a list or dropdown.",
            object(
                &format!(r#"{reference},"value":{}"#, text("The option.")),
                &["ref", "value"],
            ),
        ),
        (
            "toggle",
            "Flip a checkbox or switch.",
            object(&reference, &["ref"]),
        ),
        (
            "check",
            "Turn a checkbox or switch on.",
            object(&reference, &["ref"]),
        ),
        (
            "uncheck",
            "Turn a checkbox or switch off.",
            object(&reference, &["ref"]),
        ),
    ];
    list.into_iter()
        .map(|(name, description, schema)| DriverTool {
            name: name.into(),
            description: description.into(),
            schema: RawValue::from_string(schema).ok(),
        })
        .collect()
}

/// Maps a tool to the agent-desktop command and the arguments it takes: the command name, its
/// arguments, and what to send on stdin. The name is empty for a tool it doesn't have.
pub fn command(tool: &str, args: &Args) -> (&'static str, Vec<String>, String) {
    let text = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let mut argv: Vec<String> = Vec::new();
    let flag = |argv: &mut Vec<String>, name: &str, key: &str| {
        let value = text(key);
        if !value.is_empty() {
            argv.extend([name.to_string(), value]);
        }
    };
    let mut stdin = String::new();
    let name = match tool {
        "list_apps" => {
            flag(&mut argv, "--app", "app");
            "list-apps"
        }
        "list_windows" => {
            flag(&mut argv, "--app", "app");
            "list-windows"
        }
        "snapshot" => {
            argv.extend(["-i".to_string(), "--compact".into()]);
            flag(&mut argv, "--app", "app");
            flag(&mut argv, "--window-id", "window_id");
            flag(&mut argv, "--root", "root");
            if args.get("skeleton") == Some(&Value::Bool(true)) {
                argv.push("--skeleton".into());
            }
            "snapshot"
        }
        "find" => {
            flag(&mut argv, "--app", "app");
            flag(&mut argv, "--window-id", "window_id");
            flag(&mut argv, "--role", "role");
            flag(&mut argv, "--name", "name");
            "find"
        }
        "get" | "is" => {
            flag(&mut argv, "--property", "property");
            argv.extend(["--".to_string(), text("ref")]);
            if tool == "get" { "get" } else { "is" }
        }
        "screenshot" => {
            flag(&mut argv, "--app", "app");
            flag(&mut argv, "--window-id", "window_id");
            "screenshot"
        }
        "launch" => {
            argv.extend(["--".to_string(), text("app")]);
            "launch"
        }
        "click" | "toggle" | "check" | "uncheck" => {
            argv.extend(["--".to_string(), text("ref")]);
            match tool {
                "click" => "click",
                "toggle" => "toggle",
                "check" => "check",
                _ => "uncheck",
            }
        }
        "type" => {
            stdin = text("text");
            argv.extend(["--stdin".to_string(), "--".into(), text("ref")]);
            "type"
        }
        "set_value" => {
            stdin = text("value");
            argv.extend(["--stdin".to_string(), "--".into(), text("ref")]);
            "set-value"
        }
        "select" => {
            argv.extend(["--".to_string(), text("ref"), text("value")]);
            "select"
        }
        "press" => {
            flag(&mut argv, "--app", "app");
            flag(&mut argv, "--window-id", "window_id");
            argv.extend(["--".to_string(), text("combo")]);
            "press"
        }
        "scroll" => {
            flag(&mut argv, "--direction", "direction");
            if let Some(amount) = args.get("amount").and_then(Value::as_f64) {
                argv.extend(["--amount".to_string(), (amount as i64).to_string()]);
            }
            argv.extend(["--".to_string(), text("ref")]);
            "scroll"
        }
        _ => "",
    };
    (name, argv, stdin)
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    ok: bool,
    #[serde(default, deserialize_with = "raw_field")]
    data: Option<Box<RawValue>>,
    #[serde(default)]
    error: Option<Fault>,
}

#[derive(Deserialize)]
struct Fault {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

impl Desktop {
    pub fn new(command: String) -> Desktop {
        Desktop {
            command,
            session: OnceLock::new(),
            lane: Mutex::new(()),
        }
    }

    pub async fn call(
        &self,
        deadline: Instant,
        tool: &str,
        mut args: Args,
    ) -> Result<ToolResult, String> {
        let session = self
            .session
            .get_or_init(|| format!("polymux-{}", random_text()));
        let mut arguments = Value::Object(std::mem::take(&mut args));
        go_numbers(&mut arguments);
        let args = arguments.as_object().cloned().unwrap_or_default();
        let (name, argv, stdin) = command(tool, &args);
        if name.is_empty() {
            return Err(format!("agent-desktop has no tool {tool}"));
        }
        let _lane = self.lane.lock().await;
        let mut cmd = Command::new(&self.command);
        cmd.arg(name)
            .args(["--session", session])
            .args(&argv)
            .stdin(if stdin.is_empty() {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let spawned = cmd.spawn();
        let (stdout, stderr, spawn_failure) = match spawned {
            Ok(mut child) => {
                if let Some(mut pipe) = child.stdin.take() {
                    let bytes = stdin.into_bytes();
                    tokio::spawn(async move {
                        let _ = pipe.write_all(&bytes).await;
                    });
                }
                match timeout_at(deadline, child.wait_with_output()).await {
                    Err(_) => {
                        return Err(format!(
                            "driver call canceled; a dispatched action may already have run: {DEADLINE}"
                        ));
                    }
                    Ok(Ok(output)) => (output.stdout, output.stderr, None),
                    Ok(Err(error)) => (Vec::new(), Vec::new(), Some(error)),
                }
            }
            Err(error) => (Vec::new(), Vec::new(), Some(error)),
        };
        let Ok(envelope) = serde_json::from_slice::<Envelope>(&stdout) else {
            if let Some(error) = spawn_failure
                && error.kind() == std::io::ErrorKind::NotFound
            {
                let failure = spawn_error(&self.command, &error);
                return Err(format!("can't start agent-desktop: {failure}"));
            }
            return Err(format!(
                "agent-desktop gave no answer: {}",
                String::from_utf8_lossy(&stderr).trim()
            ));
        };
        if !envelope.ok {
            let message = envelope.error.map_or("failed".to_string(), |fault| {
                format!("{}: {}", fault.code, fault.message)
            });
            return Ok(ToolResult::error(format!("Error: {message}")));
        }
        if tool == "screenshot"
            && let Some(data) = &envelope.data
            && let Ok(shot) = serde_json::from_str::<Shot>(data.get())
            && !shot.data.is_empty()
        {
            return Ok(ToolResult {
                text: "Screenshot taken.".into(),
                images: vec![Image {
                    data: shot.data,
                    mime_type: "image/png".into(),
                }],
                ..ToolResult::default()
            });
        }
        let raw = envelope.data.as_ref().map_or("", |data| data.get());
        let (mut text, mut structured) = (
            raw.to_string(),
            envelope
                .data
                .as_ref()
                .map(|data| polymux_plugin_kit::json::compacted(data)),
        );
        if text.len() > MAX_TEXT {
            text = format!(
                "{}\n[cut: read a smaller region with root, or a skeleton]",
                String::from_utf8_lossy(&text.as_bytes()[..MAX_TEXT])
            );
            structured = None;
        }
        if text.is_empty() || text == "null" {
            text = "Done.".into();
            structured = None;
        }
        Ok(ToolResult {
            text,
            structured,
            ..ToolResult::default()
        })
    }
}

#[derive(Deserialize)]
struct Shot {
    #[serde(default)]
    data: String,
}
