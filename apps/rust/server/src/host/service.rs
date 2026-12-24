//! Production host commands, ported from Go's `internal/host` and
//! `cmd/polymux/host.go`: install the launchd job, remove it, update the app's
//! bundled server, forget moved copies, and delete this Mac's server.

use super::Result;
use crate::serve::BUILD;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time::sleep;

const LABEL: &str = "com.flarehq.polymux.server";
const PASSED: &[&str] = &[
    "POLYMUX_DATA_DIR",
    "POLYMUX_DEFAULT_BOT",
    "POLYMUX_DEV",
    "POLYMUX_HOST_DIR",
    "POLYMUX_HOST_LABEL",
    "POLYMUX_LISTEN",
    "POLYMUX_LOG_DIR",
    "POLYMUX_NO_MDNS",
    "POLYMUX_TUNNEL",
];

/// Go's `supervised`: this server's launchd job will start it again after it exits.
#[cfg(target_os = "macos")]
pub(super) fn supervised() -> bool {
    supervised_with(|name| env::var(name).ok())
}

#[cfg(any(target_os = "macos", test))]
fn supervised_with<F: Fn(&str) -> Option<String>>(lookup: F) -> bool {
    let label = lookup("POLYMUX_HOST_LABEL")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| LABEL.to_owned());
    lookup("XPC_SERVICE_NAME").as_deref() == Some(label.as_str())
}

pub(super) async fn run(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    const USAGE: &str = "usage: polymux host install|remove|update|forget|delete";
    let action = args.next().ok_or(USAGE)?;
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let service = Service::open()?;
    let binary = self_path()?;
    match action.to_str() {
        Some("install") => {
            let data = crate::cli::data_dir()?;
            let retired = crate::serve::retirement(&data)?;
            if retired.try_exists()? {
                service.stop()?;
                if data.try_exists()? {
                    return Err("retired profile still present; refusing to replace it".into());
                }
                fs::remove_file(&retired)?;
                fs::File::open(parent(&retired))?.sync_all()?;
            }
            service.install(&binary)?;
            wait_for_server(&crate::cli::host_address(), Duration::from_secs(30)).await
        }
        Some("remove") => service.remove(),
        Some("update") => update(&service, &binary).await,
        Some("forget") => forget_moved(),
        Some("delete") => delete(&service),
        _ => Err(format!("unknown host command {:?}", action.to_string_lossy()).into()),
    }
}

fn self_path() -> Result<PathBuf> {
    Ok(fs::canonicalize(env::current_exe()?)?)
}

fn nonempty(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

struct Service {
    label: String,
    plist: PathBuf,
    log: PathBuf,
    domain: String,
}

impl Service {
    fn open() -> Result<Self> {
        let home = crate::cli::home()?;
        let label = nonempty("POLYMUX_HOST_LABEL")
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| LABEL.to_owned());
        let dir = nonempty("POLYMUX_HOST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("Library").join("LaunchAgents"));
        let logs = nonempty("POLYMUX_LOG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".polymux").join("logs"));
        Ok(Self::at(label, dir, logs))
    }

    fn at(label: String, dir: PathBuf, logs: PathBuf) -> Self {
        Self {
            plist: dir.join(format!("{label}.plist")),
            log: logs.join("launchd.log"),
            label,
            domain: format!("gui/{}", unsafe { libc::getuid() }),
        }
    }

    fn installed(&self) -> bool {
        fs::metadata(&self.plist).is_ok()
    }

    fn binary(&self) -> Result<String> {
        let output = Command::new("/usr/bin/plutil")
            .args(["-extract", "ProgramArguments.0", "raw", "-o", "-"])
            .arg(&self.plist)
            .output()?;
        if !output.status.success() {
            return Err(
                format!("plutil: {}", String::from_utf8_lossy(&output.stderr).trim()).into(),
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn install(&self, binary: &Path) -> Result<()> {
        let unit = unit(&self.label, binary, &self.log, &environment())?;
        for dir in [parent(&self.plist), parent(&self.log)] {
            let mut builder = DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&dir)?;
        }
        self.stop()?;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.plist)?;
        file.write_all(unit.as_bytes())?;
        self.start()
    }

    fn remove(&self) -> Result<()> {
        self.stop()?;
        match fs::remove_file(&self.plist) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn restart(&self) -> Result<()> {
        let output = Command::new("/bin/launchctl")
            .args(["kickstart", "-k", &self.target()])
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "launchctl kickstart: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
            .into())
        }
    }

    fn target(&self) -> String {
        format!("{}/{}", self.domain, self.label)
    }

    fn loaded(&self) -> bool {
        Command::new("/bin/launchctl")
            .args(["print", &self.target()])
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn stop(&self) -> Result<()> {
        if !self.loaded() {
            return Ok(());
        }
        let _ = Command::new("/bin/launchctl")
            .args(["bootout", &self.target()])
            .output();
        for _ in 0..50 {
            if !self.loaded() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err("the server didn't stop".into())
    }

    fn start(&self) -> Result<()> {
        let mut failure = Vec::new();
        for _ in 0..5 {
            let output = Command::new("/bin/launchctl")
                .args(["bootstrap", &self.domain])
                .arg(&self.plist)
                .output()?;
            if output.status.success() {
                return Ok(());
            }
            failure.clear();
            failure.extend_from_slice(&output.stdout);
            failure.extend_from_slice(&output.stderr);
            std::thread::sleep(Duration::from_secs(1));
        }
        Err(format!(
            "the server didn't start: {}",
            String::from_utf8_lossy(&failure).trim()
        )
        .into())
    }
}

fn parent(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| "service paths must be absolute and UTF-8".into())
}

fn escape_xml(value: &str) -> String {
    let mut escaped = String::new();
    for c in value.chars() {
        match c {
            '"' => escaped.push_str("&#34;"),
            '\'' => escaped.push_str("&#39;"),
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '\t' => escaped.push_str("&#x9;"),
            '\n' => escaped.push_str("&#xA;"),
            '\r' => escaped.push_str("&#xD;"),
            c => escaped.push(c),
        }
    }
    escaped
}

fn element(tag: &str, value: &str) -> String {
    format!("<{tag}>{}</{tag}>", escape_xml(value))
}

/// Go's `host.Unit`: the server job, kept running, with no shell in between.
fn unit(label: &str, binary: &Path, log: &Path, env: &[(String, String)]) -> Result<String> {
    if !binary.is_absolute() || !log.is_absolute() {
        return Err("service paths must be absolute".into());
    }
    let binary = path_text(binary)?;
    let log = path_text(log)?;
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict>"#,
    );
    xml.push_str("<key>Label</key>");
    xml.push_str(&element("string", label));
    xml.push_str("<key>ProgramArguments</key><array>");
    xml.push_str(&element("string", binary));
    xml.push_str(&element("string", "serve"));
    xml.push_str("</array><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>10</integer>");
    for (key, value) in [("StandardOutPath", log), ("StandardErrorPath", log)] {
        xml.push_str("<key>");
        xml.push_str(key);
        xml.push_str("</key>");
        xml.push_str(&element("string", value));
    }
    if !env.is_empty() {
        let mut sorted: Vec<&(String, String)> = env.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        xml.push_str("<key>EnvironmentVariables</key><dict>");
        for (key, value) in sorted {
            xml.push_str("<key>");
            xml.push_str(key);
            xml.push_str("</key>");
            xml.push_str(&element("string", value));
        }
        xml.push_str("</dict>");
    }
    xml.push_str("</dict></plist>");
    Ok(xml)
}

fn environment() -> Vec<(String, String)> {
    environment_with(|name| env::var(name).ok())
}

fn environment_with<F: Fn(&str) -> Option<String>>(lookup: F) -> Vec<(String, String)> {
    let mut values: Vec<(String, String)> = PASSED
        .iter()
        .filter_map(|name| {
            lookup(name)
                .filter(|value| !value.is_empty())
                .map(|value| ((*name).to_owned(), value))
        })
        .collect();
    values.sort_by(|a, b| a.0.cmp(&b.0));
    values
}

async fn wait_for_server(address: &str, limit: Duration) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?;
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if client.get(format!("{address}/health")).send().await.is_ok() {
            return Ok(());
        }
        sleep(Duration::from_millis(200)).await;
    }
    Err("the server didn't start; see its launchd log".into())
}

#[derive(Debug, Default, Deserialize)]
struct Maintenance {
    #[serde(default, rename = "buildSHA")]
    build: String,
    #[serde(default)]
    #[allow(dead_code)]
    instance: String,
    #[serde(default)]
    state: String,
}

async fn maintenance_call(
    base: &str,
    token: &str,
    id: &str,
    action: &str,
    limit: Duration,
) -> Result<Maintenance> {
    let body = serde_json::to_vec(&serde_json::json!({"id": id, "action": action}))?;
    let method = if action.is_empty() {
        reqwest::Method::GET
    } else {
        reqwest::Method::POST
    };
    let client = reqwest::Client::builder()
        .timeout(limit)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?;
    let response = client
        .request(
            method,
            format!("{}/maintenance", base.trim_end_matches('/')),
        )
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|err| format!("reach maintenance API: {err}"))?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        return Err(format!(
            "maintenance API returned HTTP {}; refusing an unsafe restart",
            status.as_u16()
        )
        .into());
    }
    let bytes = response.bytes().await?;
    let value: Maintenance = serde_json::from_slice(&bytes[..bytes.len().min(4096)])?;
    match value.state.as_str() {
        "running" | "draining" | "ready" => Ok(value),
        _ => Err("invalid maintenance response; refusing an unsafe restart".into()),
    }
}

fn token_path() -> Option<PathBuf> {
    nonempty("POLYMUX_DATA_DIR").map(|dir| Path::new(&dir).join("devices/local-token"))
}

fn nonce() -> Result<String> {
    let mut id = [0; 16];
    SystemRandom::new()
        .fill(&mut id)
        .map_err(|_| "could not generate update identity")?;
    Ok(polymux_providers::hex(&id))
}

async fn update(service: &Service, binary: &Path) -> Result<()> {
    if !service.installed() {
        return Ok(());
    }
    let current = service.binary()?;
    if !current.contains(".app/Contents/Helpers/") {
        return Ok(());
    }
    let address = crate::cli::host_address();
    let token_file = token_path();
    let token = crate::cli::read_token(token_file.as_deref())?;
    let running = maintenance_call(&address, &token, "", "", Duration::from_secs(5)).await?;
    let binary_text = binary.to_string_lossy();
    if current == binary_text && running.build == BUILD {
        return Ok(());
    }
    let id = nonce()?;
    let token_arg = token_file.map(OsString::from).unwrap_or_default();
    let begin = vec![
        OsString::from("--url"),
        OsString::from(&address),
        OsString::from("--token-file"),
        token_arg.clone(),
        OsString::from("--id"),
        OsString::from(&id),
    ];
    crate::drain::run(begin.into_iter()).await?;
    if current == binary_text {
        service.restart()?;
    } else {
        service.install(binary)?;
    }
    wait_for_server(&address, Duration::from_secs(30)).await?;
    let cancel = vec![
        OsString::from("--url"),
        OsString::from(&address),
        OsString::from("--token-file"),
        token_arg,
        OsString::from("--id"),
        OsString::from(&id),
        OsString::from("--cancel"),
    ];
    crate::drain::run(cancel.into_iter()).await?;
    Ok(())
}

fn timestamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as libc::time_t)
        .unwrap_or(0);
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&seconds, &mut tm).is_null() {
            return "00000000-000000".to_owned();
        }
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

pub(crate) fn retire(dir: &Path) -> Result<()> {
    let mut aside = dir.as_os_str().to_owned();
    aside.push(format!(".moved-{}", timestamp()));
    let aside = PathBuf::from(aside);
    if aside.try_exists()? {
        return Err("moved copy already exists".into());
    }
    fs::rename(dir, aside)?;
    fs::File::open(parent(dir))?.sync_all()?;
    #[cfg(target_os = "macos")]
    if supervised() {
        let service = Service::open()?;
        // Booting out our own job may terminate us before remove() returns.
        fs::remove_file(&service.plist)?;
        service.stop()?;
    }
    Ok(())
}

fn delete(service: &Service) -> Result<()> {
    service.remove()?;
    let dir = crate::cli::data_dir()?;
    if let Err(err) = fs::metadata(&dir)
        && err.kind() == io::ErrorKind::NotFound
    {
        return forget_moved();
    }
    let mut aside = dir.clone().into_os_string();
    aside.push(format!(".moved-{}", timestamp()));
    fs::rename(&dir, PathBuf::from(aside))?;
    forget_moved()
}

fn forget_moved() -> Result<()> {
    let dir = crate::cli::data_dir()?;
    forget_dir(&dir, |dir, old| forget_keys(dir, old))
}

fn forget_dir<F: FnMut(&Path, &Path)>(dir: &Path, mut forget: F) -> Result<()> {
    for old in moved_copies(dir)? {
        let missing = matches!(
            fs::metadata(dir.join("polymux.db")),
            Err(err) if err.kind() == io::ErrorKind::NotFound
        );
        if missing {
            forget(dir, &old);
        }
        remove_all(&old)?;
    }
    Ok(())
}

fn remove_all(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
    }
}

/// Go's `forgetMoved` glob: `glob(dir) + ".moved-*"`, matching entries beside
/// the data folder literally, even when its path contains glob characters.
fn moved_copies(dir: &Path) -> Result<Vec<PathBuf>> {
    let bytes = dir.as_os_str().as_bytes();
    let (dir_path, prefix) = if bytes.is_empty() {
        (PathBuf::from("."), b".moved-".to_vec())
    } else if bytes.iter().all(|&byte| byte == b'/') {
        (PathBuf::from(dir), b".moved-".to_vec())
    } else if bytes.last() == Some(&b'/') {
        (PathBuf::from(dir), b".moved-".to_vec())
    } else {
        let name = match bytes.iter().rposition(|&byte| byte == b'/') {
            Some(index) => {
                let parent = if index == 0 {
                    b"/" as &[u8]
                } else {
                    &bytes[..index]
                };
                (
                    PathBuf::from(OsStr::from_bytes(parent)),
                    &bytes[index + 1..],
                )
            }
            None => (PathBuf::from("."), bytes),
        };
        let mut prefix = name.1.to_vec();
        prefix.extend_from_slice(b".moved-");
        (name.0, prefix)
    };
    let Ok(entries) = fs::read_dir(&dir_path) else {
        return Ok(Vec::new());
    };
    let mut names: Vec<OsString> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
        .collect();
    names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    let mut matches = Vec::new();
    for name in names {
        if name.as_bytes().starts_with(&prefix) {
            matches.push(if dir_path == Path::new(".") {
                PathBuf::from(&name)
            } else {
                dir_path.join(&name)
            });
        }
    }
    Ok(matches)
}

fn key_account(data: &Path, folder: &str, suffix: &str) -> String {
    let joined = data.join(folder);
    let path = std::path::absolute(&joined).unwrap_or(joined);
    let digest = ring::digest::digest(&ring::digest::SHA256, path.to_string_lossy().as_bytes());
    let hex: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{hex}{suffix}")
}

/// Every Keychain item a server that lived at `dir` left for a copy at `old`.
fn wanted_keys(dir: &Path, old: &Path) -> Vec<(String, String)> {
    let mut wanted = vec![
        (
            "com.polymux.vault".to_owned(),
            "vault".to_owned(),
            "/password".to_owned(),
        ),
        // Serves Hub plugins already installed from the hub-plugin branch.
        (
            "com.polymux.hub".to_owned(),
            "plugins/hub/data".to_owned(),
            String::new(),
        ),
    ];
    if let Ok(store) = polymux_settings::Store::open(&old.join("settings.json")) {
        for provider in store.providers() {
            let connections = provider.connections.0.unwrap_or_default();
            let mut ids = Vec::new();
            if connections.is_empty() {
                ids.push(provider.id);
            }
            ids.extend(connections.into_iter().map(|connection| connection.id));
            for id in ids {
                wanted.push((
                    "com.polymux.provider".to_owned(),
                    "provider-keys".to_owned(),
                    format!("/{id}"),
                ));
            }
        }
    }
    wanted
        .into_iter()
        .map(|(service, folder, suffix)| (service, key_account(dir, &folder, &suffix)))
        .collect()
}

fn forget_keys(dir: &Path, old: &Path) {
    if !cfg!(target_os = "macos") || polymux_providers::keychain::file_backend() {
        return;
    }
    for (service, account) in wanted_keys(dir, old) {
        let _ = Command::new(polymux_providers::keychain::security_bin())
            .args(["delete-generic-password", "-s", &service, "-a", &account])
            .output();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let path = env::temp_dir().join(format!(
                "polymux-host-{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unit_has_no_shell_or_credentials_and_escapes_text() {
        let xml = unit(
            "com.example.host",
            Path::new("/Applications/A & B.app/Contents/Helpers/polymux"),
            Path::new("/Users/user/.polymux/logs/launchd.log"),
            &[],
        )
        .unwrap();
        let expected = concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict>"#,
            "<key>Label</key><string>com.example.host</string>",
            "<key>ProgramArguments</key><array><string>/Applications/A &amp; B.app/Contents/Helpers/polymux</string><string>serve</string></array>",
            "<key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>10</integer>",
            "<key>StandardOutPath</key><string>/Users/user/.polymux/logs/launchd.log</string>",
            "<key>StandardErrorPath</key><string>/Users/user/.polymux/logs/launchd.log</string>",
            "</dict></plist>"
        );
        assert_eq!(xml, expected);
        assert!(!xml.contains("EnvironmentVariables"));
        assert!(!xml.contains("/bin/sh"));

        let with_env = unit(
            "test.label",
            Path::new("/tmp/polymux"),
            Path::new("/tmp/launchd.log"),
            &[
                ("POLYMUX_TUNNEL".into(), "0".into()),
                ("POLYMUX_DATA_DIR".into(), "/tmp/a & \"b\"".into()),
            ],
        )
        .unwrap();
        assert!(with_env.contains(
            "<key>EnvironmentVariables</key><dict><key>POLYMUX_DATA_DIR</key><string>/tmp/a &amp; &#34;b&#34;</string><key>POLYMUX_TUNNEL</key><string>0</string></dict>"
        ));
        assert!(
            unit(
                "x",
                Path::new("polymux"),
                Path::new("/tmp/launchd.log"),
                &[]
            )
            .is_err()
        );
        assert!(
            unit(
                "x",
                Path::new("/tmp/polymux"),
                Path::new("launchd.log"),
                &[]
            )
            .is_err()
        );
    }

    #[test]
    fn environment_passes_only_instance_settings() {
        let present = |name: &str| match name {
            "POLYMUX_DATA_DIR" => Some("/tmp/instance/data".into()),
            "POLYMUX_LISTEN" => Some("127.0.0.1:7337".into()),
            "POLYMUX_EMPTY" => Some(String::new()),
            "POLYMUX_TOKEN_FILE" => Some("/tmp/secret".into()),
            _ => None,
        };
        let values = environment_with(|name| {
            let name = name.to_owned();
            match present(&name) {
                Some(value) => Some(value),
                None if name == "POLYMUX_EMPTY" => Some(String::new()),
                None => None,
            }
        });
        assert_eq!(
            values,
            vec![
                ("POLYMUX_DATA_DIR".into(), "/tmp/instance/data".into()),
                ("POLYMUX_LISTEN".into(), "127.0.0.1:7337".into()),
            ]
        );
    }

    #[test]
    fn service_uses_instance_overrides() {
        let service = Service::at(
            "test.label".into(),
            PathBuf::from("/tmp/a"),
            PathBuf::from("/tmp/l"),
        );
        assert_eq!(service.plist, PathBuf::from("/tmp/a/test.label.plist"));
        assert_eq!(service.log, PathBuf::from("/tmp/l/launchd.log"));
        assert_eq!(
            service.target(),
            format!("gui/{}/test.label", unsafe { libc::getuid() })
        );
    }

    #[test]
    fn installed_binary_is_read_from_the_plist() {
        let temp = Temp::new("binary");
        let service = Service::at("test.label".into(), temp.0.clone(), temp.0.clone());
        let xml = unit(
            "test.label",
            Path::new("/tmp/polymux"),
            Path::new("/tmp/launchd.log"),
            &[],
        )
        .unwrap();
        fs::write(&service.plist, xml).unwrap();
        assert!(service.installed());
        assert_eq!(service.binary().unwrap(), "/tmp/polymux");
    }

    #[test]
    fn moved_copies_handle_glob_characters_in_parent_directories() {
        let temp = Temp::new("moved-parent");
        let base = temp.0.join("user[1]*?\\x");
        let dir = base.join("data");
        let old = base.join("data.moved-one");
        let sibling = base.join("data1.moved-other");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        assert_eq!(moved_copies(&dir).unwrap(), vec![old]);
    }

    #[test]
    fn supervised_matches_the_launchd_label() {
        let lookup = |values: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                values
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert!(supervised_with(lookup(&[(
            "XPC_SERVICE_NAME",
            "com.flarehq.polymux.server"
        )])));
        assert!(supervised_with(lookup(&[
            ("POLYMUX_HOST_LABEL", "com.flarehq.polymux.server.test.1"),
            ("XPC_SERVICE_NAME", "com.flarehq.polymux.server.test.1"),
        ])));
        assert!(!supervised_with(lookup(&[
            ("POLYMUX_HOST_LABEL", "com.flarehq.polymux.server.test.1"),
            ("XPC_SERVICE_NAME", "com.flarehq.polymux.server"),
        ])));
        assert!(!supervised_with(lookup(&[(
            "POLYMUX_HOST_LABEL",
            "com.flarehq.polymux.server.test.1"
        )])));
    }

    #[test]
    fn forget_removes_moved_copies_and_keys_only_without_a_live_db() {
        let temp = Temp::new("forget");
        let dir = temp.0.join("data[1]*?");
        fs::create_dir_all(&dir).unwrap();
        let old = temp.0.join("data[1]*?.moved-one");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("settings.json"), "{}").unwrap();
        let sibling = temp.0.join("data1*.moved-other");
        fs::create_dir_all(&sibling).unwrap();
        assert_eq!(moved_copies(&dir).unwrap(), vec![old.clone()]);
        let mut forgotten = Vec::new();
        forget_dir(&dir, |dir, old| {
            forgotten.push((dir.to_path_buf(), old.to_path_buf()))
        })
        .unwrap();
        assert_eq!(forgotten, vec![(dir.clone(), old.clone())]);
        assert!(!old.exists());
        assert!(sibling.exists());

        let old2 = temp.0.join("data[1]*?.moved-two");
        fs::create_dir_all(&old2).unwrap();
        fs::write(dir.join("polymux.db"), b"live").unwrap();
        forgotten.clear();
        forget_dir(&dir, |dir, old| {
            forgotten.push((dir.to_path_buf(), old.to_path_buf()))
        })
        .unwrap();
        assert!(forgotten.is_empty());
        assert!(!old2.exists());
        assert!(dir.join("polymux.db").exists());
    }

    #[test]
    fn wanted_keys_match_go_accounts() {
        let temp = Temp::new("keys");
        let dir = temp.0.join("data");
        let old = temp.0.join("data.moved-old");
        fs::create_dir_all(&old).unwrap();
        let store = polymux_settings::Store::open(&old.join("settings.json")).unwrap();
        store
            .set_providers(&[
                polymux_settings::Provider {
                    id: "p1".into(),
                    connections: polymux_settings::GoList(Some(vec![
                        polymux_settings::ProviderConnection {
                            id: "c1".into(),
                            ..Default::default()
                        },
                    ])),
                    ..Default::default()
                },
                polymux_settings::Provider {
                    id: "p2".into(),
                    ..Default::default()
                },
            ])
            .unwrap();
        let keys = wanted_keys(&dir, &old);
        let want = [
            ("com.polymux.vault", key_account(&dir, "vault", "/password")),
            ("com.polymux.hub", key_account(&dir, "plugins/hub/data", "")),
            (
                "com.polymux.provider",
                key_account(&dir, "provider-keys", "/c1"),
            ),
            (
                "com.polymux.provider",
                key_account(&dir, "provider-keys", "/p2"),
            ),
        ];
        assert_eq!(
            keys,
            want.map(|(service, account)| (service.to_owned(), account))
        );
    }

    #[test]
    fn timestamp_is_compact_local_time() {
        let stamp = timestamp();
        assert_eq!(stamp.len(), 15, "{stamp}");
        assert_eq!(&stamp[8..9], "-");
        assert!(stamp[..8].bytes().all(|b| b.is_ascii_digit()));
        assert!(stamp[9..].bytes().all(|b| b.is_ascii_digit()));
    }

    #[tokio::test]
    async fn maintenance_call_rejects_non_200_and_unknown_state() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, body, expected) in [
            (
                "503 Service Unavailable",
                r#"{"state":"running"}"#,
                "HTTP 503",
            ),
            (
                "200 OK",
                r#"{"state":"paused"}"#,
                "invalid maintenance response",
            ),
            (
                "200 OK",
                r#"{"state":"ready","buildSHA":"abc","instance":"i"}"#,
                "ok",
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(reply.as_bytes()).await;
            });
            let result = maintenance_call(
                &format!("http://{address}"),
                "token",
                "",
                "",
                Duration::from_secs(2),
            )
            .await;
            match expected {
                "ok" => {
                    let value = result.unwrap();
                    assert_eq!(value.build, "abc");
                    assert_eq!(value.instance, "i");
                }
                text => assert!(result.unwrap_err().to_string().contains(text)),
            }
        }
    }
}
