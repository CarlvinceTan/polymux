//! Sending through Messages with AppleScript, always over iMessage and never as SMS. Values reach the script as
//! arguments, never spliced into its source. A stub records each call instead, for tests.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Who a send goes to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Target {
    /// A person, by phone number or email.
    Handle(String),
    /// A group chat, by its GUID in `chat.db`.
    Chat(String),
}

/// One send.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Item {
    Text(String),
    File(PathBuf),
}

pub trait Sender: Send + Sync {
    fn send(&self, target: &Target, item: &Item) -> Result<(), String>;
}

/// The chat id AppleScript takes for a group: macOS 14 and later name group chats `any;+;…`, earlier ones
/// `iMessage;+;…`.
pub fn chat_id(guid: &str, major: u32) -> String {
    let suffix = guid.split_once(";+;").map_or(guid, |(_, rest)| rest);
    let prefix = if major >= 14 { "any" } else { "iMessage" };
    format!("{prefix};+;{suffix}")
}

/// The script for a send, by target and macOS version. `item 1 of argv` is the recipient, `item 2` the text or
/// file path.
pub fn script(target: &Target, item: &Item, major: u32) -> String {
    let what = match item {
        Item::Text(_) => "item 2 of argv",
        Item::File(_) => "(POSIX file (item 2 of argv))",
    };
    match target {
        Target::Chat(_) => format!(
            "on run argv\n  tell application \"Messages\"\n    send {what} to chat id (item 1 of argv)\n  end tell\nend run\n"
        ),
        // Big Sur renamed `buddy` to `participant` and `service` to `account`.
        Target::Handle(_) if major >= 11 => format!(
            "on run argv\n  tell application \"Messages\"\n    set imessage to 1st account whose service type = iMessage\n    send {what} to participant (item 1 of argv) of imessage\n  end tell\nend run\n"
        ),
        Target::Handle(_) => format!(
            "on run argv\n  tell application \"Messages\"\n    set imessage to 1st service whose service type = iMessage\n    send {what} to buddy (item 1 of argv) of imessage\n  end tell\nend run\n"
        ),
    }
}

/// The recipient argument for a target.
pub fn recipient(target: &Target, major: u32) -> String {
    match target {
        Target::Handle(handle) => handle.clone(),
        Target::Chat(guid) => chat_id(guid, major),
    }
}

/// Sends with `osascript`.
pub struct AppleScript {
    pub major: u32,
}

impl Sender for AppleScript {
    fn send(&self, target: &Target, item: &Item) -> Result<(), String> {
        let value = match item {
            Item::Text(text) => text.clone(),
            Item::File(path) => path.to_string_lossy().into_owned(),
        };
        let output = std::process::Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(script(target, item, self.major))
            .arg(recipient(target, self.major))
            .arg(value)
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }
}

/// Records each send as a JSON line with its script, instead of sending.
pub struct Record {
    pub file: PathBuf,
    pub major: u32,
}

impl Sender for Record {
    fn send(&self, target: &Target, item: &Item) -> Result<(), String> {
        use std::io::Write;
        let (kind, value) = match item {
            Item::Text(text) => ("text", text.clone()),
            Item::File(path) => ("file", path.to_string_lossy().into_owned()),
        };
        let line = serde_json::json!({
            "recipient": recipient(target, self.major),
            "kind": kind,
            "value": value,
            "script": script(target, item, self.major),
        });
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)
            .map_err(|error| error.to_string())?;
        writeln!(file, "{line}").map_err(|error| error.to_string())
    }
}

/// How long to wait before a send, so replies come at a person's pace: a second and a half, plus a little per
/// character, at most eight seconds.
pub fn pause(item: &Item) -> Duration {
    let chars = match item {
        Item::Text(text) => text.chars().count() as u64,
        Item::File(_) => 40,
    };
    Duration::from_millis((1_500 + chars * 25).min(8_000))
}

/// The sends left today, kept in a file so a restart doesn't reset it.
pub struct Cap {
    file: PathBuf,
    pub limit: u32,
}

impl Cap {
    pub fn new(file: &Path, limit: u32) -> Self {
        Self { file: file.to_path_buf(), limit }
    }

    /// Counts one send on `day`, or refuses it once the day's limit is reached.
    pub fn take(&self, day: &str) -> bool {
        let (saved, count) = std::fs::read_to_string(&self.file)
            .ok()
            .and_then(|text| {
                let (saved, count) = text.trim().split_once(' ')?;
                Some((saved.to_owned(), count.parse::<u32>().ok()?))
            })
            .unwrap_or_default();
        let count = if saved == day { count } else { 0 };
        if count >= self.limit {
            return false;
        }
        let _ = std::fs::write(&self.file, format!("{day} {}\n", count + 1));
        true
    }

    pub fn used(&self, day: &str) -> u32 {
        std::fs::read_to_string(&self.file)
            .ok()
            .and_then(|text| {
                let (saved, count) = text.trim().split_once(' ')?;
                (saved == day).then(|| count.parse().ok()).flatten()
            })
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_split_by_version_and_never_name_sms() {
        let person = Target::Handle("+15550001111".into());
        let group = Target::Chat("iMessage;+;chat123".into());
        let text = Item::Text("hi\" & do shell script \"x".into());
        assert!(script(&person, &text, 15).contains("participant (item 1 of argv) of imessage"));
        assert!(script(&person, &text, 10).contains("buddy (item 1 of argv) of imessage"));
        assert!(script(&group, &text, 15).contains("chat id (item 1 of argv)"));
        assert!(script(&person, &Item::File("/tmp/a.png".into()), 15).contains("POSIX file (item 2 of argv)"));
        for major in [10, 11, 13, 14, 26] {
            for target in [&person, &group] {
                let source = script(target, &text, major);
                assert!(!source.contains("SMS") && !source.contains("do shell script"), "values stay out of the source");
            }
        }
        assert_eq!(recipient(&group, 14), "any;+;chat123");
        assert_eq!(recipient(&group, 13), "iMessage;+;chat123");
        assert_eq!(chat_id("any;+;chat9", 12), "iMessage;+;chat9");
    }

    #[test]
    fn replies_come_at_a_human_pace() {
        assert_eq!(pause(&Item::Text("ok".into())), Duration::from_millis(1_550));
        assert_eq!(pause(&Item::Text("x".repeat(10_000))), Duration::from_secs(8));
    }

    #[test]
    fn the_daily_cap_holds_across_restarts_and_resets_each_day() {
        let file = std::env::temp_dir().join(format!("polymux-imessage-cap-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let cap = Cap::new(&file, 2);
        assert!(cap.take("2026-12-26") && cap.take("2026-12-26"));
        assert!(!Cap::new(&file, 2).take("2026-12-26"), "a restart keeps the count");
        assert_eq!(cap.used("2026-12-26"), 2);
        assert!(cap.take("2026-12-27"), "a new day starts over");
        let _ = std::fs::remove_file(&file);
    }
}
