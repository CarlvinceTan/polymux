//! The saved-secret and vault tools a roster turn offers, copied from Go's
//! `credential.go` and `vault_tools.go`. They return references and receipts,
//! never a secret value.
use super::{Result, Run, State, Store};
use polymux_store::{CredentialStore, Message};
use serde_json::value::RawValue;
use std::sync::{Arc, Mutex};

pub(super) const REQUEST_SECRET: &str = "request_secret";
pub(super) const LIST_SECRETS: &str = "list_secrets";
pub(super) const FORGET_SECRET: &str = "forget_secret";
pub(super) const WRITE_SECRET: &str = "write_secret";
pub(super) const HTTP_REQUEST: &str = "http_request";
pub(super) const VAULT_LIST: &str = "vault_list";
pub(super) const VAULT_MANAGE: &str = "vault_manage";
pub(super) const VAULT_IMPORT: &str = "vault_import";
pub(super) const VAULT_REVEAL: &str = "vault_reveal";
pub(super) const VAULT_REQUEST: &str = "vault_request";
pub(super) const VAULT_WRITE: &str = "vault_write";
pub(super) const VAULT_FILL: &str = "vault_fill";
pub(super) const VAULT_PASSKEY: &str = "vault_passkey";

/// The saved-secret tools Go defers behind `tool_search`.
pub(super) const DEFERRED_SECRETS: [&str; 3] = [LIST_SECRETS, FORGET_SECRET, WRITE_SECRET];

/// The vault tools, in the order Go builds them.
pub(super) const VAULT_TOOLS: [&str; 8] = [
    VAULT_LIST,
    VAULT_MANAGE,
    VAULT_IMPORT,
    VAULT_REVEAL,
    VAULT_REQUEST,
    VAULT_WRITE,
    VAULT_FILL,
    VAULT_PASSKEY,
];

/// The secret and vault tools this slice declares. Go defers its vault tools
/// and the non-request secret tools behind `tool_search`, which this slice does
/// not port, so Rust offers them directly (a documented divergence).
pub(crate) const HANDLED: [&str; 13] = [
    REQUEST_SECRET,
    LIST_SECRETS,
    FORGET_SECRET,
    WRITE_SECRET,
    HTTP_REQUEST,
    VAULT_LIST,
    VAULT_MANAGE,
    VAULT_IMPORT,
    VAULT_REVEAL,
    VAULT_REQUEST,
    VAULT_WRITE,
    VAULT_FILL,
    VAULT_PASSKEY,
];

/// Whether a tool of this name exists.
pub(crate) fn handles(name: &str) -> bool {
    HANDLED.contains(&name)
}

/// What the server lends a long-running tool: a way to count the work as active
/// and to learn that the server is stopping. Go's `admission.fork` and `s.ctx`.
pub(crate) trait Host: Send + Sync {
    /// Counts one background job as active work until the guard drops.
    fn fork(self: Arc<Self>) -> Box<dyn Send>;
    /// Becomes true once the server is stopping.
    fn stopped(&self) -> tokio::sync::watch::Receiver<bool>;
}

/// Go's `vaultJob`: one passkey ceremony running in the background.
pub(super) struct Job {
    pub(super) owner: String,
    pub(super) item: String,
    pub(super) state: String,
    pub(super) failure: Option<String>,
    pub(super) expires: std::time::Instant,
}

/// Go's `Server.vaultJobs`, plus the deferred tools each bot's `tool_search` has
/// loaded: Go keeps a loaded tool active for that bot's later turns.
#[derive(Default)]
pub(crate) struct Jobs {
    pub(super) map: Mutex<std::collections::HashMap<String, Job>>,
    loaded: Mutex<std::collections::HashMap<String, Vec<String>>>,
}

impl Jobs {
    pub(super) fn loaded(&self, agent: &str) -> Vec<String> {
        self.loaded
            .lock()
            .unwrap()
            .get(agent)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn set_loaded(&self, agent: &str, names: Vec<String>) {
        self.loaded.lock().unwrap().insert(agent.to_owned(), names);
    }
}

/// A turn's handle on the server's encrypted secret and KeePass vault stores.
#[derive(Clone, Default)]
pub(crate) struct Access {
    state: Option<State>,
    secrets: Option<Arc<Mutex<CredentialStore>>>,
    vault: Option<Arc<Mutex<polymux_vault::Store>>>,
    jobs: Arc<Jobs>,
    host: Option<Arc<dyn Host>>,
}

impl Access {
    pub(crate) fn new(
        state: State,
        secrets: Arc<Mutex<CredentialStore>>,
        vault: Arc<Mutex<polymux_vault::Store>>,
    ) -> Self {
        Self {
            state: Some(state),
            secrets: Some(secrets),
            vault: Some(vault),
            jobs: Arc::default(),
            host: None,
        }
    }

    /// Shares one set of jobs and loaded tools across every bot's turns.
    pub(crate) fn with_jobs(mut self, jobs: Arc<Jobs>) -> Self {
        self.jobs = jobs;
        self
    }

    pub(super) fn jobs(&self) -> &Jobs {
        &self.jobs
    }

    pub(super) fn jobs_arc(&self) -> Arc<Jobs> {
        self.jobs.clone()
    }

    /// Lends the server's admission count and stop signal to background jobs.
    pub(crate) fn with_host(mut self, host: Arc<dyn Host>) -> Self {
        self.host = Some(host);
        self
    }

    pub(super) fn parts(
        &self,
    ) -> Option<(
        &State,
        &Arc<Mutex<CredentialStore>>,
        &Arc<Mutex<polymux_vault::Store>>,
    )> {
        match (&self.state, &self.secrets, &self.vault) {
            (Some(state), Some(secrets), Some(vault)) => Some((state, secrets, vault)),
            _ => None,
        }
    }
}

/// One turn's secret and vault tool calls.
pub(super) struct Tools<'a> {
    pub(super) state: State,
    pub(super) run: &'a Run,
    pub(super) access: &'a Access,
    /// The bot's workspace, where a relative import path starts.
    pub(super) cwd: std::path::PathBuf,
    /// Cards this call posted into the chat, as Go's `state.posts`.
    pub(super) posted: usize,
}

impl Tools<'_> {
    /// Runs one secret or vault tool, answering Go's JSON or its error text.
    pub(super) async fn execute(
        &mut self,
        call_id: &str,
        name: &str,
        args: &RawValue,
    ) -> Result<String> {
        match name {
            REQUEST_SECRET => credential::execute(self, call_id, "request", args),
            LIST_SECRETS => credential::execute(self, call_id, "list", args),
            FORGET_SECRET => credential::execute(self, call_id, "forget", args),
            WRITE_SECRET => credential::execute(self, call_id, "write", args),
            HTTP_REQUEST => http::execute(self, args).await,
            VAULT_LIST => vault::execute(self, call_id, "list", args).await,
            VAULT_MANAGE => vault::execute(self, call_id, "manage", args).await,
            VAULT_IMPORT => vault::execute(self, call_id, "import", args).await,
            VAULT_REVEAL => vault::execute(self, call_id, "reveal", args).await,
            VAULT_REQUEST => vault::execute(self, call_id, "request", args).await,
            VAULT_WRITE => vault::execute(self, call_id, "write", args).await,
            VAULT_FILL => vault::execute(self, call_id, "fill", args).await,
            VAULT_PASSKEY => vault::execute(self, call_id, "passkey", args).await,
            _ => Err("unsupported secret or vault tool".into()),
        }
    }
}

pub(super) mod chat;
mod credential;
pub(super) mod device;
mod directory;
mod http;
mod image;
pub(crate) mod output;
/// How a filled value is escaped for where it lands; the shell proxy shares it.
pub(crate) use http::Escape;
/// Fills secret and vault references; the shell proxy uses the same filler.
pub(crate) use http::Filler;
pub(crate) mod schema;
#[cfg(test)]
mod tests;
mod vault;
pub(crate) mod workspace;

pub(crate) use chat::schemas as chat_schemas;
pub(crate) use schema::schemas;

impl Tools<'_> {
    /// The store for one operation, held only while it runs.
    pub(super) fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.state.lock().unwrap()
    }
}

/// Go's `scopedTurn`: a tool that touches private context needs a working turn.
pub(crate) fn scoped(run: &Run) -> Result<()> {
    if run.trigger == "created" {
        return Err("private context is unavailable in this turn".into());
    }
    Ok(())
}

/// Go's `toolResult`: a JSON-encoded result, or the error text.
pub(crate) fn result<T: serde::Serialize>(value: &T) -> Result<String> {
    polymux_settings::to_json(value).ok_or_else(|| "could not encode tool result".into())
}

/// Go's `credentialOrigin`: an HTTPS origin, or HTTP on a loopback host, with
/// no credentials or query.
pub(crate) fn credential_origin(raw: &str) -> Result<String> {
    let err = || "provide an HTTPS origin without credentials or query".to_owned();
    let url = url::Url::parse(raw).map_err(|_| err())?;
    let host = url.host_str().ok_or_else(err)?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query().is_some()
    {
        return Err(err().into());
    }
    let local = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback());
    if url.scheme() != "https" && !(url.scheme() == "http" && local) {
        return Err("credentials require HTTPS; local test services may use HTTP".into());
    }
    let authority = url
        .port()
        .map_or_else(|| host.to_owned(), |port| format!("{host}:{port}"));
    Ok(format!("{}://{}", url.scheme(), authority.to_lowercase()))
}

/// Go's `validHeader`: token characters, and never Host or Content-Length.
pub(crate) fn valid_header(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !name.eq_ignore_ascii_case("Host")
        && !name.eq_ignore_ascii_case("Content-Length")
}

/// Go's `writeFile`: an owner-only file at an absolute path, staged before the
/// rename so the value is never briefly readable, refusing a symlink.
pub(crate) fn write_file(path: &str, value: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if !std::path::Path::new(path).is_absolute() || path.len() > 4096 || path.contains('\0') {
        return Err("use an absolute path".into());
    }
    if std::fs::symlink_metadata(path).is_ok_and(|info| info.file_type().is_symlink()) {
        return Err("refusing to write through a symlink".into());
    }
    let file = std::path::Path::new(path);
    let dir = file.parent().ok_or("use an absolute path")?;
    if !std::fs::metadata(dir).is_ok_and(|info| info.is_dir()) {
        return Err("the folder does not exist; create it first".into());
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let staged = dir.join(format!(".polymux-secret-{nanos}"));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)
        .and_then(|mut out| {
            use std::io::Write;
            out.write_all(value.as_bytes())
        });
    if written.is_err() {
        let _ = std::fs::remove_file(&staged);
        return Err("could not write the file".into());
    }
    if std::fs::rename(&staged, file).is_err() {
        let _ = std::fs::remove_file(&staged);
        return Err("could not write the file".into());
    }
    Ok(())
}
