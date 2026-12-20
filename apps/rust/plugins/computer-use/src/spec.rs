//! What the model may ask a driver for, and the approval gate built on it.

use polymux_plugin_kit::json::{go_json, go_numbers};
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

pub type Args = Map<String, Value>;

/// One call as the model writes it: a driver tool and its arguments.
#[derive(Debug, Default)]
pub struct Input {
    pub tool: String,
    pub args: Option<Args>,
}

/// Reads an `{tool, args}` object the lenient way Go's `Unmarshal` does. The flag is false when it
/// found a decoding error, although whatever decoded is still kept.
pub fn parse_input(raw: Option<&Value>) -> (Input, bool) {
    let mut input = Input::default();
    let Some(raw) = raw else {
        return (input, false);
    };
    match raw {
        Value::Null => (input, true),
        Value::Object(map) => {
            let mut ok = true;
            match find(map, "tool") {
                None | Some(Value::Null) => {}
                Some(Value::String(tool)) => input.tool = tool.clone(),
                Some(_) => ok = false,
            }
            match find(map, "args") {
                None | Some(Value::Null) => {}
                Some(Value::Object(args)) => {
                    let mut args = Value::Object(args.clone());
                    go_numbers(&mut args);
                    input.args = args.as_object().cloned();
                }
                Some(_) => ok = false,
            }
            (input, ok)
        }
        _ => (input, false),
    }
}

fn find<'a>(map: &'a Args, key: &str) -> Option<&'a Value> {
    map.get(key).or_else(|| {
        map.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    })
}

/// What a tool returns to Polymux.
#[derive(Debug, Default, Serialize)]
pub struct ToolResult {
    pub text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured: Option<Box<RawValue>>,
    #[serde(rename = "isError", skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

impl ToolResult {
    pub fn text(text: impl Into<String>) -> ToolResult {
        ToolResult {
            text: text.into(),
            ..ToolResult::default()
        }
    }

    pub fn error(text: impl Into<String>) -> ToolResult {
        ToolResult {
            is_error: true,
            ..ToolResult::text(text)
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Image {
    pub data: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
}

/// A driver's allowlist: which tools only read, which act, and the arguments each accepts.
pub struct Spec {
    /// Each tool with the argument names it accepts, separated by spaces.
    pub reads: &'static [(&'static str, &'static str)],
    pub actions: &'static [(&'static str, &'static str)],
    /// Driver-specific rules on top of the generic ones: why a call is refused, or "".
    pub check: fn(&str, &Args) -> String,
    /// What to tell the user when the driver is absent or lacks a permission.
    pub missing: &'static str,
}

fn lookup(table: &'static [(&'static str, &'static str)], tool: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, keys)| *keys)
}

impl Spec {
    pub fn offers(&self, tool: &str) -> bool {
        lookup(self.reads, tool).is_some() || lookup(self.actions, tool).is_some()
    }

    /// Whether a tool changes something, so it needs approval.
    pub fn is_action(&self, tool: &str) -> bool {
        lookup(self.actions, tool).is_some()
    }

    /// A tool's argument names.
    pub fn accepts(&self, tool: &str) -> &'static str {
        lookup(self.reads, tool)
            .or_else(|| lookup(self.actions, tool))
            .unwrap_or("")
    }

    /// Why a call is refused, or "" when it may run.
    pub fn check(&self, input: &Input) -> String {
        if !self.offers(&input.tool) {
            return "Computer Use doesn't offer that driver tool.".into();
        }
        if self.is_action(&input.tool) && go_json(&input.args).len() > 3500 {
            return "Shorten the action so its full arguments fit on the approval card.".into();
        }
        let empty = Args::new();
        let args = input.args.as_ref().unwrap_or(&empty);
        let accepted: Vec<&str> = self.accepts(&input.tool).split_whitespace().collect();
        for key in args.keys() {
            if !accepted.contains(&key.as_str()) {
                return format!("Unsupported Computer Use argument: {key}");
            }
        }
        (self.check)(&input.tool, args)
    }
}

/// The approval gate's answer for one tool call.
pub fn gate(spec: &Spec, tool: &str, args: Option<&Value>, answer: &str) -> Value {
    if tool != "computer_use__call" {
        return json!({"allow": true});
    }
    let (input, _) = parse_input(args);
    let reason = spec.check(&input);
    if !reason.is_empty() {
        return json!({ "reason": reason });
    }
    if !spec.is_action(&input.tool) {
        return json!({"allow": true});
    }
    match answer {
        "computer_use_once" => json!({"allow": true}),
        "" => json!({"ask": {
            "title": "Allow Computer Use?",
            "detail": format!("{} {}", input.tool, go_json(&input.args)),
            "options": [
                {"id": "computer_use_once", "label": "Allow once", "outcome": "allow"},
                {"id": "deny", "label": "Deny", "outcome": "deny"},
            ],
        }}),
        _ => json!({"reason": "Computer Use action declined."}),
    }
}
