//! The readings behind each tool. Everything here only reads: nothing is launched, activated or
//! focused. Windows come from CoreGraphics, apps from AppKit, tabs from each browser's scripting
//! dictionary (only browsers already running are asked).

use polymux_plugin_kit::json::go_json;
use polymux_plugin_kit::proc;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

const STATE_SCRIPT: &str = include_str!("../../../../../plugins/context/state.jxa.js");
const TABS_SCRIPT: &str = include_str!("../../../../../plugins/context/tabs.jxa.js");

const CHROMIUM: &[&str] = &[
    "net.imput.helium",
    "com.google.chrome",
    "com.google.chrome.canary",
    "com.brave.browser",
    "com.microsoft.edgemac",
    "com.vivaldi.vivaldi",
    "company.thebrowser.browser",
    "org.chromium.chromium",
];
const SAFARI: &[&str] = &["com.apple.safari", "com.apple.safaritechnologypreview"];
const PROMPT_OWNERS: &[&str] = &[
    "securityagent",
    "usernotificationcenter",
    "coreservicesuiagent",
    "universalaccessauthwarn",
    "openandsavepanelservice",
    "coreauthd",
    "localauthenticationremoteservice",
    "screencapturekit picker",
];
const DIALOG_ROLES: &[&str] = &["AXSheet", "AXDialog", "AXSystemDialog"];

pub type Run = Arc<
    dyn Fn(Duration, String, Vec<String>) -> Pin<Box<dyn Future<Output = String> + Send>>
        + Send
        + Sync,
>;

/// Runs real commands.
pub fn exec_run() -> Run {
    Arc::new(|wait, name, args| {
        Box::pin(async move { proc::stdout_text(&name, &args, wait).await })
    })
}

/// Runs the commands a reading needs; tests swap `run`.
pub struct Reader {
    pub run: Run,
    pub driver: String,
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct App {
    pub name: String,
    pub app_id: String,
    pub pid: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Surface {
    pub window_id: String,
    pub title: String,
    pub onscreen: bool,
    pub app_id: String,
    pub pid: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Active {
    pub pid: i64,
    pub window_id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct State {
    pub active: Active,
    pub default_browser: String,
    pub apps: BTreeMap<String, App>,
    pub surfaces: Vec<Surface>,
    #[serde(rename = "_warnings")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Tab {
    pub title: String,
    pub url: String,
    pub tab_id: String,
    pub selected: Value,
}

#[derive(Debug, Clone, Default)]
pub struct TabWindow {
    pub browser: String,
    pub window_id: String,
    pub tabs: Vec<Tab>,
    pub unavailable: bool,
    pub warning: String,
}

#[derive(Debug, Clone)]
pub struct Peer {
    pub name: String,
    pub os: String,
    pub online: bool,
    pub is_self: bool,
    pub ip: String,
}

#[derive(Debug, Clone)]
pub struct Bluetooth {
    pub name: String,
    pub connected: bool,
    pub kind: String,
    pub nearby: bool,
    pub rssi: String,
}

#[derive(Debug, Clone)]
pub struct Display {
    pub name: String,
    pub resolution: String,
}

#[derive(Debug, Clone, Default)]
pub struct Devices {
    pub tailscale: Vec<Peer>,
    pub bluetooth: Vec<Bluetooth>,
    pub displays: Vec<Display>,
}

#[derive(Debug, Clone, Default)]
pub struct Network {
    pub interface: String,
    pub ip: String,
    pub iphone_hotspot: bool,
    pub ssid: String,
}

#[derive(Debug, Clone)]
pub struct AppRow {
    pub app: App,
    pub windows: usize,
    pub front: bool,
}

#[derive(Debug, Clone)]
pub struct WindowRow {
    pub app: String,
    pub pid: i64,
    pub window_id: String,
    pub title: String,
    pub onscreen: bool,
    pub front: bool,
}

#[derive(Debug, Clone)]
pub struct Dialog {
    pub app: String,
    pub pid: i64,
    pub window_id: String,
    pub kind: String,
}

#[derive(Debug, Clone, Default)]
pub struct DialogReading {
    pub scope: String,
    pub checked: usize,
    pub eligible: usize,
    pub status: String,
    pub dialogs: Vec<Dialog>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct DriverWindow {
    app_name: String,
    pid: i64,
    window_id: i64,
    is_on_screen: bool,
    layer: i64,
    z_index: i64,
}

impl Reader {
    pub async fn state(&self) -> State {
        let args = strings(&["-l", "JavaScript", "-e"]);
        let args = [args, vec![STATE_SCRIPT.to_string()]].concat();
        let out = (self.run)(Duration::from_secs(20), "osascript".into(), args).await;
        serde_json::from_str(&out).unwrap_or_default()
    }

    pub async fn tabs(&self, state: &State, query: &str) -> Vec<TabWindow> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Read {
            warnings: Vec<String>,
            windows: Vec<ReadWindow>,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct ReadWindow {
            window_id: String,
            tabs: Vec<Tab>,
        }
        let mut out = Vec::new();
        for app in sorted_apps(state) {
            let id = app.app_id.to_lowercase();
            let schema = if CHROMIUM.contains(&id.as_str()) {
                "chromium"
            } else if SAFARI.contains(&id.as_str()) {
                "safari"
            } else {
                continue;
            };
            let mut args = strings(&["-l", "JavaScript", "-e"]);
            args.extend([
                TABS_SCRIPT.to_string(),
                app.app_id.clone(),
                schema.to_string(),
            ]);
            let raw = (self.run)(Duration::from_secs(20), "osascript".into(), args).await;
            let Ok(read) = serde_json::from_str::<Read>(&raw) else {
                out.push(TabWindow {
                    browser: app.name.clone(),
                    unavailable: true,
                    ..TabWindow::default()
                });
                continue;
            };
            if !read.warnings.is_empty() {
                out.push(TabWindow {
                    browser: app.name.clone(),
                    warning: read.warnings.join("; "),
                    ..TabWindow::default()
                });
            }
            let needle = query.to_lowercase();
            for window in read.windows {
                let rows: Vec<Tab> = window
                    .tabs
                    .into_iter()
                    .filter(|tab| {
                        query.is_empty()
                            || format!("{} {}", tab.title, tab.url)
                                .to_lowercase()
                                .contains(&needle)
                    })
                    .collect();
                if !rows.is_empty() || query.is_empty() {
                    out.push(TabWindow {
                        browser: app.name.clone(),
                        window_id: window.window_id,
                        tabs: rows,
                        ..TabWindow::default()
                    });
                }
            }
        }
        out
    }

    pub async fn devices(&self, mac: bool) -> Devices {
        let mut devices = Devices::default();
        let status = self.go(20, &tailscale_cli(), &["status", "--json"]).await;
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Node {
            #[serde(rename = "HostName")]
            host_name: String,
            #[serde(rename = "OS")]
            os: String,
            #[serde(rename = "Online")]
            online: bool,
            #[serde(rename = "TailscaleIPs")]
            ips: Vec<String>,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Status {
            #[serde(rename = "Self")]
            node: Option<Node>,
            #[serde(rename = "Peer")]
            peers: Option<BTreeMap<String, Node>>,
        }
        if let Ok(status) = serde_json::from_str::<Status>(&status) {
            if let Some(node) = status.node {
                devices.tailscale.push(Peer {
                    name: node.host_name,
                    os: node.os,
                    online: true,
                    is_self: true,
                    ip: node.ips.into_iter().next().unwrap_or_default(),
                });
            }
            for (_, node) in status.peers.unwrap_or_default() {
                devices.tailscale.push(Peer {
                    name: node.host_name,
                    os: node.os,
                    online: node.online,
                    is_self: false,
                    ip: node.ips.into_iter().next().unwrap_or_default(),
                });
            }
        }
        if !mac {
            return devices;
        }
        let profile = self
            .go(
                30,
                "system_profiler",
                &["-json", "SPBluetoothDataType", "SPDisplaysDataType"],
            )
            .await;
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Profile {
            #[serde(rename = "SPBluetoothDataType")]
            bluetooth: Vec<Map<String, Value>>,
            #[serde(rename = "SPDisplaysDataType")]
            displays: Vec<Gpu>,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Gpu {
            spdisplays_ndrvs: Vec<Screen>,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Screen {
            _name: String,
            _spdisplays_resolution: String,
        }
        if let Ok(profile) = serde_json::from_str::<Profile>(&profile) {
            for controller in &profile.bluetooth {
                for (key, connected) in
                    [("device_connected", true), ("device_not_connected", false)]
                {
                    let entries: Vec<BTreeMap<String, Map<String, Value>>> = controller
                        .get(key)
                        .and_then(|value| serde_json::from_value(value.clone()).ok())
                        .unwrap_or_default();
                    for entry in entries {
                        for (name, props) in entry {
                            let rssi = text(props.get("device_rssi"));
                            devices.bluetooth.push(Bluetooth {
                                name,
                                connected,
                                kind: text(props.get("device_minorType")),
                                nearby: !rssi.is_empty(),
                                rssi,
                            });
                        }
                    }
                }
            }
            for gpu in profile.displays {
                for screen in gpu.spdisplays_ndrvs {
                    devices.displays.push(Display {
                        name: screen._name,
                        resolution: screen._spdisplays_resolution,
                    });
                }
            }
        }
        devices
    }

    pub async fn network(&self, full: bool) -> Network {
        let mut interface = "en0".to_string();
        for line in self
            .go(20, "route", &["-n", "get", "default"])
            .await
            .split('\n')
        {
            if let Some(name) = line.trim().strip_prefix("interface:") {
                interface = name.trim().to_string();
                break;
            }
        }
        let ip = self
            .go(20, "ipconfig", &["getifaddr", &interface])
            .await
            .trim()
            .to_string();
        let mut network = Network {
            iphone_hotspot: ip.starts_with("172.20.10."),
            interface,
            ip,
            ssid: String::new(),
        };
        if full {
            #[derive(Deserialize, Default)]
            #[serde(default)]
            struct Profile {
                #[serde(rename = "SPAirPortDataType")]
                airport: Vec<Card>,
            }
            #[derive(Deserialize, Default)]
            #[serde(default)]
            struct Card {
                spairport_airport_interfaces: Vec<Wifi>,
            }
            #[derive(Deserialize, Default)]
            #[serde(default)]
            struct Wifi {
                spairport_current_network_information: Option<Joined>,
            }
            #[derive(Deserialize, Default)]
            #[serde(default)]
            struct Joined {
                _name: String,
            }
            let raw = self
                .go(30, "system_profiler", &["-json", "SPAirPortDataType"])
                .await;
            if let Ok(profile) = serde_json::from_str::<Profile>(&raw)
                && let Some(card) = profile.airport.first()
            {
                for wifi in &card.spairport_airport_interfaces {
                    if let Some(joined) = &wifi.spairport_current_network_information
                        && !joined._name.is_empty()
                    {
                        network.ssid = joined._name.clone();
                        break;
                    }
                }
            }
        }
        network
    }

    async fn go(&self, seconds: u64, name: &str, args: &[&str]) -> String {
        (self.run)(Duration::from_secs(seconds), name.into(), strings(args)).await
    }

    async fn driver_call(
        &self,
        tool: &str,
        params: Value,
        deadline: Instant,
    ) -> Map<String, Value> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || self.driver.is_empty() {
            return Map::new();
        }
        let args = vec![
            "call".to_string(),
            tool.to_string(),
            go_json(&params),
            "--json".to_string(),
        ];
        let out = (self.run)(
            remaining.min(Duration::from_secs(2)),
            self.driver.clone(),
            args,
        )
        .await;
        match serde_json::from_str(&out) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        }
    }

    /// Reports native sheets and prompts through cua-driver. It only says one is there: never its
    /// text, controls or a screenshot.
    pub async fn dialogs(
        &self,
        filter: &str,
        front: Option<&State>,
        summary: bool,
    ) -> DialogReading {
        let deadline = Instant::now() + Duration::from_secs(3);
        let scope = if !filter.is_empty() {
            filter
        } else if summary {
            "front app"
        } else {
            "visible windows"
        };
        let mut reading = DialogReading {
            scope: scope.into(),
            status: "unavailable".into(),
            ..DialogReading::default()
        };
        let listed = self.driver_call("list_windows", json!({}), deadline).await;
        let Some(listed) = listed.get("windows") else {
            return reading;
        };
        let Ok(windows) = serde_json::from_value::<Option<Vec<DriverWindow>>>(listed.clone())
        else {
            return reading;
        };
        let needle = filter.to_lowercase();
        let mut visible: Vec<DriverWindow> = windows
            .unwrap_or_default()
            .into_iter()
            .filter(|w| {
                w.is_on_screen
                    && w.layer == 0
                    && w.pid != 0
                    && w.window_id != 0
                    && (filter.is_empty() || w.app_name.to_lowercase().contains(&needle))
            })
            .collect();
        visible.sort_by_key(|w| std::cmp::Reverse(w.z_index));
        reading.status = "limited".into();
        for w in &visible {
            if PROMPT_OWNERS.contains(&w.app_name.to_lowercase().as_str()) {
                reading.dialogs.push(Dialog {
                    app: w.app_name.clone(),
                    pid: w.pid,
                    window_id: w.window_id.to_string(),
                    kind: "possible system prompt".into(),
                });
            }
        }
        if let Some(front) = front {
            let rank = |w: &DriverWindow| {
                let mut n = 0;
                if w.pid != front.active.pid {
                    n += 2;
                }
                if w.window_id.to_string() != front.active.window_id {
                    n += 1;
                }
                n
            };
            visible.sort_by_key(rank);
        }
        if summary && let Some(first) = visible.first() {
            let pid = first.pid;
            visible.retain(|w| w.pid == pid);
        }
        reading.eligible = visible.len();
        let mut confirmed = std::collections::HashSet::new();
        let limit = if summary { 2 } else { 4 };
        let expect: Vec<Value> = DIALOG_ROLES
            .iter()
            .map(|role| json!({"element": {"selector": {"role": role}}}))
            .collect();
        for w in visible.iter().take(limit) {
            let params = json!({
                "pid": w.pid, "window_id": w.window_id, "include_screenshot": false,
                "timeout_ms": 0, "stable_samples": 1, "expect": expect,
            });
            let answer = self.driver_call("verify_state", params, deadline).await;
            let Some(raw) = answer.get("predicates") else {
                continue;
            };
            #[derive(Deserialize)]
            struct Predicate {
                #[serde(default)]
                status: String,
                #[serde(default)]
                index: Option<i64>,
                #[serde(default, rename = "observed_json")]
                observed: Option<Value>,
            }
            let Ok(predicates) = serde_json::from_value::<Option<Vec<Predicate>>>(raw.clone())
            else {
                continue;
            };
            let predicates = predicates.unwrap_or_default();
            let observed = |p: &Predicate| {
                p.observed
                    .as_ref()
                    .is_some_and(|v| *v != Value::String(String::new()))
            };
            if predicates
                .iter()
                .any(|p| p.status == "satisfied" || observed(p))
            {
                reading.checked += 1;
            }
            for p in &predicates {
                let Some(index) = p.index else { continue };
                if p.status != "satisfied" || index < 0 || index as usize >= DIALOG_ROLES.len() {
                    continue;
                }
                let id = w.window_id.to_string();
                confirmed.insert(id.clone());
                reading.dialogs.push(Dialog {
                    app: w.app_name.clone(),
                    pid: w.pid,
                    window_id: id,
                    kind: DIALOG_ROLES[index as usize].into(),
                });
            }
        }
        reading
            .dialogs
            .retain(|d| !(d.kind == "possible system prompt" && confirmed.contains(&d.window_id)));
        if reading.eligible > 0 && reading.checked == 0 {
            reading.status = "unknown".into();
        }
        reading
    }

    /// The time since the last keyboard or mouse input: whether someone is at this Mac.
    pub async fn idle_seconds(&self) -> Option<i64> {
        let out = self.go(10, "ioreg", &["-c", "IOHIDSystem"]).await;
        for line in out.split('\n') {
            if line.contains("HIDIdleTime") {
                let last = line.split_whitespace().next_back()?;
                return last.parse::<i64>().ok().map(|n| n / 1_000_000_000);
            }
        }
        None
    }
}

fn tailscale_cli() -> String {
    proc::which("tailscale").map_or_else(
        || "/Applications/Tailscale.app/Contents/MacOS/Tailscale".into(),
        |path| path.to_string_lossy().into_owned(),
    )
}

/// Finds cua-driver for the dialog check; without it that check reports unavailable.
pub fn driver_path() -> String {
    if let Some(path) = proc::which("cua-driver") {
        return path.to_string_lossy().into_owned();
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    [
        PathBuf::from("/Applications/CuaDriver.app/Contents/MacOS/cua-driver"),
        home.join(".local/bin/cua-driver"),
    ]
    .into_iter()
    .find(|path| path.exists())
    .map_or_else(String::new, |path| path.to_string_lossy().into_owned())
}

/// Every installed app's name, sorted ignoring case.
pub fn installed() -> Vec<String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let mut seen = std::collections::BTreeSet::new();
    for dir in [
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
        PathBuf::from("/System/Applications/Utilities"),
        home.join("Applications"),
    ] {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if let Some(name) = entry.file_name().to_string_lossy().strip_suffix(".app") {
                seen.insert(name.to_string());
            }
        }
    }
    let mut apps: Vec<String> = seen.into_iter().collect();
    apps.sort_by_key(|name| name.to_lowercase());
    apps
}

fn sorted_apps(state: &State) -> Vec<&App> {
    let mut apps: Vec<&App> = state.apps.values().collect();
    apps.sort_by_key(|app| app.name.to_lowercase());
    apps
}

pub fn app_rows(state: &State) -> Vec<AppRow> {
    let mut count: BTreeMap<i64, usize> = BTreeMap::new();
    for surface in &state.surfaces {
        *count.entry(surface.pid).or_default() += 1;
    }
    let mut rows: Vec<AppRow> = sorted_apps(state)
        .into_iter()
        .map(|app| AppRow {
            app: app.clone(),
            windows: count.get(&app.pid).copied().unwrap_or(0),
            front: app.pid == state.active.pid,
        })
        .collect();
    rows.sort_by_key(|row| !row.front);
    rows
}

pub fn window_rows(state: &State, filter: &str) -> Vec<WindowRow> {
    let names: BTreeMap<i64, &str> = state
        .apps
        .values()
        .map(|a| (a.pid, a.name.as_str()))
        .collect();
    let needle = filter.to_lowercase();
    let mut rows = Vec::new();
    for surface in &state.surfaces {
        let name = names.get(&surface.pid).copied().unwrap_or("");
        if !filter.is_empty()
            && !format!("{name} {}", surface.app_id)
                .to_lowercase()
                .contains(&needle)
        {
            continue;
        }
        rows.push(WindowRow {
            app: if name.is_empty() {
                surface.app_id.clone()
            } else {
                name.to_string()
            },
            pid: surface.pid,
            window_id: surface.window_id.clone(),
            title: clean(&surface.title),
            onscreen: surface.onscreen,
            front: surface.window_id == state.active.window_id,
        });
    }
    rows
}

/// A title without control, format and private-use characters, trimmed.
pub fn clean(title: &str) -> String {
    title
        .chars()
        .filter(|&ch| printable(ch) && !('\u{200b}'..='\u{206f}').contains(&ch))
        .collect::<String>()
        .trim()
        .to_string()
}

/// Like Go's `unicode.IsPrint`: letters, marks, numbers, punctuation, symbols and the ASCII space.
fn printable(ch: char) -> bool {
    if ch == ' ' {
        return true;
    }
    if ch.is_control() || ch.is_whitespace() {
        return false;
    }
    !matches!(ch,
        '\u{00ad}' | '\u{0600}'..='\u{0605}' | '\u{061c}' | '\u{06dd}' | '\u{070f}' | '\u{08e2}'
        | '\u{180e}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e000}'..='\u{f8ff}'
        | '\u{fdd0}'..='\u{fdef}' | '\u{fffe}' | '\u{ffff}' | '\u{e0001}' | '\u{e0020}'..='\u{e007f}'
        | '\u{f0000}'..)
}

fn text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => go_json(other),
    }
}
