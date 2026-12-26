//! polymux-tailscale is the Tailscale transport plugin's service. It publishes the server's
//! listeners on the tailnet with `tailscale serve` and reports the resulting addresses.

use polymux_plugin_kit::proc::{self, Failure};
use polymux_plugin_kit::{App, Incoming, Reply, Route, bytes_reply, log, status};
use serde::{Deserialize, Serialize};
use std::env;
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const REFRESH: Duration = Duration::from_secs(30);
const COMMAND_WAIT: Duration = Duration::from_secs(20);
#[cfg(not(windows))]
const MAC_CLI: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";

#[derive(Debug, Clone, PartialEq)]
struct Settings {
    https_port: String,
    device_port: String,
}

/// What GET /transport answers.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Report {
    state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    api: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    device: String,
}

impl Report {
    fn state(state: &str) -> Report {
        Report {
            state: state.into(),
            message: String::new(),
            api: String::new(),
            device: String::new(),
        }
    }

    fn error(message: impl Into<String>) -> Report {
        Report {
            message: message.into(),
            ..Report::state("error")
        }
    }
}

struct Service {
    cli: String,
    api: String,
    device: String,
    options: Settings,
    current: Mutex<Report>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let service = Arc::new(Service {
        cli: cli_path(),
        api: env::var("POLYMUX_PUBLISH_API").unwrap_or_default(),
        device: env::var("POLYMUX_PUBLISH_DEVICE").unwrap_or_default(),
        options: read_settings(Path::new(
            &env::var_os("POLYMUX_PLUGIN_SETTINGS").unwrap_or_default(),
        )),
        current: Mutex::new(Report::state("starting")),
    });
    let port = env::var("POLYMUX_PLUGIN_PORT").unwrap_or_default();
    let token = env::var("POLYMUX_PLUGIN_TOKEN").unwrap_or_default();
    match service.run(&port, &token).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log("ERROR", "polymux-tailscale stopped", &[("error", &error)]);
            ExitCode::FAILURE
        }
    }
}

/// Finds the tailscale command: an override, the PATH, then the Mac app's own or
/// the one the Windows installer puts in Program Files.
fn cli_path() -> String {
    if let Some(path) = env::var("POLYMUX_TAILSCALE_CLI")
        .ok()
        .filter(|path| !path.is_empty())
    {
        return path;
    }
    proc::which("tailscale").map_or_else(installed, |path| path.to_string_lossy().into_owned())
}

#[cfg(not(windows))]
fn installed() -> String {
    MAC_CLI.into()
}

#[cfg(windows)]
fn installed() -> String {
    let base = env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    std::path::Path::new(&base)
        .join("Tailscale")
        .join("tailscale.exe")
        .to_string_lossy()
        .into_owned()
}

#[derive(Deserialize, Default)]
struct Saved {
    #[serde(rename = "https-port")]
    https: Option<String>,
    #[serde(rename = "device-port")]
    device: Option<String>,
}

fn read_settings(path: &Path) -> Settings {
    let mut values = Settings {
        https_port: "8443".into(),
        device_port: "7339".into(),
    };
    let saved = std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice::<Saved>(&data).ok());
    if let Some(saved) = saved {
        if let Some(port) = saved.https.filter(|port| valid_port(port)) {
            values.https_port = port;
        }
        if let Some(port) = saved.device.filter(|port| valid_port(port)) {
            values.device_port = port;
        }
    }
    values
}

fn valid_port(value: &str) -> bool {
    value
        .parse::<i64>()
        .is_ok_and(|n| n > 0 && n < 65536 && n.to_string() == value)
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

    /// Publishes both listeners and reports where they can be reached.
    async fn reconcile(&self) -> Report {
        let name = match self.dns_name().await {
            Ok(name) => name,
            Err(message) => return Report::error(message),
        };
        let serves = [
            vec![
                "serve".to_string(),
                "--bg".into(),
                format!("--https={}", self.options.https_port),
                format!("http://{}", self.api),
            ],
            vec![
                "serve".to_string(),
                "--bg".into(),
                format!("--tcp={}", self.options.device_port),
                format!("tcp://{}", self.device),
            ],
        ];
        for args in &serves {
            let (out, result) = self.tailscale(args).await;
            if let Err(error) = result {
                return Report::error(first_line(&out, &error));
            }
        }
        Report {
            api: origin(&name, &self.options.https_port),
            device: origin(&name, &self.options.device_port),
            ..Report::state("ready")
        }
    }

    /// Takes both listeners off the tailnet when the plugin stops.
    async fn withdraw(&self) {
        let offs = [
            vec![
                "serve".to_string(),
                format!("--https={}", self.options.https_port),
                "off".into(),
            ],
            vec![
                "serve".to_string(),
                format!("--tcp={}", self.options.device_port),
                "off".into(),
            ],
        ];
        for args in &offs {
            if let (_, Err(error)) = self.tailscale(args).await {
                log(
                    "WARN",
                    "withdraw listener",
                    &[
                        ("args", &format!("[{}]", args.join(" "))),
                        ("error", &error.text),
                    ],
                );
            }
        }
    }

    async fn dns_name(&self) -> Result<String, String> {
        let (out, result) = self
            .tailscale(&["status".to_string(), "--json".into()])
            .await;
        if result.as_ref().is_err_and(|error| error.missing) {
            return Err("Tailscale isn't installed.".into());
        }
        let Ok(status) = serde_json::from_slice::<StatusFields>(&out) else {
            return Err("Tailscale isn't running.".into());
        };
        let name = status.dns_name().trim_end_matches('.').to_string();
        match status.backend_state.as_str() {
            "NeedsLogin" => Err("Sign in to Tailscale.".into()),
            "Running" if name.is_empty() => {
                Err("Turn on MagicDNS in your Tailscale settings.".into())
            }
            "Running" => Ok(name),
            _ => Err("Tailscale isn't running.".into()),
        }
    }

    async fn tailscale(&self, args: &[String]) -> (Vec<u8>, Result<(), Failure>) {
        proc::combined(&self.cli, args, COMMAND_WAIT).await
    }
}

#[derive(Deserialize)]
struct StatusFields {
    #[serde(rename = "BackendState", default)]
    backend_state: String,
    #[serde(rename = "Self", default)]
    node: Option<NodeFields>,
}

#[derive(Deserialize)]
struct NodeFields {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
}

impl StatusFields {
    fn dns_name(&self) -> &str {
        self.node.as_ref().map_or("", |node| node.dns_name.as_str())
    }
}

/// An HTTPS address on the tailnet; 443 is left implicit.
fn origin(name: &str, port: &str) -> String {
    if port == "443" {
        format!("https://{name}")
    } else {
        format!("https://{name}:{port}")
    }
}

/// The first line of a failed command's output, which names the problem.
fn first_line(out: &[u8], error: &Failure) -> String {
    for line in String::from_utf8_lossy(out).split('\n') {
        let line = line.trim();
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

    const RUNNING: &str =
        r#"{"BackendState":"Running","Self":{"DNSName":"mini.tail1234.ts.net."}}"#;

    /// A tailscale command that logs its arguments and answers from files in the folder.
    fn fake_cli(status: &str) -> (String, TempDir) {
        let dir = TempDir::new("tailscale-test");
        let root = dir.0.display();
        let sh = format!(
            "echo \"$@\" >> {root}/log\ncase \"$1\" in\nstatus) cat {root}/status ;;\n\
             serve) if [ -f {root}/fail ]; then echo 'Serve is not enabled on your tailnet.' >&2; \
             echo 'Visit https://login.tailscale.com' >&2; exit 1; fi ;;\nesac\n"
        );
        let cmd = format!(
            ">>\"{root}\\log\" echo(%ARGS%\nif \"%1\"==\"status\" type \"{root}\\status\"\n\
             if \"%1\"==\"serve\" if exist \"{root}\\fail\" (\n\
             >&2 echo Serve is not enabled on your tailnet.\n\
             >&2 echo Visit https://login.tailscale.com\nexit /b 1\n)\n"
        );
        let path = script(&dir.0, "tailscale", &sh, &cmd);
        fs::write(dir.0.join("status"), status).unwrap();
        (path.to_string_lossy().into_owned(), dir)
    }

    fn service(cli: &str, https: &str, device: &str) -> Service {
        Service {
            cli: cli.into(),
            api: "127.0.0.1:7341".into(),
            device: "127.0.0.1:7339".into(),
            options: Settings {
                https_port: https.into(),
                device_port: device.into(),
            },
            current: Mutex::new(Report::state("starting")),
        }
    }

    fn logged(dir: &TempDir) -> Vec<String> {
        let data = fs::read_to_string(dir.0.join("log")).unwrap_or_default();
        data.lines().map(String::from).collect()
    }

    #[tokio::test]
    async fn reconcile_publishes_both_listeners() {
        let (cli, dir) = fake_cli(RUNNING);
        let got = service(&cli, "8443", "7339").reconcile().await;
        let want = Report {
            api: "https://mini.tail1234.ts.net:8443".into(),
            device: "https://mini.tail1234.ts.net:7339".into(),
            ..Report::state("ready")
        };
        assert_eq!(got, want);
        let calls = logged(&dir);
        for call in [
            "serve --bg --https=8443 http://127.0.0.1:7341",
            "serve --bg --tcp=7339 tcp://127.0.0.1:7339",
        ] {
            assert!(
                calls.iter().any(|c| c == call),
                "never ran {call:?}: {calls:?}"
            );
        }
    }

    #[tokio::test]
    async fn standard_port_stays_implicit() {
        let (cli, _dir) = fake_cli(RUNNING);
        let got = service(&cli, "443", "7339").reconcile().await;
        assert_eq!(got.api, "https://mini.tail1234.ts.net");
    }

    #[tokio::test]
    async fn reconcile_explains_what_is_wrong() {
        for (name, status, message) in [
            (
                "signed out",
                r#"{"BackendState":"NeedsLogin"}"#,
                "Sign in to Tailscale.",
            ),
            (
                "stopped",
                r#"{"BackendState":"Stopped"}"#,
                "Tailscale isn't running.",
            ),
            ("garbage", "not json", "Tailscale isn't running."),
            (
                "no name",
                r#"{"BackendState":"Running","Self":{"DNSName":""}}"#,
                "Turn on MagicDNS in your Tailscale settings.",
            ),
        ] {
            let (cli, _dir) = fake_cli(status);
            let got = service(&cli, "8443", "7339").reconcile().await;
            assert!(
                got.state == "error" && got.message == message,
                "{name}: {got:?}"
            );
        }
        let absent = TempDir::new("tailscale-absent");
        let missing = service(&absent.0.join("absent").to_string_lossy(), "8443", "7339")
            .reconcile()
            .await;
        assert_eq!(missing.state, "error");
        assert_eq!(missing.message, "Tailscale isn't installed.");
        let (cli, dir) = fake_cli(RUNNING);
        fs::write(dir.0.join("fail"), "").unwrap();
        let failed = service(&cli, "8443", "7339").reconcile().await;
        assert_eq!(failed.state, "error");
        assert_eq!(failed.message, "Serve is not enabled on your tailnet.");
        assert_eq!(failed.api, "");
    }

    #[tokio::test]
    async fn withdraw_turns_listeners_off() {
        let (cli, dir) = fake_cli(RUNNING);
        service(&cli, "8443", "7339").withdraw().await;
        let calls = logged(&dir);
        assert!(
            calls.iter().any(|c| c == "serve --https=8443 off"),
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|c| c == "serve --tcp=7339 off"),
            "{calls:?}"
        );
    }

    #[test]
    fn settings_keep_valid_ports_only() {
        let dir = TempDir::new("tailscale-settings");
        let path = dir.0.join("settings.json");
        fs::write(&path, r#"{"https-port":"9443","device-port":"0"}"#).unwrap();
        let got = read_settings(&path);
        assert_eq!(
            (got.https_port.as_str(), got.device_port.as_str()),
            ("9443", "7339")
        );
        let defaults = read_settings(&dir.0.join("absent"));
        assert_eq!(
            (defaults.https_port.as_str(), defaults.device_port.as_str()),
            ("8443", "7339")
        );
        fs::write(&path, r#"{"https-port":9443}"#).unwrap();
        assert_eq!(read_settings(&path).https_port, "8443");
    }
}
