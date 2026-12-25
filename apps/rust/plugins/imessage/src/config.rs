//! The owner's files in the plugin's data folder, read strictly and again whenever they change.
//!
//! `allowlist.json`: `{"handles": ["+15550001111", "friend@example.com"], "bots": {"Alpha": ["friend@example.com"]}}`.
//! Only these handles' messages are ever read, so a handle must be listed before it can pair. `bots` is optional: a
//! bot named there (by name or id) talks only to the handles listed under it; any other bot to every listed handle.
//!
//! The daily cap is the manifest setting `daily-cap`, which Polymux saves in the file `POLYMUX_PLUGIN_SETTINGS` names
//! and restarts the service on a change. A value outside 1 to 5000 leaves the default.

use crate::reader::normalise;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const DAILY_CAP: u32 = 200;
const MAX_HANDLES: usize = 256;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Allowlist {
    pub handles: Vec<String>,
    /// Bot name or id, lower case, to the handles it may talk to.
    pub bots: BTreeMap<String, Vec<String>>,
}

impl Allowlist {
    pub fn allows(&self, handle: &str) -> bool {
        self.handles.contains(&normalise(handle))
    }

    /// Whether `handle` may talk to the bot with this id and name.
    pub fn allows_bot(&self, handle: &str, id: &str, name: &str) -> bool {
        let handle = normalise(handle);
        for key in [id.to_lowercase(), name.to_lowercase()] {
            if let Some(list) = self.bots.get(&key) {
                return list.contains(&handle);
            }
        }
        self.handles.contains(&handle)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowFile {
    handles: Vec<String>,
    #[serde(default)]
    bots: BTreeMap<String, Vec<String>>,
}

fn handle(raw: &str) -> Result<String, String> {
    let handle = normalise(raw);
    let phone = handle.len() >= 4 && handle.len() <= 20 && handle.trim_start_matches('+').bytes().all(|b| b.is_ascii_digit());
    let email = handle.len() <= 254
        && handle.split_once('@').is_some_and(|(user, host)| !user.is_empty() && host.contains('.') && !host.starts_with('.'))
        && !handle.contains(char::is_whitespace);
    if phone || email {
        Ok(handle)
    } else {
        Err(format!("not a phone number or email: {raw:?}"))
    }
}

/// Parses `allowlist.json`; anything unexpected is an error, never a partial list.
pub fn parse_allowlist(text: &str) -> Result<Allowlist, String> {
    let file: AllowFile = serde_json::from_str(text).map_err(|error| error.to_string())?;
    if file.handles.len() > MAX_HANDLES {
        return Err(format!("at most {MAX_HANDLES} handles"));
    }
    let mut handles = Vec::new();
    for raw in &file.handles {
        let handle = handle(raw)?;
        if !handles.contains(&handle) {
            handles.push(handle);
        }
    }
    let mut bots = BTreeMap::new();
    for (bot, list) in file.bots {
        let key = bot.trim().to_lowercase();
        if key.is_empty() || key.len() > 128 || bots.contains_key(&key) {
            return Err(format!("bad or repeated bot name: {bot:?}"));
        }
        let mut allowed = Vec::new();
        for raw in &list {
            let handle = handle(raw)?;
            if !handles.contains(&handle) {
                return Err(format!("{raw:?} under {bot:?} isn't in handles"));
            }
            allowed.push(handle);
        }
        bots.insert(key, allowed);
    }
    Ok(Allowlist { handles, bots })
}

/// Reads `daily-cap` from the settings Polymux keeps for the plugin.
pub fn parse_settings(text: &str) -> Result<u32, String> {
    let file: serde_json::Map<String, serde_json::Value> = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let Some(value) = file.get("daily-cap") else { return Ok(DAILY_CAP) };
    match value.as_str().and_then(|text| text.trim().parse::<u32>().ok()) {
        Some(cap) if (1..=5000).contains(&cap) => Ok(cap),
        _ => Err(format!("daily-cap {value} isn't a number from 1 to 5000")),
    }
}

/// One file, reread when its modification time changes. A file that doesn't parse counts as empty, so a mistake
/// never leaves a handle allowed.
pub struct Watched<T> {
    path: PathBuf,
    seen: Option<Option<SystemTime>>,
    pub value: T,
    /// Why the file last failed to parse, until it parses again.
    pub error: Option<String>,
    parse: fn(&str) -> Result<T, String>,
    empty: T,
}

impl<T: Clone> Watched<T> {
    pub fn new(path: &Path, empty: T, parse: fn(&str) -> Result<T, String>) -> Self {
        Self { path: path.to_path_buf(), seen: None, value: empty.clone(), error: None, parse, empty }
    }

    /// Rereads the file if it changed. Returns an error to log when it no longer parses.
    pub fn refresh(&mut self) -> Result<bool, String> {
        let stamp = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        if self.seen == Some(stamp) {
            return Ok(false);
        }
        self.seen = Some(stamp);
        let Some(_) = stamp else {
            self.value = self.empty.clone();
            self.error = None;
            return Ok(true);
        };
        let parsed = std::fs::read_to_string(&self.path)
            .map_err(|error| error.to_string())
            .and_then(|text| (self.parse)(&text));
        match parsed {
            Ok(value) => {
                self.value = value;
                self.error = None;
                Ok(true)
            }
            Err(error) => {
                self.value = self.empty.clone();
                let error = format!("{}: {error}", self.path.display());
                self.error = Some(error.clone());
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_allowlist_is_validated_strictly() {
        let list = parse_allowlist(r#"{"handles": ["+1 (555) 000-1111", "Friend@Example.com"], "bots": {"Alpha": ["friend@example.com"]}}"#).unwrap();
        assert_eq!(list.handles, ["+15550001111", "friend@example.com"]);
        assert!(list.allows("+15550001111") && !list.allows("+15559998888"));
        assert!(list.allows_bot("friend@example.com", "a1", "Alpha"));
        assert!(!list.allows_bot("+15550001111", "a1", "Alpha"), "Alpha talks only to its own list");
        assert!(list.allows_bot("+15550001111", "b1", "Beta"));
        for bad in [
            r#"{"handles": ["+15550001111"], "extra": 1}"#,
            r#"{"handles": ["not a handle"]}"#,
            r#"{"handles": ["+15550001111"], "bots": {"Alpha": ["other@example.com"]}}"#,
            r#"{"handles": ["+15550001111"], "bots": {"Alpha": [], "alpha": []}}"#,
            r#"{"bots": {}}"#,
            "[]",
        ] {
            assert!(parse_allowlist(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_settings("{}"), Ok(DAILY_CAP));
        assert_eq!(parse_settings(r#"{"daily-cap": "50"}"#), Ok(50));
        assert!(parse_settings(r#"{"daily-cap": "0"}"#).is_err() && parse_settings(r#"{"daily-cap": "many"}"#).is_err());
    }

    #[test]
    fn a_change_is_picked_up_and_a_broken_file_allows_no_one() {
        let path = std::env::temp_dir().join(format!("polymux-imessage-allow-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut watched = Watched::new(&path, Allowlist::default(), parse_allowlist);
        assert_eq!(watched.refresh(), Ok(true));
        assert!(watched.value.handles.is_empty(), "no file, no handles");
        std::fs::write(&path, r#"{"handles": ["+15550001111"]}"#).unwrap();
        assert_eq!(watched.refresh(), Ok(true));
        assert_eq!(watched.refresh(), Ok(false), "unchanged");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, r#"{"handles": [}"#).unwrap();
        assert!(watched.refresh().is_err());
        assert!(watched.value.handles.is_empty());
        assert_eq!(watched.refresh(), Ok(false));
        assert!(watched.error.is_some(), "an unchanged broken file still reports why");
        let _ = std::fs::remove_file(&path);
    }
}
