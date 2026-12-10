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

/// A `vault_passkey`: start a ceremony for an entry, or poll an earlier one.
#[derive(Default, Deserialize)]
#[serde(default)]
struct PasskeyInput {
    id: String,
    target: String,
    operation: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Binding {
    field: String,
    selector: String,
}

pub(super) async fn execute(
    tools: &mut Tools<'_>,
    call_id: &str,
    action: &str,
    args: &RawValue,
) -> Result<String> {
    scoped(tools.run)?;
    if action == "reveal" {
        // A saved value can never be read back into the model.
        return Err("saved values cannot be viewed or revealed".into());
    }
    match action {
        "list" => {
            let _: Empty = serde_json::from_str(args.get())?;
            result(&with(tools, |vault| vault.list())?)
        }
        "manage" => manage(tools, call_id, serde_json::from_str(args.get())?),
        "import" => import(tools, call_id, serde_json::from_str(args.get())?),
        "request" => request(tools, serde_json::from_str(args.get())?),
        "write" => write(tools, serde_json::from_str(args.get())?),
        "fill" => fill(tools, serde_json::from_str(args.get())?).await,
        "passkey" => passkey(tools, serde_json::from_str(args.get())?).await,
        _ => Err("unsupported vault action".into()),
    }
}

/// A call that takes no arguments.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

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

fn manage(tools: &mut Tools<'_>, call_id: &str, input: Manage) -> Result<String> {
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
                call_id,
                VaultCard {
                    action: "edit".to_owned(),
                    item_id: card_id(&tools.run.id, call_id),
                    title: input.title.clone(),
                    kind: kind.to_owned(),
                    url: input.url.clone(),
                    ..Default::default()
                },
            )
        }
        "edit" => {
            let item = with(tools, |vault| vault.get(&input.id))
                .map_err(|_| "vault entry unavailable".to_owned())?;
            post(
                tools,
                call_id,
                VaultCard {
                    action: "edit".to_owned(),
                    item_id: item.id,
                    title: item.title,
                    kind: item.kind,
                    ..Default::default()
                },
            )
        }
        _ => Err("choose add, edit, delete, or browser".into()),
    }
}

/// Go's `postVault`: a private card the user completes in the app.
fn post(tools: &mut Tools<'_>, call_id: &str, mut card: VaultCard) -> Result<String> {
    let owner = tools.run.agent_id.clone();
    card.status = "pending".to_owned();
    let action = card.action.clone();
    let item_id = card.item_id.clone();
    let created_at = tools.store().timestamp()?;
    let message = polymux_store::Message {
        id: format!("vault:{}:{}", tools.run.id, call_id),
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
    tools.posted += 1;
    result(&json!({
        "action": action,
        "item_id": item_id,
        "message_id": card.id,
        "status": card
            .parts
            .as_ref()
            .and_then(|parts| parts.first())
            .and_then(|part| part.vault.as_ref())
            .map_or("pending", |card| card.status.as_str()),
    }))
}

/// Go's `resolveImportPath`: a relative path starts in the bot's workspace.
fn resolve_import_path(cwd: &std::path::Path, raw: &str) -> Result<String> {
    if raw.is_empty() {
        return Err("invalid vault import".into());
    }
    let joined = if std::path::Path::new(raw).is_absolute() {
        std::path::PathBuf::from(raw)
    } else {
        if cwd.as_os_str().is_empty() {
            return Err("provide an absolute import path".into());
        }
        cwd.join(raw)
    };
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::CurDir => {}
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
            std::path::Component::Normal(name) => parts.push(name.to_owned()),
        }
    }
    let mut out = std::path::PathBuf::from("/");
    out.extend(parts);
    Ok(out.to_string_lossy().into_owned())
}

fn import(tools: &mut Tools<'_>, call_id: &str, input: Manage) -> Result<String> {
    if input.path.len() > 4096 || input.key_path.len() > 4096 {
        return Err("import paths are too long".into());
    }
    if !input.key_path.is_empty() && input.path.is_empty() {
        return Err("keyPath is only used with an encrypted KDBX path".into());
    }
    if input.path.is_empty() {
        return post(
            tools,
            call_id,
            VaultCard {
                action: "import".to_owned(),
                title: "Import vault entries".to_owned(),
                ..Default::default()
            },
        );
    }
    let path = resolve_import_path(&tools.cwd, &input.path)?;
    let data = read_regular(&path, KDBX_LIMIT as u64)?;
    if polymux_vault::is_kdbx(&data) {
        // An encrypted KDBX needs its password only in the private card.
        let mut key_path = None;
        if !input.key_path.is_empty() {
            let key = resolve_import_path(&tools.cwd, &input.key_path)
                .map_err(|_| "could not open the key file".to_owned())?;
            read_regular(&key, polymux_vault::KEY_FILE_LIMIT as u64)
                .map_err(|_| "could not open the key file".to_owned())?;
            key_path = Some(key);
        }
        return post(
            tools,
            call_id,
            VaultCard {
                action: "import".to_owned(),
                title: "Unlock KDBX import".to_owned(),
                path: Some(path),
                key_path,
                ..Default::default()
            },
        );
    }
    if !input.key_path.is_empty() {
        return Err("keyPath is only used with an encrypted KDBX path".into());
    }
    let items =
        tokio::task::block_in_place(|| polymux_vault::parse_import_columns(&data, &input.columns))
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
    .map_err(|error| match error {
        Error::Io => "vault request failed; check the destination before retrying".to_owned(),
        other => other.to_string(),
    })?;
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

async fn fill(tools: &mut Tools<'_>, input: FillInput) -> Result<String> {
    let bindings = input
        .bindings
        .into_iter()
        .map(|binding| polymux_vault::Binding {
            field: binding.field,
            selector: binding.selector,
        })
        .collect();
    let plan = with(tools, |vault| vault.fill_plan(&input.id, bindings)).map_err(failed)?;
    let (_, _, vault) = tools
        .access
        .parts()
        .expect("vault tools need a vault store");
    let filled = polymux_vault::fill(&plan, &input.target, |origin, fields| {
        tokio::task::block_in_place(|| vault.lock().unwrap().values(&plan.id, origin, fields))
            .map_err(|error| match error {
                polymux_vault::ValuesError::Dedicated => Error::Invalid,
                polymux_vault::ValuesError::Store(error) => error,
            })
    })
    .await
    .map_err(failed)?;
    result(&json!({"filled": filled}))
}

/// Go's `vaultOperation`: the state of one passkey operation its caller started.
fn operation(tools: &Tools<'_>, id: &str) -> Result<String> {
    let jobs = tools.access.jobs().map.lock().unwrap();
    let Some(job) = jobs
        .get(id)
        .filter(|job| job.owner == tools.run.agent_id && std::time::Instant::now() <= job.expires)
    else {
        return Err("vault operation is unavailable".into());
    };
    // Passkey errors are fixed text, never key material.
    if let Some(failure) = &job.failure {
        return Err(failure.clone().into());
    }
    result(&json!({"operation": id, "status": job.state}))
}

/// Go's `startPasskey`: loads a software passkey into Chromium and returns once
/// it is ready, leaving a job that finishes when the page uses it or time runs out.
async fn passkey(tools: &mut Tools<'_>, input: PasskeyInput) -> Result<String> {
    if !input.operation.is_empty() {
        return operation(tools, &input.operation);
    }
    let owner = tools.run.agent_id.clone();
    let id = {
        let mut jobs = tools.access.jobs().map.lock().unwrap();
        let now = std::time::Instant::now();
        jobs.retain(|_, job| now <= job.expires);
        if jobs
            .values()
            .any(|job| job.item == input.id && matches!(job.state.as_str(), "starting" | "ready"))
        {
            return Err("a passkey operation is already active for this entry".into());
        }
        if jobs.len() >= 32 {
            return Err("too many recent passkey operations".into());
        }
        let mut bytes = [0u8; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .map_err(|_| "could not create an operation")?;
        let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        jobs.insert(
            id.clone(),
            super::Job {
                owner,
                item: input.id.clone(),
                state: "starting".to_owned(),
                failure: None,
                expires: now + std::time::Duration::from_secs(300),
            },
        );
        id
    };
    let (_, _, vault) = tools
        .access
        .parts()
        .expect("vault tools need a vault store");
    let vault = vault.clone();
    let jobs = tools.access.jobs_arc();
    let host = tools.access.host.clone();
    // Counted as active work before the task starts, as Go's `admission.fork` is.
    let fork = host.clone().map(|host| host.fork());
    let signal = std::sync::Arc::new(tokio::sync::Notify::new());
    let background = {
        let (id, signal, item, target) = (
            id.clone(),
            signal.clone(),
            input.id.clone(),
            input.target.clone(),
        );
        async move {
            let _fork = fork;
            let cancel = host
                .map(|host| host.stopped())
                .unwrap_or_else(|| tokio::sync::watch::channel(false).1);
            let plan = tokio::task::block_in_place(|| vault.lock().unwrap().passkey_plan(&item));
            let outcome = match plan {
                Err(error) => Err(error),
                Ok(plan) => {
                    let ready = || {
                        if let Some(job) = jobs.map.lock().unwrap().get_mut(&id) {
                            job.state = "ready".to_owned();
                        }
                        signal.notify_one();
                    };
                    let saver = vault.clone();
                    polymux_vault::passkey(plan, &target, ready, cancel, |item, count| {
                        saver.lock().unwrap().save_counter(item, count)
                    })
                    .await
                }
            };
            if let Some(job) = jobs.map.lock().unwrap().get_mut(&id) {
                match outcome {
                    Ok(()) => job.state = "completed".to_owned(),
                    Err(error) => {
                        job.state = "failed".to_owned();
                        job.failure = Some(failed(error).to_string());
                    }
                }
            }
            signal.notify_one();
        }
    };
    tokio::spawn(background);
    signal.notified().await;
    operation(tools, &id)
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

fn card_id(run: &str, call: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, format!("{run}:{call}").as_bytes());
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

const VALID_KINDS: [&str; 8] = [
    "login", "api", "card", "totp", "note", "recovery", "wifi", "passkey",
];
