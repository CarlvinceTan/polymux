//! Go's `manage_integrations`: shared MCP setup, skills, devices and CLI tools for a bot.
use super::{Manage, Result};
use crate::serve::agents_api::valid_mcp;
use polymux_store::{Integrations, McpServer, Store};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::collections::BTreeMap;

/// Lists a remove emptied: Go's in-memory definition then holds an empty slice, not a nil one,
/// until the server restarts.
static EMPTIED: std::sync::Mutex<Option<std::collections::HashMap<String, (bool, bool)>>> =
    std::sync::Mutex::new(None);

#[derive(Default, Deserialize)]
#[serde(default)]
struct Input {
    action: String,
    agent_id: String,
    name: String,
    url: String,
    headers: Option<BTreeMap<String, String>>,
    command: String,
    env: Option<BTreeMap<String, String>>,
    args: Vec<String>,
    path: String,
    host: String,
    native_only: Option<bool>,
}

pub(super) fn execute(manage: &mut Manage<'_>, args: &RawValue) -> Result<String> {
    let run = manage.run;
    // Go's scopedTurn: an introduction has no private context, and the bot must sit in its chat.
    if run.trigger == "created" {
        return Err("private context is unavailable in this turn".into());
    }
    if !manage.store.member(&run.agent_id, &run.conversation_id)? {
        return Err("invalid group members".into());
    }
    if run.agent_id != run.conversation_id {
        return Err("integration setup is direct-chat only".into());
    }
    let mut input: Input = serde_json::from_str(args.get())?;
    if input.agent_id.is_empty() {
        input.agent_id = run.agent_id.clone();
    }
    if input.agent_id != run.agent_id && matches!(input.action.as_str(), "enable_cli" | "device") {
        return Err("a bot can only set up skills and MCP for another bot".into());
    }
    let id = input.agent_id.clone();
    let Some((previous, mut d)) = manage.store.integrations(&id)? else {
        return Err("integration owner unavailable".into());
    };
    if manage.store.profile(&id)?.is_none() {
        return Err("integration owner unavailable".into());
    }
    let removed_skill = input.action == "remove" && d.skills.contains(&input.path);
    match input.action.as_str() {
        "list" => return list(manage, &id, &d),
        "attach" | "detach" => {
            let legacy = d.mcp.iter().any(|server| server.name == input.name);
            let enabled = input.action == "attach";
            manage
                .store
                .bind_mcp(&id, &input.name, Some(enabled), None, legacy)
                .map_err(mcp_error)?;
            return loaded(manage, &id);
        }
        "device" => {
            if !valid_device(&input.name, &input.host) {
                return Err("choose a simple device name and existing SSH host".into());
            }
            let device = (input.name.clone(), input.host.clone());
            match d.devices.iter().position(|item| item.0 == device.0) {
                None => d.devices.push(device),
                Some(index) => d.devices[index] = device,
            }
        }
        "enable_cli" => {
            d.tools = Some(
                ["read", "write", "edit", "bash", "find", "ls"]
                    .map(str::to_owned)
                    .to_vec(),
            );
        }
        "skill" => {
            let path = std::path::Path::new(&input.path);
            if !path.is_absolute()
                || path.extension().and_then(|ext| ext.to_str()) != Some("md")
                || input.path.len() > 2048
            {
                return Err("use an absolute Markdown skill path".into());
            }
            if !std::fs::metadata(path).is_ok_and(|info| info.is_file()) {
                return Err("skill file is unavailable".into());
            }
            if !d.skills.contains(&input.path) {
                d.skills.push(input.path.clone());
            }
        }
        "mcp" => {
            if input.name.is_empty()
                || input.name.len() > 64
                || input.name.contains([' ', '/', '\\', '.', ':', '_'])
                || input.url.is_empty() == input.command.is_empty()
                || input.command.len() > 2048
                || input.args.len() > 32
            {
                return Err(
                    "use a unique simple name and exactly one MCP URL or executable".into(),
                );
            }
            if input.args.iter().any(|arg| arg.len() > 2048) {
                return Err("MCP argument too long".into());
            }
            if !input.url.is_empty() {
                let ok = url::Url::parse(&input.url).is_ok_and(|u| {
                    !u.host_str().unwrap_or_default().is_empty()
                        && u.username().is_empty()
                        && u.password().is_none()
                        && u.query().is_none()
                        && input.url.len() <= 2048
                        && matches!(u.scheme(), "http" | "https")
                });
                if !ok {
                    return Err(
                        "use an HTTP(S) MCP URL without inline credentials or query parameters"
                            .into(),
                    );
                }
            }
            let mut config = McpServer {
                name: input.name.clone(),
                url: input.url.clone(),
                headers: input.headers.clone(),
                command: input.command.clone(),
                args: input.args.clone(),
                env: input.env.clone(),
                ..Default::default()
            };
            match d.mcp.iter().position(|server| server.name == input.name) {
                None => d.mcp.push(config),
                Some(index) => {
                    let old = &d.mcp[index];
                    config.native_only = old.native_only;
                    if config.command == old.command && config.env.is_none() {
                        config.env = old.env.clone();
                    }
                    if !config.url.is_empty() && config.url == old.url && config.headers.is_none() {
                        config.headers = old.headers.clone();
                    }
                    d.mcp[index] = config;
                }
            }
            if let Some(native_only) = input.native_only
                && let Some(item) = d.mcp.iter_mut().find(|item| item.name == input.name)
            {
                item.native_only = native_only;
            }
        }
        "remove" => {
            let (had_devices, had_skills) = (!d.devices.is_empty(), !d.skills.is_empty());
            d.mcp.retain(|server| server.name != input.name);
            d.devices.retain(|device| device.0 != input.name);
            d.skills.retain(|path| *path != input.path);
            let mut emptied = EMPTIED
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = emptied
                .get_or_insert_default()
                .entry(id.clone())
                .or_default();
            entry.0 |= had_devices && d.devices.is_empty();
            entry.1 |= had_skills && d.skills.is_empty();
        }
        _ => return Err("invalid integration action".into()),
    }
    if d.mcp.len() > 64 || d.skills.len() > 16 || d.devices.len() > 16 {
        return Err("integration limit reached".into());
    }
    let data = manage
        .store
        .encode_integrations(&id, &d)?
        .ok_or("integration owner unavailable")?;
    if input.action == "mcp" {
        register(manage.store, &id, &input, &mut d)?;
    } else if input.action == "remove" {
        manage.store.remove_integrations(&id, &input.name, &d)?;
    } else if previous == data {
        return super::emit_sorted(json!({"configured": true, "available": "already set up"}));
    } else {
        manage.store.write_definition(&id, &data)?;
    }
    manage.store.revise_session(&id);
    let mut changes: Vec<(&str, String, String)> = Vec::new();
    if input.action == "mcp" {
        changes.push(("connector.added", input.name.clone(), input.name.clone()));
    }
    if input.action == "device" {
        changes.push(("device.added", input.name.clone(), input.name.clone()));
    }
    if input.action == "skill" || removed_skill {
        let path = std::path::Path::new(&input.path);
        let mut label = base(path);
        if label == "SKILL.md" {
            label = path.parent().map(base).unwrap_or_default();
        }
        let kind = if input.action == "remove" {
            "skill.removed"
        } else {
            "skill.saved"
        };
        changes.push((kind, input.path.clone(), label));
    }
    if input.action == "remove" && !input.name.is_empty() {
        let before: Value = serde_json::from_str(&previous)?;
        if before["mcp"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["name"] == input.name.as_str()))
        {
            changes.push(("connector.removed", input.name.clone(), input.name.clone()));
        }
        if before["devices"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["name"] == input.name.as_str()))
        {
            changes.push(("device.removed", input.name.clone(), input.name.clone()));
        }
    }
    for (kind, object, label) in changes {
        manage
            .store
            .activity(&run.conversation_id, kind, &object, &label)?;
    }
    loaded(manage, &id)
}

/// Go's `filepath.Base`.
fn base(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_owned())
}

fn valid_device(name: &str, host: &str) -> bool {
    let token = |text: &str, first_rest: fn(char) -> bool| {
        let mut chars = text.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            && chars.all(first_rest)
    };
    let part = |text: &str| {
        token(text, |c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')
        })
    };
    let host_ok = host.len() <= 256
        && match host.split_once('@') {
            Some((user, rest)) => part(user) && part(rest) && !rest.contains('@'),
            None => part(host),
        };
    !name.is_empty()
        && name.len() <= 64
        && !name.contains([' ', '/', '\\', '.', ':', '_'])
        && host_ok
}

fn mcp_error(error: polymux_store::McpWriteError) -> Box<dyn std::error::Error + Send + Sync> {
    use polymux_store::{McpError, McpWriteError};
    match error {
        McpWriteError::Failed(error) => error.to_string().into(),
        McpWriteError::Refused(McpError::Hidden) => {
            "MCP connection is hidden from this agent".into()
        }
        McpWriteError::Refused(McpError::Unknown) => "MCP connection not found".into(),
        McpWriteError::Refused(McpError::Limit) => "MCP connection limit reached".into(),
    }
}

/// Go's `registerMCP` for the bot's own connection.
fn register(store: &mut Store, id: &str, input: &Input, d: &mut Integrations) -> Result<()> {
    let index = d
        .mcp
        .iter()
        .position(|config| config.name == input.name)
        .ok_or("invalid MCP configuration")?;
    let mut config = d.mcp[index].clone();
    if !valid_mcp(&config) {
        return Err("invalid MCP configuration".into());
    }
    for record in store.mcp_records()? {
        if record.name == config.name {
            let old: McpServer = serde_json::from_str(&record.data)?;
            if !config.command.is_empty() && config.command == old.command && config.env.is_none() {
                config.env = old.env.clone();
            }
            if !config.url.is_empty() && config.url == old.url && config.headers.is_none() {
                config.headers = old.headers.clone();
            }
            if input.native_only.is_none() {
                config.native_only = old.native_only;
            }
        }
    }
    if let Some(native_only) = input.native_only {
        config.native_only = native_only;
    }
    for local in d.mcp.iter_mut().filter(|local| local.name == config.name) {
        *local = config.clone();
    }
    let raw = polymux_settings::to_json(&config).ok_or("could not encode tool result")?;
    let legacy = polymux_settings::to_json(&d.mcp).ok_or("could not encode tool result")?;
    store
        .register_mcp(&config.name, &raw, Some(id), Some(&legacy))
        .map_err(mcp_error)
}

fn list(manage: &mut Manage<'_>, id: &str, d: &Integrations) -> Result<String> {
    let store = &*manage.store;
    let mut values: BTreeMap<String, (bool, bool, bool)> = BTreeMap::new();
    for record in store.mcp_records()? {
        values.insert(record.name, (false, false, true));
    }
    for config in &d.mcp {
        values.entry(config.name.clone()).or_default().0 = true;
    }
    for (name, enabled, hidden) in store.mcp_bindings(id)? {
        let item = values.entry(name).or_default();
        item.0 = enabled && !hidden;
        item.1 = hidden;
    }
    let names: Vec<&String> = values
        .iter()
        .filter(|(_, item)| item.0 && !item.1)
        .map(|(name, _)| name)
        .collect();
    let available: Vec<&String> = values
        .iter()
        .filter(|(_, item)| item.2 && !item.1)
        .map(|(name, _)| name)
        .collect();
    let folder = manage.data.join("agents").join(id).join("skills");
    let devices: Vec<Value> = d
        .devices
        .iter()
        .map(|(name, host)| json!({"name": name, "host": host}))
        .collect();
    let (empty_devices, empty_skills) = EMPTIED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .and_then(|emptied| emptied.get(id).copied())
        .unwrap_or_default();
    let nil = |items: Vec<Value>, empty: bool| {
        if items.is_empty() && !empty {
            Value::Null
        } else {
            Value::Array(items)
        }
    };
    super::emit_top_sorted(json!({
        "mcp": names,
        "availableMCP": available,
        "skills": nil(d.skills.iter().map(|path| json!(path)).collect(), empty_skills),
        "skillFolder": folder.to_string_lossy(),
        "tools": d.tools,
        "devices": nil(devices, empty_devices),
    }))
}

/// Go's `loaded`: arranges for a changed bot to pick up its setup without waiting for a message.
fn loaded(manage: &mut Manage<'_>, target: &str) -> Result<String> {
    let run = manage.run;
    if target == run.agent_id {
        let isolated = matches!(
            run.trigger.as_str(),
            "child" | "routine" | "review" | "event" | "task"
        );
        if isolated {
            return super::emit_sorted(json!({"configured": true, "available": "next turn"}));
        }
        *manage.reload = true;
        return super::emit_sorted(json!({
            "configured": true,
            "available": "finish this turn and you continue automatically with it loaded",
        }));
    }
    if let Some(busy) = manage.store.running_run(target)? {
        manage
            .store
            .queue_note(&busy, &format!("reload:{}", busy.id), super::RELOAD_NOTE)?;
    }
    super::emit_sorted(json!({"configured": true, "available": "on that bot's next turn"}))
}
