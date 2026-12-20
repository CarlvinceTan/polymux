//! polymux-context is the Context plugin's service. It tells agents what is open and available on
//! this server's computer: the front app and window, apps, windows, browser tabs, native prompts,
//! devices and the network. It only reads; nothing is launched or focused.

mod read;

use polymux_plugin_kit::json::{Fields, go_json};
use polymux_plugin_kit::{App, Incoming, Reply, Route, bytes_reply, log, plain, read_body, status};
use read::{
    Devices, DialogReading, Network, Reader, State, TabWindow, WindowRow, app_rows, clean,
    installed, window_rows,
};
use serde_json::json;
use std::env;
use std::fmt::Write;
use std::process::ExitCode;
use std::sync::Arc;

const BODY_LIMIT: usize = 1 << 20;

struct Service {
    read: Reader,
    mac: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    let service = Arc::new(Service {
        read: Reader {
            run: read::exec_run(),
            driver: read::driver_path(),
        },
        mac: cfg!(target_os = "macos"),
    });
    let port = env::var("POLYMUX_PLUGIN_PORT").unwrap_or_default();
    let token = env::var("POLYMUX_PLUGIN_TOKEN").unwrap_or_default();
    match service.run(&port, &token).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log("ERROR", "polymux-context stopped", &[("error", &error)]);
            ExitCode::FAILURE
        }
    }
}

impl App for Service {
    const ROUTES: &'static [Route] = &[
        Route {
            method: "GET",
            pattern: "/health",
        },
        Route {
            method: "POST",
            pattern: "/tools/{name}",
        },
    ];

    async fn handle(&self, route: usize, params: Vec<String>, body: Incoming) -> Reply {
        if route == 0 {
            return status(200);
        }
        let body = read_body(body, BODY_LIMIT).await;
        let Some(call) = Fields::from_body(&body) else {
            return plain(400, "bad request");
        };
        let args = match call.get("args") {
            Some(serde_json::Value::Object(map)) => Fields(map.clone()),
            _ => Fields::default(),
        };
        let found = self
            .answer(
                &params[0],
                &args.text_or_empty("app"),
                &args.text_or_empty("query"),
                args.flag("installed"),
            )
            .await;
        match found {
            Some(text) => bytes_reply(&go_json(&json!({ "text": text }))),
            None => plain(404, "404 page not found"),
        }
    }
}

/// The operating system's name as Go spells it.
fn goos() -> &'static str {
    match env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

impl Service {
    async fn run(self: &Arc<Self>, port: &str, token: &str) -> Result<(), String> {
        if port.is_empty() || token.is_empty() {
            return Err("not started by Polymux".into());
        }
        let server = polymux_plugin_kit::bind(port, token).await?;
        server
            .serve(self.clone(), polymux_plugin_kit::shutdown())
            .await
    }

    async fn answer(&self, tool: &str, app: &str, query: &str, all: bool) -> Option<String> {
        let mut out = String::new();
        if !self.mac {
            match tool {
                "summary" | "devices" => {
                    let _ = writeln!(
                        out,
                        "This server runs on {}, which has no Mac desktop to read.",
                        goos()
                    );
                    show_devices(&mut out, &self.read.devices(false).await);
                    return Some(out);
                }
                "apps" | "windows" | "tabs" | "dialogs" | "network" => {
                    return Some(format!(
                        "This server runs on {}; only devices can be read here.",
                        goos()
                    ));
                }
                _ => return None,
            }
        }
        match tool {
            "summary" => self.summary(&mut out).await,
            "apps" => {
                if all {
                    out.push_str(&installed().join("\n"));
                } else {
                    for row in app_rows(&self.read.state().await) {
                        let _ = writeln!(
                            out,
                            "{} {}  {}  pid {}  {} windows",
                            star(row.front),
                            row.app.name,
                            row.app.app_id,
                            row.app.pid,
                            row.windows
                        );
                    }
                }
            }
            "windows" => show_windows(&mut out, &window_rows(&self.read.state().await, app)),
            "tabs" => {
                let state = self.read.state().await;
                show_tabs(&mut out, &self.read.tabs(&state, query).await, true);
            }
            "dialogs" => show_dialogs(&mut out, &self.read.dialogs(app, None, false).await),
            "devices" => show_devices(&mut out, &self.read.devices(self.mac).await),
            "network" => show_network(&mut out, &self.read.network(true).await),
            _ => return None,
        }
        if out.is_empty() {
            out.push_str("Nothing to report.");
        }
        Some(out)
    }

    /// One reading of everything: where the user is, what's open, every tab, devices and network.
    async fn summary(&self, out: &mut String) {
        let state = self.read.state().await;
        let (apps, windows) = (app_rows(&state), window_rows(&state, ""));
        let mut front = "?";
        let mut title = String::new();
        for app in &apps {
            if app.front {
                front = &app.app.name;
            }
        }
        for window in &windows {
            if window.front && !window.title.is_empty() {
                title = format!(" — {}", window.title);
            }
        }
        let _ = writeln!(out, "Front: {front}{title}");
        if let Some(idle) = self.read.idle_seconds().await {
            let _ = writeln!(
                out,
                "Input idle: {idle} s (recent input means someone is using this computer)"
            );
        }
        show_dialogs(out, &self.read.dialogs("", Some(&state), true).await);
        if !state.default_browser.is_empty() {
            let _ = writeln!(out, "Default browser: {}", state.default_browser);
        }
        let names: Vec<String> = apps
            .iter()
            .map(|a| format!("{}({})", a.app.name, a.windows))
            .collect();
        let _ = write!(out, "Apps: {}\n\nWindows:\n", names.join(", "));
        show_windows(out, &windows);
        out.push_str("\nTabs:\n");
        show_tabs(out, &self.read.tabs(&state, "").await, false);
        out.push('\n');
        show_devices(out, &self.read.devices(true).await);
        show_network(out, &self.read.network(false).await);
        warnings(out, &state);
    }
}

fn warnings(out: &mut String, state: &State) {
    for warning in &state.warnings {
        let _ = writeln!(out, "note: {warning}");
    }
}

fn star(on: bool) -> &'static str {
    if on { "*" } else { " " }
}

fn show_windows(out: &mut String, rows: &[WindowRow]) {
    for w in rows {
        let hidden = if w.onscreen { "" } else { "(hidden) " };
        let _ = writeln!(
            out,
            "{} {}  pid {}  window {}  {hidden}{}",
            star(w.front),
            w.app,
            w.pid,
            w.window_id,
            w.title
        );
    }
}

fn show_tabs(out: &mut String, windows: &[TabWindow], ids: bool) {
    if windows.is_empty() {
        out.push_str("No browser windows open.\n");
    }
    for w in windows {
        if !w.warning.is_empty() {
            let _ = writeln!(
                out,
                "{}: tab inventory may be incomplete: {}",
                w.browser, w.warning
            );
            continue;
        }
        if w.unavailable {
            let _ = writeln!(
                out,
                "{}: tabs unavailable (allow this app to control {} in System Settings → Privacy & Security → Automation)",
                w.browser, w.browser
            );
            continue;
        }
        let _ = writeln!(
            out,
            "{} window {}, {} tabs:",
            w.browser,
            w.window_id,
            w.tabs.len()
        );
        for t in &w.tabs {
            let id = if ids && !t.tab_id.is_empty() {
                format!("tab {}  ", t.tab_id)
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "  {} {id}{}  {}",
                star(t.selected == serde_json::Value::Bool(true)),
                truncate(&clean(&t.title), 90),
                truncate(&t.url, 160)
            );
        }
    }
}

fn show_dialogs(out: &mut String, reading: &DialogReading) {
    for d in &reading.dialogs {
        let app = if d.app.is_empty() { "?" } else { &d.app };
        let _ = writeln!(
            out,
            "Dialog: {app} — {} (pid {}, window {})",
            d.kind, d.pid, d.window_id
        );
    }
    if reading.status == "unavailable" {
        out.push_str("Dialogs: unavailable (cua-driver could not read the desktop)\n");
    } else if reading.status == "unknown" {
        let _ = writeln!(
            out,
            "Dialog presence unknown: 0/{} windows checked",
            reading.eligible
        );
    } else if reading.dialogs.is_empty() {
        let _ = writeln!(
            out,
            "Dialogs: none detected ({}; {}/{} windows checked; limited check)",
            reading.scope, reading.checked, reading.eligible
        );
    }
}

fn show_devices(out: &mut String, devices: &Devices) {
    for p in &devices.tailscale {
        let status = if p.is_self {
            "this computer"
        } else if p.online {
            "online"
        } else {
            "offline"
        };
        let _ = writeln!(out, "tailscale  {}  {}  {}  {status}", p.name, p.os, p.ip);
    }
    for b in &devices.bluetooth {
        let status = if b.connected {
            "connected".to_string()
        } else if b.nearby {
            format!("nearby rssi {}", b.rssi)
        } else {
            "paired, not in range".to_string()
        };
        let _ = writeln!(out, "bluetooth  {}  {}  {status}", b.name, b.kind);
    }
    for x in &devices.displays {
        let _ = writeln!(out, "display    {}  {}", x.name, x.resolution);
    }
}

fn show_network(out: &mut String, n: &Network) {
    let ssid = if n.ssid.is_empty() {
        "Wi-Fi name not read"
    } else {
        &n.ssid
    };
    let ip = if n.ip.is_empty() { "none" } else { &n.ip };
    let hotspot = if n.iphone_hotspot {
        "  (iPhone hotspot)"
    } else {
        ""
    };
    let _ = writeln!(out, "network    {}: {ssid}  ip {ip}{hotspot}", n.interface);
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(limit).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests;
