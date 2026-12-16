//! Go's `credentialTool`: request, list, forget and write a saved secret.
use super::{Tools, result, scoped, write_file};
use crate::octet::Result;
use polymux_store::{Credential, CredentialRequest, Part, Store, valid_credential_name};
use serde::Deserialize;
use serde_json::{json, value::RawValue};

#[derive(Default, Deserialize)]
#[serde(default)]
struct Input {
    name: String,
    label: String,
    kind: String,
    origin: String,
    origins: Vec<String>,
    header: String,
    scheme: String,
    #[serde(rename = "ttlMinutes")]
    ttl_minutes: i64,
    ephemeral: bool,
    replace: bool,
    path: String,
}

pub(super) fn execute(
    tools: &mut Tools<'_>,
    call_id: &str,
    action: &str,
    args: &RawValue,
) -> Result<String> {
    scoped(tools.run)?;
    let mut input: Input = serde_json::from_str(args.get())?;
    let owner = tools.run.agent_id.clone();
    if action == "list" {
        let (_, secrets, _) = tools
            .access
            .parts()
            .ok_or("credential store is unavailable")?;
        let items = {
            let store = tools.store();
            secrets.lock().unwrap().list(&store, &owner)
        };
        return result(&items);
    }
    if !valid_credential_name(&input.name) {
        return Err(
            "use a lowercase credential name with letters, digits, hyphens or underscores".into(),
        );
    }
    if action == "forget" {
        let (_, secrets, _) = tools
            .access
            .parts()
            .ok_or("credential store is unavailable")?;
        {
            let store = tools.store();
            secrets
                .lock()
                .unwrap()
                .delete(&store, &owner, &input.name)
                .map_err(|_| "saved credential could not be read".to_owned())?;
        }
        return result(&json!({"deleted": true}));
    }
    if action == "write" {
        return write(tools, &owner, &input.name, &input.path);
    }
    request(tools, call_id, &owner, input)
}

fn request(tools: &mut Tools<'_>, call_id: &str, owner: &str, mut input: Input) -> Result<String> {
    let kind = if input.kind.is_empty() {
        "api".to_owned()
    } else {
        input.kind.clone()
    };
    if kind != "api" && kind != "ssh" {
        return Err("choose kind api or ssh".into());
    }
    if input.label.trim().is_empty() || input.label.len() > 256 {
        return Err("provide a short credential label".into());
    }
    let mut origins: Vec<String> = Vec::new();
    if kind == "ssh" {
        if !input.origins.is_empty() {
            return Err(
                "an SSH key has one host; it signs for that host through SSH_AUTH_SOCK".into(),
            );
        }
        input.origin = input.origin.trim().to_lowercase();
        if !valid_ssh_host(&input.origin) {
            return Err("give the SSH host the key is for, such as github.com".into());
        }
        input.header.clear();
        input.scheme.clear();
    }
    let origin = input.origin.clone();
    if kind == "api" {
        let bound = super::credential_origin(&input.origin)?;
        for extra in &input.origins {
            let extra = super::credential_origin(extra)?;
            if extra != bound && !origins.contains(&extra) {
                origins.push(extra);
            }
        }
        if origins.len() > 16 {
            return Err("too many bound origins".into());
        }
        if input.header.is_empty() {
            input.header = "Authorization".to_owned();
        }
        if input.scheme.is_empty() && input.header.eq_ignore_ascii_case("Authorization") {
            input.scheme = "Bearer".to_owned();
        }
        if !super::valid_header(&input.header)
            || input.scheme.len() > 32
            || input.scheme.contains(['\r', '\n', '\0'])
        {
            return Err("invalid credential header".into());
        }
    }
    // An existing secret of another origin or kind must be replaced explicitly.
    {
        let (_, secrets, _) = tools
            .access
            .parts()
            .ok_or("credential store is unavailable")?;
        let mut secrets = secrets.lock().unwrap();
        let existing = {
            let store = tools.store();
            secrets.get(&store, owner, &input.name)
        };
        match existing {
            Ok(existing) if existing.origin != origin || existing.kind != kind => {
                return Err("existing credential has another origin or kind; choose a different name or request replacement".into());
            }
            Ok(_) if !input.replace => {
                return result(&json!({
                    "name": input.name,
                    "available": true,
                    "origin": origin,
                }));
            }
            Ok(_) => {}
            Err(polymux_store::CredentialError::Missing) => {}
            Err(_) => {
                return Err(
                    "saved credential could not be read; request explicit replacement to recover"
                        .into(),
                );
            }
        }
    }
    let request = CredentialRequest {
        name: input.name.clone(),
        label: input.label.clone(),
        kind: kind.clone(),
        origin,
        origins: (!origins.is_empty()).then(|| origins.clone()),
        header: input.header.clone(),
        scheme: input.scheme.clone(),
        expires_at: (input.ttl_minutes > 0).then(|| now_millis() + input.ttl_minutes * 60_000),
        ephemeral: Some(input.ephemeral),
        status: "pending".to_owned(),
    };
    let created_at = tools.store().timestamp()?;
    let message = polymux_store::Message {
        id: format!("credential:{}:{}", tools.run.id, call_id),
        thread_id: tools.run.conversation_id.clone(),
        role: "assistant".to_owned(),
        status: "done".to_owned(),
        created_at,
        agent_id: Some(owner.to_owned()),
        run_id: Some(tools.run.id.clone()),
        parts: Some(vec![Part {
            kind: "credential".to_owned(),
            credential: Some(request),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let card = tools.store().post_message(message)?;
    tools.posted += 1;
    let status = card
        .parts
        .as_ref()
        .and_then(|parts| parts.first())
        .and_then(|part| part.credential.as_ref())
        .map_or("awaiting_user", |request| {
            if request.status == "pending" {
                "awaiting_user"
            } else {
                request.status.as_str()
            }
        });
    result(&json!({
        "message_id": card.id,
        "status": status,
        "name": input.name,
    }))
}

fn write(tools: &mut Tools<'_>, owner: &str, name: &str, path: &str) -> Result<String> {
    if !valid_credential_name(name) {
        return Err("use a saved secret name and an absolute path".into());
    }
    let (_, secrets, _) = tools
        .access
        .parts()
        .ok_or("credential store is unavailable")?;
    let credential: Credential = secrets
        .lock()
        .unwrap()
        .get(&tools.store(), owner, name)
        .map_err(|_| format!("secret {name} is unavailable"))?;
    write_file(path, &credential.value)?;
    result(&json!({"path": path, "written": true}))
}

/// Go's `sshHost`: a lowercase DNS name a private key belongs to.
fn valid_ssh_host(host: &str) -> bool {
    let bytes = host.as_bytes();
    !host.is_empty()
        && host.len() <= 253
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
}

fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}
