//! polymux-opentunnel publishes this server's loopback API through an OpenTunnel route, so a
//! paired device reaches it from any network without an account.

use polymux_plugin_kit::proc::{self, Failure};
use polymux_plugin_kit::{App, Incoming, Reply, Route, bytes_reply, go_duration, log, status};
use serde::{Deserialize, Serialize};
use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const REFRESH: Duration = Duration::from_secs(30);
const COMMAND_WAIT: Duration = Duration::from_secs(20);
const ROUTE_WAIT: Duration = Duration::from_secs(6 * 60);

#[derive(Debug, Clone, Default, PartialEq)]
struct Settings {
    profile: String,
    route: String,
    server: String,
    ca: String,
}

/// What GET /transport answers. OpenTunnel terminates TLS itself, so it can't publish the pinned
/// device listener and leaves that field out.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Report {
    state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    api: String,
}

impl Report {
    fn new(state: &str, message: impl Into<String>, api: impl Into<String>) -> Report {
        Report {
            state: state.into(),
            message: message.into(),
            api: api.into(),
        }
    }
}

struct Service {
    cli: String,
    api: String,
    options: Settings,
    find: Option<fn() -> String>,
    current: Mutex<Report>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let service = Arc::new(Service {
        cli: cli_path(),
        api: env::var("POLYMUX_PUBLISH_API").unwrap_or_default(),
        options: read_settings(Path::new(
            &env::var_os("POLYMUX_PLUGIN_SETTINGS").unwrap_or_default(),
        )),
        find: None,
        current: Mutex::new(Report::new("starting", "", "")),
    });
    let port = env::var("POLYMUX_PLUGIN_PORT").unwrap_or_default();
    let token = env::var("POLYMUX_PLUGIN_TOKEN").unwrap_or_default();
    match service.run(&port, &token).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log("ERROR", "polymux-opentunnel stopped", &[("error", &error)]);
            ExitCode::FAILURE
        }
    }
}

/// Finds the opentunnel command: an override, the PATH, then the places its installer and common
/// package managers put it. Empty when it isn't installed.
fn cli_path() -> String {
    if let Some(path) = env::var("POLYMUX_OPENTUNNEL_CLI")
        .ok()
        .filter(|path| !path.is_empty())
    {
        return path;
    }
    if let Some(path) = proc::which("opentunnel") {
        return path.to_string_lossy().into_owned();
    }
    installed()
        .into_iter()
        .find(|path| path.exists())
        .map_or_else(String::new, |path| path.to_string_lossy().into_owned())
}

#[cfg(not(windows))]
fn installed() -> Vec<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    vec![
        home.join(".local").join("bin").join("opentunnel"),
        PathBuf::from("/opt/homebrew/bin/opentunnel"),
        PathBuf::from("/usr/local/bin/opentunnel"),
    ]
}

/// opentunnel ships no Windows build; `cargo install` and `npm install -g` put it here.
#[cfg(windows)]
fn installed() -> Vec<PathBuf> {
    let place = |name: &str| env::var_os(name).map(PathBuf::from).unwrap_or_default();
    vec![
        place("USERPROFILE")
            .join(".cargo")
            .join("bin")
            .join("opentunnel.exe"),
        place("APPDATA").join("npm").join("opentunnel.cmd"),
    ]
}

#[derive(Deserialize)]
struct Saved {
    profile: Option<String>,
    route: Option<String>,
    server: Option<String>,
    #[serde(rename = "ca-cert")]
    ca: Option<String>,
}

fn read_settings(path: &Path) -> Settings {
    let mut values = Settings {
        profile: "polymux".into(),
        route: "polymux".into(),
        ..Settings::default()
    };
    let saved = std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice::<Saved>(&data).ok());
    if let Some(saved) = saved {
        if let Some(profile) = saved.profile.filter(|name| profile_name(name)) {
            values.profile = profile;
        }
        if let Some(route) = saved.route.filter(|name| route_name(name)) {
            values.route = route;
        }
        values.server = saved.server.unwrap_or_default().trim().into();
        values.ca = saved.ca.unwrap_or_default().trim().into();
    }
    values
}

/// `^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$`
fn profile_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let edge = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes.first().is_some_and(edge)
        && bytes.last().is_some_and(edge)
        && bytes.iter().all(|b| edge(b) || *b == b'-')
}

/// A profile name, or `@`.
fn route_name(name: &str) -> bool {
    name == "@" || profile_name(name)
}

impl App for Service {
    const ROUTES: &'static [Route] = &[
        Route {
            method: "GET",
            pattern: "/health",
        },
        Route {
            method: "GET",
            pattern: "/transport",
        },
    ];

    async fn handle(&self, route: usize, _: Vec<String>, _: Incoming) -> Reply {
        match route {
            0 => status(200),
            _ => {
                let current = self.current.lock().unwrap().clone();
                bytes_reply(&polymux_plugin_kit::json::go_json(&current))
            }
        }
    }
}

impl Service {
    async fn run(self: &Arc<Self>, port: &str, token: &str) -> Result<(), String> {
        if port.is_empty() || token.is_empty() {
            return Err("not started by Polymux".into());
        }
        let server = polymux_plugin_kit::bind(port, token).await?;
        let looping = tokio::spawn({
            let service = self.clone();
            async move { service.refresh().await }
        });
        server
            .serve(self.clone(), polymux_plugin_kit::shutdown())
            .await?;
        looping.abort();
        let _ = looping.await;
        self.withdraw().await;
        Ok(())
    }

    async fn refresh(&self) {
        loop {
            let next = self.reconcile().await;
            *self.current.lock().unwrap() = next;
            tokio::time::sleep(REFRESH).await;
        }
    }

    /// Points a route at this server's API and reports where it landed.
    async fn reconcile(&self) -> Report {
        let cli = self.command();
        if cli.is_empty() {
            return Report::new("error", "OpenTunnel isn't installed.", "");
        }
        let mut args = self.route_flags();
        args.extend(["route", "add", &self.api, "--name", &self.options.route].map(String::from));
        let (out, result) = self.run_command(&cli, ROUTE_WAIT, &args).await;
        if let Err(error) = result {
            return Report::new("error", reason(&out, &error), "");
        }
        match last_url(&out) {
            Some(url) => Report::new("ready", "", url),
            None => Report::new("starting", "Waiting for the route.", ""),
        }
    }

    /// Leaves the user's other routes alone by removing only this route.
    async fn withdraw(&self) {
        let cli = self.command();
        if cli.is_empty() {
            return;
        }
        let mut args = self.route_flags();
        args.extend(["route", "remove", &self.options.route].map(String::from));
        let (out, result) = self.run_command(&cli, COMMAND_WAIT, &args).await;
        if let Err(error) = result {
            log("WARN", "remove route", &[("error", &reason(&out, &error))]);
        }
    }

    fn route_flags(&self) -> Vec<String> {
        let mut args = vec!["--profile".to_string(), self.options.profile.clone()];
        if !self.options.server.is_empty() {
            args.extend(["--api".to_string(), self.options.server.clone()]);
        }
        if !self.options.ca.is_empty() {
            args.extend(["--ca-cert".to_string(), self.options.ca.clone()]);
        }
        args
    }

    /// Resolves the CLI again, so installing OpenTunnel after the plugin starts works.
    fn command(&self) -> String {
        if !self.cli.is_empty() {
            return self.cli.clone();
        }
        self.find.map_or_else(cli_path, |find| find())
    }

    async fn run_command(
        &self,
        cli: &str,
        wait: Duration,
        args: &[String],
    ) -> (Vec<u8>, Result<(), Failure>) {
        let (out, result) = proc::combined(cli, args, wait).await;
        match result {
            Err(error) if error.timed_out => (
                out,
                Err(Failure {
                    text: format!("OpenTunnel didn't answer in {}", go_duration(wait)),
                    ..error
                }),
            ),
            other => (out, other),
        }
    }
}

/// The route URL that `route add` prints once it has one.
fn last_url(out: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(out);
    text.split_whitespace().rev().find_map(|field| {
        let value = field.trim_end_matches(['.', ',', ';', ')']);
        (value.starts_with("https://") && value.len() > "https://".len()).then(|| value.to_string())
    })
}

/// The last line a failed command printed, without its prefix.
fn reason(out: &[u8], error: &Failure) -> String {
    let text = String::from_utf8_lossy(out);
    for line in text.trim().split('\n').rev() {
        let line = line.trim();
        let line = line.strip_prefix("Error: ").unwrap_or(line).trim();
        if !line.is_empty() {
            return line.chars().take(200).collect();
        }
    }
    error.text.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use polymux_plugin_kit::testing::{TempDir, script};
    use std::fs;

    const ROUTE_URL: &str = "https://polymux.abcdefghijkl.opentunnel.xyz";

    /// An opentunnel command that logs its arguments and prints `out`.
    fn fake_cli(out: &str) -> (String, TempDir) {
        let dir = TempDir::new("opentunnel-test");
        let root = dir.0.display();
        let sh = format!(
            "echo \"$@\" >> {root}/log\n\
             if [ -f {root}/fail ]; then echo 'Error: no such host' >&2; exit 1; fi\ncat {root}/out\n"
        );
        let cmd = format!(
            ">>\"{root}\\log\" echo(%ARGS%\n\
             if exist \"{root}\\fail\" (\n>&2 echo Error: no such host\nexit /b 1\n)\n\
             type \"{root}\\out\"\n"
        );
        let path = script(&dir.0, "opentunnel", &sh, &cmd);
        fs::write(dir.0.join("out"), out).unwrap();
        (path.to_string_lossy().into_owned(), dir)
    }

    fn service(cli: &str, profile: &str, route: &str, server: &str, ca: &str) -> Service {
        Service {
            cli: cli.into(),
            api: "127.0.0.1:7341".into(),
            options: Settings {
                profile: profile.into(),
                route: route.into(),
                server: server.into(),
                ca: ca.into(),
            },
            find: None,
            current: Mutex::new(Report::new("starting", "", "")),
        }
    }

    fn plain(cli: &str) -> Service {
        service(cli, "polymux", "polymux", "", "")
    }

    fn logged(dir: &TempDir) -> Vec<String> {
        let data = fs::read_to_string(dir.0.join("log")).unwrap_or_default();
        data.lines().map(String::from).collect()
    }

    #[tokio::test]
    async fn reconcile_publishes_route() {
        let (cli, dir) = fake_cli(&format!(
            "Added route polymux → 127.0.0.1:7341\n{ROUTE_URL}\n"
        ));
        let got = plain(&cli).reconcile().await;
        assert_eq!(got, Report::new("ready", "", ROUTE_URL));
        let calls = logged(&dir);
        assert!(
            calls
                .iter()
                .any(|c| c == "--profile polymux route add 127.0.0.1:7341 --name polymux"),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn server_and_ca_reach_the_cli() {
        let (cli, dir) = fake_cli(&format!("{ROUTE_URL}\n"));
        service(&cli, "work", "@", "", "").reconcile().await;
        assert!(
            logged(&dir)
                .iter()
                .any(|c| c == "--profile work route add 127.0.0.1:7341 --name @"),
            "{:?}",
            logged(&dir)
        );
        let (cli, dir) = fake_cli(&format!("{ROUTE_URL}\n"));
        service(&cli, "work", "api", "https://tunnel.example", "/tmp/ca.pem")
            .reconcile()
            .await;
        let want = "--profile work --api https://tunnel.example --ca-cert /tmp/ca.pem route add 127.0.0.1:7341 --name api";
        assert!(logged(&dir).iter().any(|c| c == want), "{:?}", logged(&dir));
    }

    #[tokio::test]
    async fn reconcile_explains_what_is_wrong() {
        let mut missing = service("", "", "", "", "");
        missing.find = Some(String::new);
        let got = missing.reconcile().await;
        assert_eq!(
            (got.state.as_str(), got.message.as_str()),
            ("error", "OpenTunnel isn't installed.")
        );
        let (cli, dir) = fake_cli("");
        fs::write(dir.0.join("fail"), "").unwrap();
        let failed = plain(&cli).reconcile().await;
        assert_eq!(failed, Report::new("error", "no such host", ""));
        let (cli, _dir) = fake_cli("Creating tunnel...\n");
        let waiting = plain(&cli).reconcile().await;
        assert_eq!(
            waiting,
            Report::new("starting", "Waiting for the route.", "")
        );
    }

    #[tokio::test]
    async fn withdraw_removes_only_the_route() {
        let (cli, dir) = fake_cli("");
        plain(&cli).withdraw().await;
        assert!(
            logged(&dir)
                .iter()
                .any(|c| c == "--profile polymux route remove polymux")
        );
        let (cli, dir) = fake_cli("");
        service(&cli, "work", "api", "https://tunnel.example", "/tmp/ca.pem")
            .withdraw()
            .await;
        let want =
            "--profile work --api https://tunnel.example --ca-cert /tmp/ca.pem route remove api";
        assert!(logged(&dir).iter().any(|c| c == want), "{:?}", logged(&dir));
    }

    #[test]
    fn settings_keep_valid_names_only() {
        let dir = TempDir::new("opentunnel-settings");
        let path = dir.0.join("settings.json");
        fs::write(
            &path,
            r#"{"profile":"Work Profile","route":"../bad","server":" https://tunnel.example ","ca-cert":"/tmp/ca.pem"}"#,
        )
        .unwrap();
        let got = read_settings(&path);
        assert_eq!(
            got,
            Settings {
                profile: "polymux".into(),
                route: "polymux".into(),
                server: "https://tunnel.example".into(),
                ca: "/tmp/ca.pem".into(),
            }
        );
        let defaults = read_settings(&dir.0.join("absent"));
        assert_eq!(
            (defaults.profile.as_str(), defaults.route.as_str()),
            ("polymux", "polymux")
        );
    }

    #[test]
    fn names_follow_the_original_patterns() {
        assert!(profile_name("a") && profile_name("a-b") && profile_name(&"a".repeat(63)));
        assert!(
            !profile_name("") && !profile_name("-a") && !profile_name("a-") && !profile_name("A")
        );
        assert!(!profile_name(&"a".repeat(64)));
        assert!(route_name("@") && route_name("api") && !route_name("@@"));
    }

    #[test]
    fn url_and_reason_parsing() {
        assert_eq!(
            last_url(b"see (https://a.example/x). then https://b.example,").as_deref(),
            Some("https://b.example")
        );
        assert_eq!(last_url(b"https:// nothing"), None);
        let failure = Failure {
            text: "exit status 1".into(),
            missing: false,
            timed_out: false,
        };
        assert_eq!(reason(b"", &failure), "exit status 1");
        assert_eq!(reason(b"first\nError: last one\n\n", &failure), "last one");
    }
}
