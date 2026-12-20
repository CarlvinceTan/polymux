use super::*;
use std::time::Duration;

const FAKE_STATE: &str = "{\"active\":{\"app_id\":\"net.imput.helium\",\"pid\":10,\"window_id\":\"200\"},\"default_browser\":\"net.imput.helium\",\
\"apps\":{\"a\":{\"name\":\"Helium\",\"app_id\":\"net.imput.helium\",\"pid\":10},\"b\":{\"name\":\"Notes\",\"app_id\":\"com.apple.Notes\",\"pid\":20}},\
\"surfaces\":[{\"window_id\":\"200\",\"title\":\"Docs\u{200b}\",\"onscreen\":true,\"app_id\":\"net.imput.helium\",\"pid\":10},\
{\"window_id\":\"300\",\"title\":\"Shopping\",\"onscreen\":false,\"app_id\":\"com.apple.Notes\",\"pid\":20}],\"_warnings\":[\"front window frame matched several windows\"]}";

const FAKE_TABS: &str = r#"{"windows":[{"window_id":"1","tabs":[{"title":"Polymux docs","url":"https://polymux.com/docs","tab_id":"5","selected":true},
{"title":"Mail","url":"https://mail.example.com","tab_id":"6","selected":false}]}]}"#;

const FAKE_WINDOWS: &str = r#"{"windows":[{"app_name":"Helium","pid":10,"window_id":200,"is_on_screen":true,"layer":0,"z_index":5},
{"app_name":"SecurityAgent","pid":30,"window_id":400,"is_on_screen":true,"layer":0,"z_index":9}]}"#;

/// Stands in for every command the readings run.
fn fake(_wait: Duration, name: String, args: Vec<String>) -> String {
    let answer = match name.as_str() {
        "osascript" if args.len() == 4 => FAKE_STATE,
        "osascript" => FAKE_TABS,
        "ioreg" => r#"    | |   "HIDIdleTime" = 42000000000"#,
        "route" => "   route to: default\n  interface: en1\n",
        "ipconfig" => "172.20.10.4\n",
        "cua" if args[1] == "list_windows" => FAKE_WINDOWS,
        "cua" if args[1] == "verify_state" && args[2].contains(r#""pid":10"#) => {
            r#"{"predicates":[{"index":0,"status":"satisfied"},{"index":1,"status":"unsatisfied","observed_json":"[]"}]}"#
        }
        "cua" => r#"{"predicates":[{"index":0,"status":"unsatisfied","observed_json":"[]"}]}"#,
        n if n.ends_with("ailscale") => {
            r#"{"Self":{"HostName":"mini","OS":"macOS","TailscaleIPs":["100.1.1.1"]},"Peer":{"k":{"HostName":"phone","OS":"iOS","Online":true,"TailscaleIPs":["100.2.2.2"]}}}"#
        }
        "system_profiler" => {
            r#"{"SPBluetoothDataType":[{"device_connected":[{"AirPods":{"device_minorType":"Headphones","device_rssi":"-50"}}]}],
"SPDisplaysDataType":[{"spdisplays_ndrvs":[{"_name":"Studio Display","_spdisplays_resolution":"5120 x 2880"}]}]}"#
        }
        _ => "",
    };
    answer.to_string()
}

fn service(driver: &str, mac: bool) -> Service {
    let run: read::Run = Arc::new(|wait, name, args| {
        let answer = fake(wait, name, args);
        Box::pin(async move { answer })
    });
    Service {
        read: Reader {
            run,
            driver: driver.into(),
        },
        mac,
    }
}

async fn ask(s: &Service, tool: &str, app: &str, query: &str, installed: bool) -> String {
    s.answer(tool, app, query, installed)
        .await
        .expect("a known tool")
}

// The summary holds every part of a reading: front window, idle time, prompts, apps, windows,
// every tab, devices and network.
#[tokio::test]
async fn summary_reads_everything() {
    let text = ask(&service("cua", true), "summary", "", "", false).await;
    for want in [
        "Front: Helium — Docs\n",
        "Input idle: 42 s",
        "Dialog: Helium — AXSheet (pid 10, window 200)",
        "Dialog: SecurityAgent — possible system prompt",
        "Apps: Helium(1), Notes(1)",
        "* Helium  pid 10  window 200  Docs",
        "  Notes  pid 20  window 300  (hidden) Shopping",
        "Helium window 1, 2 tabs:",
        "* Polymux docs  https://polymux.com/docs",
        "  Mail  https://mail.example.com",
        "tailscale  phone  iOS  100.2.2.2  online",
        "bluetooth  AirPods  Headphones  connected",
        "display    Studio Display  5120 x 2880",
        "network    en1: Wi-Fi name not read  ip 172.20.10.4  (iPhone hotspot)",
        "note: front window frame matched several windows",
    ] {
        assert!(text.contains(want), "summary is missing {want:?}:\n{text}");
    }
}

#[tokio::test]
async fn filters() {
    let s = service("cua", true);
    let tabs = ask(&s, "tabs", "", "mail", false).await;
    assert!(
        tabs.contains("tab 6  Mail") && !tabs.contains("Polymux"),
        "tabs {tabs:?}"
    );
    let windows = ask(&s, "windows", "notes", "", false).await;
    assert!(
        windows.contains("Shopping") && !windows.contains("Docs"),
        "windows {windows:?}"
    );
    let apps = ask(&s, "apps", "", "", false).await;
    assert!(apps.starts_with("* Helium"), "apps {apps:?}");
}

#[tokio::test]
async fn without_driver_or_mac() {
    let dialogs = ask(&service("", true), "dialogs", "", "", false).await;
    assert!(dialogs.contains("unavailable"), "dialogs {dialogs:?}");
    let linux = service("", false);
    let summary = ask(&linux, "summary", "", "", false).await;
    assert!(
        summary.contains("no Mac desktop") && summary.contains("phone"),
        "linux summary {summary:?}"
    );
    let tabs = ask(&linux, "tabs", "", "", false).await;
    assert!(tabs.contains("only devices"), "linux tabs {tabs:?}");
    assert!(linux.answer("nope", "", "", false).await.is_none());
}

#[tokio::test]
async fn unknown_tools_are_not_answered_and_empty_readings_say_so() {
    assert!(
        service("", true)
            .answer("nope", "", "", false)
            .await
            .is_none()
    );
    let blank = Service {
        read: Reader {
            run: Arc::new(|_, _, _| Box::pin(async { String::new() })),
            driver: String::new(),
        },
        mac: true,
    };
    assert_eq!(
        ask(&blank, "apps", "", "", false).await,
        "Nothing to report."
    );
}

#[test]
fn clean_drops_invisible_characters() {
    assert_eq!(clean("  Docs\u{200b}\u{feff}\u{7}x\u{a0}y  "), "Docsxy");
    assert_eq!(truncate("abcdef", 3), "abc…");
    assert_eq!(truncate("abc", 3), "abc");
}
