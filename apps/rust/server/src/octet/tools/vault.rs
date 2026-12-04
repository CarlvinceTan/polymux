//! Go's `vaultTool`: list, manage, import, request, write, fill and passkey over
//! the KeePass vault. Values never enter a tool result.
use super::{Tools, result, scoped, write_file};
use crate::octet::Result;
use polymux_store::{Part, VaultCard};
use polymux_vault::{Error, IMPORT_LIMIT, Imported, KDBX_LIMIT, Receipt, Request};
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::collections::BTreeMap;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Manage {
    operation: String,
    id: String,
    title: String,
    kind: String,
    url: String,
    revision: i64,
    endpoint: String,
    path: String,
    key_path: String,
    columns: BTreeMap<String, String>,
}

/// A `vault_request`: a POST/PUT destination plus the fields it needs.
#[derive(Default, Deserialize)]
#[serde(default)]
struct RequestInput {
    id: String,
    url: String,
    method: String,
    auth: String,
    fields: BTreeMap<String, String>,
    values: BTreeMap<String, String>,
    form: bool,
}

/// A `vault_write`: one field handed to a file for a tool that needs the value.
#[derive(Default, Deserialize)]
#[serde(default)]
struct WriteInput {
    id: String,
    field: String,
    path: String,
}

/// A `vault_fill`: which visible fields to fill, and on which page.
#[derive(Default, Deserialize)]
#[serde(default)]
struct FillInput {
    id: String,
    target: String,
    bindings: Vec<Binding>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Binding {
    field: String,
    selector: String,
}

pub(super) fn execute(tools: &mut Tools<'_>, action: &str, args: &RawValue) -> Result<String> {
    scoped(tools.run)?;
    if action == "reveal" {
        // A saved value can never be read back into the model.
        return Err("saved values cannot be viewed or revealed".into());
    }
    match action {
        "list" => result(&with(tools, |vault| vault.list())?),
        "manage" => manage(tools, serde_json::from_str(args.get())?),
        "import" => import(tools, serde_json::from_str(args.get())?),
        "request" => request(tools, serde_json::from_str(args.get())?),
        "write" => write(tools, serde_json::from_str(args.get())?),
        "fill" => fill(tools, serde_json::from_str(args.get())?),
        "passkey" => passkey(tools, serde_json::from_str(args.get())?),
        _ => Err("unsupported vault action".into()),
    }
}

/// Runs one vault operation off the async reactor, since key derivation is slow.
fn with<T>(tools: &Tools<'_>, run: impl FnOnce(&mut polymux_vault::Store) -> T) -> T {
    let (_, _, vault) = tools
        .access
        .parts()
        .expect("vault tools need a vault store");
    tokio::task::block_in_place(|| run(&mut vault.lock().unwrap()))
}

fn failed(error: Error) -> Box<dyn std::error::Error + Send + Sync> {
    match error {
        Error::Unavailable => "vault unavailable; check the server’s secure key storage".into(),
        _ => error.to_string().into(),
    }
}

fn manage(tools: &mut Tools<'_>, input: Manage) -> Result<String> {
    match input.operation.as_str() {
        "browser" => {
            with(tools, |vault| vault.set_browser(&input.endpoint))
                .map_err(|_| "use a loopback Chromium debugging address with a port".to_owned())?;
            result(&json!({"configured": true}))
        }
        "delete" => {
            if input.revision < 1 {
                return Err("use the current revision from vault_list".into());
            }
            with(tools, |vault| vault.delete(&input.id, input.revision)).map_err(failed)?;
            result(&json!({"deleted": true}))
        }
        "add" => {
            let kind = if input.kind.is_empty() {
                "login"
            } else {
                &input.kind
            };
            if !VALID_KINDS.contains(&kind)
                || input.title.trim().is_empty()
                || input.title.len() > 256
            {
                return Err("provide an entry type and a short title".into());
            }
            if !input.url.is_empty() {
                polymux_vault::origin(&input.url).map_err(failed)?;
            }
            post(
                tools,
                "edit",
                &card_id(&tools.run.id, "add"),
                &input.title,
                kind,
                &input.url,
            )
        }
        "edit" => {
            let item = with(tools, |vault| vault.get(&input.id))
                .map_err(|_| "vault entry unavailable".to_owned())?;
            post(tools, "edit", &item.id, &item.title, &item.kind, "")
        }
        _ => Err("choose add, edit, delete, or browser".into()),
    }
}

fn post(
    tools: &mut Tools<'_>,
    action: &str,
    item_id: &str,
    title: &str,
    kind: &str,
    url: &str,
) -> Result<String> {
    let owner = tools.run.agent_id.clone();
    let card = VaultCard {
        action: action.to_owned(),
        item_id: item_id.to_owned(),
        title: title.to_owned(),
        kind: kind.to_owned(),
        url: url.to_owned(),
        path: None,
        key_path: None,
        status: "pending".to_owned(),
    };
    let created_at = tools.store().timestamp()?;
    let message = polymux_store::Message {
        id: format!("vault:{}:{}", tools.run.id, item_id),
        thread_id: tools.run.conversation_id.clone(),
        role: "assistant".to_owned(),
        status: "done".to_owned(),
        created_at,
        agent_id: Some(owner),
        run_id: Some(tools.run.id.clone()),
        parts: Some(vec![Part {
            kind: "vault".to_owned(),
            vault: Some(card),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let card = tools.store().post_message(message)?;
    result(&json!({
        "message_id": card.id,
        "status": card
            .parts
            .as_ref()
            .and_then(|parts| parts.first())
            .and_then(|part| part.vault.as_ref())
            .map_or("pending", |card| card.status.as_str()),
        "action": action,
        "item_id": item_id,
    }))
}

fn import(tools: &mut Tools<'_>, input: Manage) -> Result<String> {
    if input.path.len() > 4096 || input.key_path.len() > 4096 {
        return Err("import paths are too long".into());
    }
    if !input.key_path.is_empty() && input.path.is_empty() {
        return Err("keyPath is only used with an encrypted KDBX path".into());
    }
    if input.path.is_empty() {
        // A private file picker belongs to the app, so there is nothing to import here.
        return Err("import requires a regular file path on the server".into());
    }
    let data = read_regular(&input.path, KDBX_LIMIT as u64)?;
    if polymux_vault::is_kdbx(&data) {
        // An encrypted KDBX needs its password only in the private card.
        return post(
            tools,
            "import",
            &card_id(&tools.run.id, "import"),
            "Unlock KDBX import",
            "",
            "",
        );
    }
    if !input.key_path.is_empty() {
        return Err("keyPath is only used with an encrypted KDBX path".into());
    }
    let items = tokio::task::block_in_place(|| polymux_vault::parse_import(&data))
        .map_err(|error| error.message())?;
    let imported: Imported = with(tools, |vault| vault.import(items, || Ok(())))
        .map_err(|_| "vault import was not saved".to_owned())?;
    result(&imported)
}

fn request(tools: &mut Tools<'_>, input: RequestInput) -> Result<String> {
    let request = Request {
        id: input.id,
        url: input.url,
        method: input.method,
        auth: input.auth,
        fields: input.fields,
        values: input.values,
        form: input.form,
    };
    let receipt: Receipt = tokio::task::block_in_place(|| {
        let (_, _, vault) = tools
            .access
            .parts()
            .expect("vault tools need a vault store");
        let mut vault = vault.lock().unwrap();
        tokio::runtime::Handle::current().block_on(vault.request(request))
    })
    .map_err(|_| "vault request failed; check the destination before retrying".to_owned())?;
    let mut output = result(&receipt)?;
    if !(200..300).contains(&receipt.status) {
        return Err(output.into());
    }
    Ok(output)
}

fn write(tools: &mut Tools<'_>, input: WriteInput) -> Result<String> {
    let value = with(tools, |vault| vault.field(&input.id, &input.field))
        .map_err(|error| error.to_string())?;
    write_file(&input.path, &value)?;
    result(&json!({"path": input.path, "written": true}))
}

fn fill(tools: &mut Tools<'_>, input: FillInput) -> Result<String> {
    // No Chromium page is attached to this server, so filling is refused exactly
    // as Go's Fill does when its browser endpoint is empty.
    let _ = (tools, input);
    Err("configure Chromium using vault_manage operation=browser".into())
}

fn passkey(tools: &mut Tools<'_>, input: Manage) -> Result<String> {
    // No Chromium page is attached, so the passkey ceremony is refused.
    let _ = (tools, input);
    Err("configure Chromium using vault_manage operation=browser".into())
}

/// Go's `readRegular`: only a regular file of bounded size, never a pipe.
fn read_regular(path: &str, limit: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "import requires a regular file up to 32 MiB".to_owned())?;
    let mut data = Vec::new();
    let regular = file
        .metadata()
        .is_ok_and(|info| info.is_file() && info.len() <= limit);
    if !regular || file.take(limit + 1).read_to_end(&mut data).is_err() || data.len() as u64 > limit
    {
        return Err("import requires a regular file up to 32 MiB".into());
    }
    Ok(data)
}

fn card_id(run: &str, action: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, format!("{run}:{action}").as_bytes());
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

const VALID_KINDS: [&str; 8] = [
    "login", "api", "card", "totp", "note", "recovery", "wifi", "passkey",
];
