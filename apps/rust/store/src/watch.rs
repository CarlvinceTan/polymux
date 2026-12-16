//! HTTP content watches: the due-poll query and the reading that keeps a quiet
//! baseline, matching Go's `store/watch.go`.
use crate::{JournalError, Store};
use ring::digest::{SHA256, digest};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

const WATCH_LIMIT: usize = 1 << 20;
const CHANGE_LIMIT: usize = 1800;

/// One active routine whose watch is due, as `DueWatches` returns it.
#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DueWatch {
    pub at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_at: Option<String>,
    pub interval_seconds: i64,
    pub status: String,
    pub created_at: String,
    pub id: String,
    #[serde(rename = "agentID")]
    pub agent_id: String,
    pub trigger: String,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub crons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch: Option<DueWatchData>,
}

#[derive(Default, Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DueWatchData {
    pub url: String,
    #[serde(rename = "jsonPointers", skip_serializing_if = "Option::is_none")]
    pub pointers: Option<Vec<String>>,
}

impl Store {
    /// Port of Go's `Store.DueWatches`: at most 32 active watches whose next
    /// check is due, oldest first.
    pub fn due_watches(&self, now: i64) -> Result<Vec<DueWatch>, JournalError> {
        let mut query = self.0.prepare(
            "SELECT data FROM routines WHERE next_at<=?
             AND json_type(data,'$.watch')='object' AND json_extract(data,'$.status')='active'
             ORDER BY next_at,id LIMIT 32",
        )?;
        let rows = query.query_map([now], |row| row.get::<_, String>(0))?;
        let mut items = Vec::new();
        for raw in rows {
            items.push(serde_json::from_str(&raw?).map_err(JournalError::Decode)?);
        }
        Ok(items)
    }

    /// Port of Go's `Store.CheckWatch`: persists a reading only while the
    /// selected occurrence remains active, and records the change when the
    /// content differs from the last successful reading.
    pub fn check_watch(
        &mut self,
        selected: &DueWatch,
        content: Option<&str>,
        error: Option<&str>,
        now: i64,
    ) -> Result<(), JournalError> {
        if let Some(content) = content
            && content.len() > WATCH_LIMIT
        {
            return Err(JournalError::Encode);
        }
        let tx = self.0.transaction()?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT data FROM routines WHERE agent_id=? AND id=?",
                params![selected.agent_id, selected.id],
                |row| row.get(0),
            )
            .optional()?;
        let mut r: DueWatch = serde_json::from_str(raw.as_deref().ok_or(JournalError::InvalidRun)?)
            .map_err(JournalError::Decode)?;
        if r.status != "active" || r.watch.is_none() || r.next_at != selected.next_at {
            return Ok(());
        }
        let (fingerprint, previous): (String, String) = tx.query_row(
            "SELECT fingerprint,content FROM routine_watches WHERE routine_id=?",
            [&r.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let checked = crate::schedule::rfc3339(now);
        match content {
            Some(content) => {
                let hash = hex(digest(&SHA256, content.as_bytes()).as_ref());
                if !fingerprint.is_empty() && fingerprint != hash {
                    let detail = watch_change(&previous, content);
                    tx.execute(
                        "UPDATE routine_watches SET pending=?,changed_at=? WHERE routine_id=?",
                        params![detail, now, r.id],
                    )?;
                }
                tx.execute(
                    "UPDATE routine_watches SET fingerprint=?,content=?,checked_at=?,error='' WHERE routine_id=?",
                    params![hash, content, checked, r.id],
                )?;
            }
            None => {
                let detail = bounded_text(error.unwrap_or_default());
                tx.execute(
                    "UPDATE routine_watches SET checked_at=?,error=? WHERE routine_id=?",
                    params![checked, detail, r.id],
                )?;
            }
        }
        let next = r.interval_seconds;
        r.next_at = Some(crate::schedule::rfc3339(now + next));
        let data = crate::journal::encoded(&r)?;
        tx.execute(
            "UPDATE routines SET next_at=?,data=? WHERE id=?",
            params![now + next, data, r.id],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Port of Go's `watchChange`: the shared prefix minus 256 bytes, then both
/// sides bounded to 1800 bytes each.
fn watch_change(before: &str, after: &str) -> String {
    let (before, after) = (before.as_bytes(), after.as_bytes());
    let mut start = 0;
    while start < before.len() && start < after.len() && before[start] == after[start] {
        start += 1;
    }
    start = start.saturating_sub(256);
    while start > 0
        && (!runestart(before[start]) || (start < after.len() && !runestart(after[start])))
    {
        start -= 1;
    }
    format!(
        "Previously: {}\nNow: {}",
        bounded(&before[start..], CHANGE_LIMIT),
        bounded(&after[start.min(after.len())..], CHANGE_LIMIT)
    )
}

fn bounded(bytes: &[u8], limit: usize) -> String {
    let cut = bytes.len().min(limit);
    let text = String::from_utf8_lossy(&bytes[..cut]);
    text.trim_end_matches('\u{fffd}').to_owned()
}

fn bounded_text(text: &str) -> String {
    if text.len() <= 256 {
        return text.to_owned();
    }
    let mut end = 256;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn runestart(byte: u8) -> bool {
    byte & 0xC0 != 0x80
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_diff_reports_the_shared_prefix() {
        let text = watch_change(
            r#"{"price":100,"name":"plum"}"#,
            r#"{"price":80,"name":"plum"}"#,
        );
        assert_eq!(
            text,
            "Previously: {\"price\":100,\"name\":\"plum\"}\nNow: {\"price\":80,\"name\":\"plum\"}"
        );
        assert_eq!(watch_change("", "x"), "Previously: \nNow: x");
    }

    #[test]
    fn change_diff_truncates_on_a_character_boundary() {
        let before = format!("\"{}\"", "é".repeat(2000));
        let text = watch_change(&before, &before);
        assert!(text.len() <= "Previously: ".len() + CHANGE_LIMIT + "\nNow: ".len() + CHANGE_LIMIT);
        assert!(text.ends_with('"'));
    }

    #[test]
    fn check_watch_keeps_a_quiet_baseline() {
        let mut store = store();
        seed(&store, "watch", 900);
        let due = store.due_watches(1000).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].agent_id, "a");
        // First reading only records the baseline.
        store
            .check_watch(&due[0], Some(r#"{"price":100}"#), None, 20)
            .unwrap();
        let pending: String = store
            .0
            .query_row(
                "SELECT pending FROM routine_watches WHERE routine_id='watch'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(pending.is_empty());
        // An unchanged reading stays quiet.
        let due = store.due_watches(1000).unwrap();
        store
            .check_watch(&due[0], Some(r#"{"price":100}"#), None, 40)
            .unwrap();
        let pending: String = store
            .0
            .query_row(
                "SELECT pending FROM routine_watches WHERE routine_id='watch'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(pending.is_empty());
        // A changed reading queues the diff.
        let due = store.due_watches(1000).unwrap();
        store
            .check_watch(&due[0], Some(r#"{"price":80}"#), None, 60)
            .unwrap();
        let (pending, changed): (String, i64) = store
            .0
            .query_row(
                "SELECT pending,changed_at FROM routine_watches WHERE routine_id='watch'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(pending.contains("100") && pending.contains("80"));
        assert_eq!(changed, 60);
    }

    #[test]
    fn check_watch_skips_a_stale_or_paused_routine() {
        let mut store = store();
        seed(&store, "watch", 900);
        let mut due = store.due_watches(10).unwrap();
        due[0].next_at = Some("2999-01-01T00:00:00Z".to_owned());
        store.check_watch(&due[0], Some("x"), None, 20).unwrap();
        let checked: String = store
            .0
            .query_row(
                "SELECT checked_at FROM routine_watches WHERE routine_id='watch'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(checked.is_empty());
    }

    #[test]
    fn due_watches_skips_non_active_and_plain_routines() {
        let store = store();
        seed(&store, "watch", 900);
        seed(&store, "paused", 900);
        store
            .0
            .execute(
                "UPDATE routines SET data=json_set(data,'$.status','paused') WHERE id='paused'",
                [],
            )
            .unwrap();
        assert_eq!(store.due_watches(10).unwrap().len(), 1);
    }

    fn store() -> Store {
        let store = Store::new(rusqlite::Connection::open_in_memory().unwrap());
        store
            .0
            .execute_batch(
                "CREATE TABLE routines(id TEXT PRIMARY KEY,agent_id TEXT NOT NULL,next_at INTEGER,data TEXT NOT NULL);
                 CREATE TABLE routine_watches(routine_id TEXT PRIMARY KEY,fingerprint TEXT NOT NULL DEFAULT '',
                    content TEXT NOT NULL DEFAULT '',pending TEXT NOT NULL DEFAULT '',changed_at INTEGER,
                    checked_at TEXT NOT NULL DEFAULT '',error TEXT NOT NULL DEFAULT '');",
            )
            .unwrap();
        store
    }

    fn seed(store: &Store, id: &str, interval: i64) {
        let at = crate::schedule::rfc3339(0);
        let data = format!(
            r#"{{"at":"{at}","nextAt":"{at}","intervalSeconds":{interval},"status":"active","createdAt":"{at}","id":"{id}","agentID":"a","trigger":"watch","prompt":"Watch it.","watch":{{"url":"https://a.b"}}}}"#
        );
        store
            .0
            .execute(
                "INSERT INTO routines(id,agent_id,next_at,data) VALUES(?,'a',5,?)",
                params![id, data],
            )
            .unwrap();
        store
            .0
            .execute("INSERT INTO routine_watches(routine_id) VALUES(?)", [id])
            .unwrap();
    }
}
