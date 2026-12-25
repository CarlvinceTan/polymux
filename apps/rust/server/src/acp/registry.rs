//! Go's `registry.go`: the ACP registry of launchable agents, the copy kept on
//! disk, and which of them this machine already has.
use super::install;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// The registry every ACP client can read: how to start each agent.
pub(crate) const REGISTRY_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

/// How long a fetched registry is used before it is refreshed.
const REGISTRY_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a scan for installed agents is reused.
const SCAN_AGE: Duration = Duration::from_secs(5 * 60);

/// One registry entry.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Agent {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub distribution: Distribution,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Distribution {
    pub npx: Option<PackageRun>,
    pub uvx: Option<PackageRun>,
    pub binary: HashMap<String, Binary>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct PackageRun {
    pub package: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Binary {
    pub archive: String,
    pub cmd: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub sha256: String,
}

/// How to start an agent process.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Launch {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<String>,
}

/// Finds external agents: those in the registry, and which of them this machine
/// already has.
#[derive(Clone)]
pub(crate) struct Registry(Arc<Shared>);

struct Shared {
    dir: PathBuf,
    url: String,
    look: Box<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    agents: Vec<Agent>,
    fetched: Option<SystemTime>,
    loaded: bool,
    refreshing: bool,
    found: Option<Vec<Agent>>,
    scanned: Option<Instant>,
}

impl Registry {
    /// Reads the registry from `url` and keeps it, and downloaded agents, in
    /// `dir`. An empty url stays offline.
    pub(crate) fn new(dir: PathBuf, url: &str) -> Self {
        Self(Arc::new(Shared {
            dir,
            url: url.to_owned(),
            look: Box::new(look),
            state: Mutex::new(State::default()),
        }))
    }

    /// The directory the registry and downloaded agents live in.
    #[allow(dead_code)]
    pub(crate) fn dir(&self) -> &Path {
        &self.0.dir
    }

    /// The registry, read from the cached copy. A copy over a day old refreshes
    /// in the background.
    pub(crate) fn agents(&self) -> Vec<Agent> {
        let mut state = self.0.state.lock().unwrap();
        self.load_cache(&mut state);
        if !self.0.url.is_empty() && self.stale(&state) && !state.refreshing {
            state.refreshing = true;
            self.refresh_in_background(&mut state);
        }
        state.agents.clone()
    }

    /// The registry agents installed on this machine, found by their commands on
    /// PATH.
    pub(crate) fn detected(&self) -> Vec<Agent> {
        let agents = self.agents();
        let mut state = self.0.state.lock().unwrap();
        if let Some(found) = &state.found
            && state.scanned.is_some_and(|at| at.elapsed() < SCAN_AGE)
        {
            return found.clone();
        }
        let found: Vec<Agent> = agents
            .into_iter()
            .filter(|agent| {
                agent
                    .names()
                    .iter()
                    .any(|name| (self.0.look)(name).is_some())
            })
            .collect();
        state.found = Some(found.clone());
        state.scanned = Some(Instant::now());
        found
    }

    /// Finds a registry agent, fetching the registry first when there is no copy
    /// yet.
    pub(crate) async fn find(&self, id: &str) -> Option<Agent> {
        let mut agents = self.agents();
        if agents.is_empty() && !self.0.url.is_empty() && self.refresh().await.is_ok() {
            agents = self.agents();
        }
        agents.into_iter().find(|agent| agent.id == id)
    }

    /// Resolves how to start a registry agent: its installed command, then npx
    /// or uvx, then a verified download.
    pub(crate) async fn launch(&self, id: &str) -> Result<Launch, String> {
        let agent = self
            .find(id)
            .await
            .ok_or_else(|| format!("acp: {id:?} is not in the ACP registry"))?;
        let binary = agent.distribution.binary.get(&platform()).cloned();
        if let Some(binary) = &binary
            && let Some(path) = (self.0.look)(base_name(&binary.cmd))
        {
            return Ok(Launch {
                command: path.to_string_lossy().into_owned(),
                args: binary.args.clone(),
                env: environ(&binary.env),
            });
        }
        if let Some(package) = &agent.distribution.npx
            && let Some(path) = (self.0.look)("npx")
        {
            let mut args = vec!["--yes".to_owned(), package.package.clone()];
            args.extend(package.args.iter().cloned());
            return Ok(Launch {
                command: path.to_string_lossy().into_owned(),
                args,
                env: environ(&package.env),
            });
        }
        if let Some(package) = &agent.distribution.uvx
            && let Some(path) = (self.0.look)("uvx")
        {
            let mut args = vec![package.package.clone()];
            args.extend(package.args.iter().cloned());
            return Ok(Launch {
                command: path.to_string_lossy().into_owned(),
                args,
                env: environ(&package.env),
            });
        }
        if let Some(binary) = &binary {
            let path = install::install(&self.0.dir, &agent, binary).await?;
            return Ok(Launch {
                command: path.to_string_lossy().into_owned(),
                args: binary.args.clone(),
                env: environ(&binary.env),
            });
        }
        Err(format!(
            "acp: {} needs npx or uvx on the server",
            agent.name
        ))
    }

    fn stale(&self, state: &State) -> bool {
        state
            .fetched
            .map(|at| {
                SystemTime::now()
                    .duration_since(at)
                    .map_or(true, |age| age > REGISTRY_AGE)
            })
            .unwrap_or(true)
    }

    /// Reads the saved registry once.
    fn load_cache(&self, state: &mut State) {
        if state.loaded {
            return;
        }
        state.loaded = true;
        let path = self.0.dir.join("registry.json");
        let Ok(data) = fs::read(&path) else {
            return;
        };
        let Ok(agents) = parse(&data) else {
            return;
        };
        let Ok(modified) = fs::metadata(&path).and_then(|meta| meta.modified()) else {
            return;
        };
        state.agents = agents;
        state.fetched = Some(modified);
    }

    /// Refreshes the cached copy without holding the caller up.
    fn refresh_in_background(&self, state: &mut State) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            // No async runtime to fetch on; try again on the next call.
            state.refreshing = false;
            return;
        };
        let registry = self.clone();
        handle.spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(60), registry.refresh()).await;
        });
    }

    /// Downloads the registry and saves it. A failed fetch keeps the cached copy.
    async fn refresh(&self) -> Result<(), String> {
        let result = self.fetch().await;
        self.0.state.lock().unwrap().refreshing = false;
        let (agents, fetched) = result?;
        let mut state = self.0.state.lock().unwrap();
        state.agents = agents;
        state.fetched = Some(fetched);
        state.loaded = true;
        state.found = None;
        Ok(())
    }

    async fn fetch(&self) -> Result<(Vec<Agent>, SystemTime), String> {
        let mut response = super::http_get(&self.0.url).await?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|err| err.to_string())? {
            if body.len() + chunk.len() > 8 << 20 {
                return Err("acp: registry is too large".to_owned());
            }
            body.extend_from_slice(&chunk);
        }
        let agents = parse(&body)?;
        let dir = &self.0.dir;
        fs::create_dir_all(dir).map_err(|err| err.to_string())?;
        // A half-written registry must not replace a good one.
        let temp = dir.join(format!("registry-{}.json", std::process::id()));
        fs::write(&temp, &body).map_err(|err| err.to_string())?;
        fs::rename(&temp, dir.join("registry.json")).map_err(|err| err.to_string())?;
        let fetched = fs::metadata(dir.join("registry.json"))
            .and_then(|meta| meta.modified())
            .unwrap_or_else(|_| SystemTime::now());
        Ok((agents, fetched))
    }
}

fn parse(data: &[u8]) -> Result<Vec<Agent>, String> {
    #[derive(Deserialize)]
    struct File {
        #[serde(default)]
        agents: Vec<Agent>,
    }
    let file: File = serde_json::from_slice(data).map_err(|err| err.to_string())?;
    if file.agents.is_empty() {
        return Err("acp: registry lists no agents".to_owned());
    }
    Ok(file.agents)
}

/// Package names too common to mean the agent is installed.
const GENERIC_NAMES: [&str; 3] = ["agent", "cli", "code"];

impl Agent {
    /// The commands that show an agent is installed: its ID without `-acp`, its
    /// binary, and its package.
    fn names(&self) -> Vec<String> {
        let mut names = vec![self.id.trim_end_matches("-acp").to_owned()];
        if let Some(binary) = self.distribution.binary.get(&platform()) {
            names.push(base_name(&binary.cmd).to_owned());
        }
        for package in [&self.distribution.npx, &self.distribution.uvx]
            .into_iter()
            .flatten()
        {
            names.push(package_name(&package.package));
        }
        let mut kept: Vec<String> = Vec::new();
        for name in names {
            if name.is_empty() || GENERIC_NAMES.contains(&name.as_str()) {
                continue;
            }
            if !kept.contains(&name) {
                kept.push(name);
            }
        }
        kept
    }
}

/// Drops a package's scope and version: `@scope/name@1.0` and `name==1.0` become
/// `name`.
fn package_name(spec: &str) -> String {
    let spec = &spec[spec.rfind('/').map_or(0, |at| at + 1)..];
    match spec.find(['@', '=']) {
        Some(at) if at > 0 => spec[..at].to_owned(),
        _ => spec.to_owned(),
    }
}

/// This machine in the registry's terms, such as darwin-aarch64.
fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    format!("{os}-{}", std::env::consts::ARCH)
}

fn base_name(command: &str) -> &str {
    command.rsplit_once('/').map_or(command, |(_, name)| name)
}

fn environ(env: &HashMap<String, String>) -> Vec<String> {
    let mut keys: Vec<&String> = env.keys().collect();
    keys.sort();
    keys.into_iter()
        .map(|key| format!("{key}={}", env[key]))
        .collect()
}

/// Go's `exec.LookPath`: the first executable named on PATH.
pub(crate) fn look(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        return executable(Path::new(name)).then(|| PathBuf::from(name));
    }
    let path = std::env::var_os("PATH")?;
    // Windows looks for the name with each PATHEXT extension, as Go's LookPath does.
    #[cfg(windows)]
    let names: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
        .split(';')
        .filter(|ext| !ext.is_empty())
        .map(|ext| format!("{name}{}", ext.to_ascii_lowercase()))
        .collect();
    #[cfg(unix)]
    let names = [name.to_owned()];
    std::env::split_paths(&path)
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| executable(candidate))
}

fn executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && crate::sys::executable(&meta, 0o111))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    /// Serves `body` as the registry, or as an agent archive, for one test.
    async fn serve(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut head = [0u8; 2048];
                    let _ = socket.read(&mut head).await;
                    let header =
                        format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        format!("http://{address}")
    }

    /// A throwaway registry directory, removed when the test ends.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Resolves commands from `installed`, as PATH would on a machine that has
    /// them, and reads one copy of the registry from `url`.
    async fn registry(url: &str, installed: &[&str]) -> (Registry, Scratch) {
        static NEXT: AtomicI64 = AtomicI64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "polymux-acp-registry-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let installed: Vec<String> = installed.iter().map(|name| name.to_string()).collect();
        let registry = Registry(Arc::new(Shared {
            dir: dir.clone(),
            url: url.to_owned(),
            look: Box::new(move |name: &str| {
                installed
                    .iter()
                    .any(|installed| installed == name)
                    .then(|| PathBuf::from("/usr/local/bin").join(name))
            }),
            state: Mutex::new(State::default()),
        }));
        registry.refresh().await.expect("refresh");
        (registry, Scratch(dir))
    }

    fn npx_agent(id: &str, package: &str) -> serde_json::Value {
        json!({"id": id, "name": id, "version": "1", "description": "",
            "distribution": {"npx": {"package": package, "args": ["--acp"], "env": {"NO_UPDATE": "1"}}}})
    }

    fn binary_agent(id: &str, binary: serde_json::Value) -> serde_json::Value {
        let mut distribution = serde_json::Map::new();
        distribution.insert(platform(), binary);
        json!({"id": id, "name": id, "version": "1", "description": "",
            "distribution": {"binary": distribution}})
    }

    #[tokio::test]
    async fn detected_finds_installed_commands() {
        let body = json!({"version": "1", "agents": [
            npx_agent("claude-acp", "@agentclientprotocol/claude-agent-acp@1.0.0"),
            binary_agent("goose", json!({"archive": "https://example.invalid/g.tar.gz", "cmd": "./goose"})),
            npx_agent("minimax-code", "@minimax-ai/code@0.2.7"),
            npx_agent("gemini", "@google/gemini-cli@1.0.0"),
        ]})
        .to_string();
        let url = serve(body.into_bytes()).await;
        let (catalog, _dir) = registry(&url, &["claude", "goose", "code"]).await;
        let ids: Vec<String> = catalog
            .detected()
            .into_iter()
            .map(|agent| agent.id)
            .collect();
        // A generic package name such as code doesn't mean minimax-code is installed.
        assert_eq!(ids, ["claude-acp", "goose"]);
    }

    #[tokio::test]
    async fn launch_prefers_an_installed_binary() {
        let mut agent = binary_agent(
            "kilo",
            json!({"archive": "https://example.invalid/k.tar.gz", "cmd": "./kilo", "args": ["acp"]}),
        );
        agent["distribution"]["npx"] = json!({"package": "@kilocode/cli@7", "args": ["acp"]});
        let url = serve(
            json!({"version": "1", "agents": [agent]})
                .to_string()
                .into_bytes(),
        )
        .await;

        let (installed_both, _dir) = registry(&url, &["kilo", "npx"]).await;
        let launch = installed_both.launch("kilo").await.expect("binary launch");
        let kilo = PathBuf::from("/usr/local/bin").join("kilo");
        assert_eq!(launch.command, kilo.to_string_lossy());
        assert_eq!(launch.args, ["acp"]);

        let (installed_npx, _dir) = registry(&url, &["npx"]).await;
        let launch = installed_npx.launch("kilo").await.expect("npx launch");
        let npx = PathBuf::from("/usr/local/bin").join("npx");
        assert_eq!(launch.command, npx.to_string_lossy());
        assert_eq!(launch.args, ["--yes", "@kilocode/cli@7", "acp"]);
    }

    #[tokio::test]
    async fn launch_passes_registry_env() {
        let body =
            json!({"version": "1", "agents": [npx_agent("auggie", "@augmentcode/auggie@0.37.0")]})
                .to_string();
        let url = serve(body.into_bytes()).await;
        let (catalog, _dir) = registry(&url, &["npx"]).await;
        let launch = catalog.launch("auggie").await.expect("launch");
        assert_eq!(launch.env, ["NO_UPDATE=1"]);

        let (missing, _dir) = registry(&url, &[]).await;
        assert!(missing.launch("auggie").await.is_err());
    }

    /// Packs `files` into a tar.gz, as a registry archive.
    fn tarball(files: &[(&str, &str)]) -> Vec<u8> {
        let mut packed = Vec::new();
        {
            let encoder =
                flate2::write::GzEncoder::new(&mut packed, flate2::Compression::default());
            let mut archive = tar::Builder::new(encoder);
            let mut sorted: Vec<&(&str, &str)> = files.iter().collect();
            sorted.sort_by_key(|(name, _)| *name);
            for (name, body) in sorted {
                let mut header = tar::Header::new_gnu();
                header.set_mode(0o644);
                header.set_size(body.len() as u64);
                archive
                    .append_data(&mut header, name, body.as_bytes())
                    .expect("tar entry");
            }
            archive
                .into_inner()
                .expect("tar trailer")
                .finish()
                .expect("gzip");
        }
        packed
    }

    fn checksum(data: &[u8]) -> String {
        ring::digest::digest(&ring::digest::SHA256, data)
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[tokio::test]
    async fn launch_installs_a_verified_archive() {
        let archive = tarball(&[("bin/agent", "#!/bin/sh\n")]);
        let sum = checksum(&archive);
        let url = serve(archive).await;
        let body = json!({"version": "1", "agents": [binary_agent("packed", json!({
            "archive": format!("{url}/agent.tar.gz"), "cmd": "./bin/agent", "args": ["acp"], "sha256": sum,
        }))]})
        .to_string();
        let registry_url = serve(body.into_bytes()).await;
        let (catalog, dir) = registry(&registry_url, &[]).await;
        let launch = catalog.launch("packed").await.expect("install");
        let command = PathBuf::from(&launch.command);
        assert_eq!(launch.args, ["acp"]);
        assert!(command.is_file());
        assert!(executable(&command));
        assert!(command.starts_with(dir.0.join("agents").join("packed").join("1")));

        let wrong = json!({"version": "1", "agents": [binary_agent("packed", json!({
            "archive": format!("{url}/agent.tar.gz"), "cmd": "./bin/agent", "sha256": "0".repeat(64),
        }))]})
        .to_string();
        let wrong_url = serve(wrong.into_bytes()).await;
        let (mismatched, _dir) = registry(&wrong_url, &[]).await;
        let error = mismatched
            .launch("packed")
            .await
            .expect_err("checksum mismatch launched");
        assert!(error.contains("checksum"), "{error}");

        let unsigned = json!({"version": "1", "agents": [binary_agent("packed", json!({
            "archive": format!("{url}/agent.tar.gz"), "cmd": "./bin/agent",
        }))]})
        .to_string();
        let unsigned_url = serve(unsigned.into_bytes()).await;
        let (unsigned, _dir) = registry(&unsigned_url, &[]).await;
        assert!(unsigned.launch("packed").await.is_err());
    }

    #[tokio::test]
    async fn launch_reports_an_unknown_agent() {
        let url = serve(
            json!({"version": "1", "agents": [npx_agent("auggie", "auggie")]})
                .to_string()
                .into_bytes(),
        )
        .await;
        let (catalog, _dir) = registry(&url, &["npx"]).await;
        let error = catalog.launch("missing").await.expect_err("unknown agent");
        assert!(error.contains("not in the ACP registry"), "{error}");
    }

    /// A stale copy asked for outside a runtime cannot schedule its refresh, and
    /// must neither block nor pin the next attempt.
    #[test]
    fn agents_without_a_runtime_reads_the_cache() {
        let dir =
            std::env::temp_dir().join(format!("polymux-acp-registry-sync-{}", std::process::id()));
        let registry = Registry::new(dir.clone(), "http://127.0.0.1:1/registry.json");
        assert!(registry.agents().is_empty());
        assert!(registry.agents().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn package_names_drop_scope_and_version() {
        assert_eq!(
            package_name("@agentclientprotocol/claude-agent-acp@1.0.0"),
            "claude-agent-acp"
        );
        assert_eq!(package_name("name==1.0"), "name");
        assert_eq!(package_name("@scope/name"), "name");
        assert_eq!(package_name("plain"), "plain");
        assert_eq!(base_name("/a/b/agent"), "agent");
    }
}
