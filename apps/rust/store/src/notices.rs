use crate::Store;
use crate::clock;
use crate::journal;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt;
use std::time::Duration;

/// One notification feed entry, serialized in Go's field order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    pub body: String,
    pub outcome: String,
    pub seq: i64,
    #[serde(rename = "conversationID")]
    pub conversation_id: String,
    #[serde(rename = "messageID")]
    pub message_id: String,
    #[serde(rename = "agentID")]
    pub agent_id: String,
    pub title: String,
    #[serde(rename = "createdAt")]
    pub created_at: String,
}

#[derive(Serialize)]
pub struct NoticePage {
    pub cursor: i64,
    pub notices: Vec<Notice>,
}

/// A push installation as the native client registers it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct PushDevice {
    pub id: String,
    pub token: String,
    pub environment: String,
    pub server: String,
    pub enabled: bool,
    pub muted: Option<Vec<String>>,
}

/// One queued push claimed for a provider attempt.
#[derive(Clone, Debug)]
pub struct Push {
    pub notice: Notice,
    pub device: PushDevice,
    /// The paired device that registered the installation; empty for older rows.
    pub pairing: String,
}

/// How one provider attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushState {
    Sent,
    Failed,
    Unknown,
    Invalid,
    Rejected,
}

impl PushState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Invalid => "invalid",
            Self::Rejected => "rejected",
        }
    }
}

/// The outcome of one provider attempt. `after` carries a Retry-After delay
/// already capped by the caller's deadline.
#[derive(Clone, Copy, Debug)]
pub struct PushResult {
    pub state: PushState,
    pub after: Option<Duration>,
}

/// A feed page that could not be read.
#[derive(Debug)]
pub enum NoticeError {
    Json,
    Db(rusqlite::Error),
}

impl fmt::Display for NoticeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NoticeError::Json => f.write_str("stored notice is invalid"),
            NoticeError::Db(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl Error for NoticeError {}

impl From<rusqlite::Error> for NoticeError {
    fn from(error: rusqlite::Error) -> Self {
        NoticeError::Db(error)
    }
}

/// A push registration the store refuses.
#[derive(Debug)]
pub enum DeviceError {
    Device,
    Db(rusqlite::Error),
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeviceError::Device => f.write_str("invalid push device"),
            DeviceError::Db(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl Error for DeviceError {}

impl From<rusqlite::Error> for DeviceError {
    fn from(error: rusqlite::Error) -> Self {
        DeviceError::Db(error)
    }
}

/// The first attempt plus one retry; an ambiguous send is never replayed.
const PUSH_ATTEMPTS: i64 = 2;

fn hex_length(token: &str) -> Option<usize> {
    if !token.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    };
    let mut length = 0;
    let bytes = token.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let (high, low) = (nibble(bytes[index]), nibble(bytes[index + 1]));
        if high.is_none() || low.is_none() {
            return None;
        }
        length += 1;
        index += 2;
    }
    Some(length)
}

impl Store {
    pub fn notices(&self, after: Option<i64>) -> Result<NoticePage, NoticeError> {
        let Some(after) = after else {
            let cursor =
                self.0
                    .query_row("SELECT coalesce(max(seq),0) FROM notices", [], |row| {
                        row.get::<_, i64>(0)
                    })?;
            return Ok(NoticePage {
                cursor,
                notices: Vec::new(),
            });
        };
        let mut page = NoticePage {
            cursor: after,
            notices: Vec::new(),
        };
        let mut query = self
            .0
            .prepare("SELECT data FROM notices WHERE seq>? ORDER BY seq LIMIT 100")?;
        let rows = query.query_map([after], |row| row.get::<_, String>(0))?;
        for row in rows {
            let notice: Notice = serde_json::from_str(&row?).map_err(|_| NoticeError::Json)?;
            page.cursor = notice.seq;
            page.notices.push(notice);
        }
        Ok(page)
    }

    pub fn register_push(&mut self, device: &PushDevice) -> Result<(), DeviceError> {
        if device.id.len() < 16
            || device.id.len() > 128
            || device.server.len() > 2048
            || device.environment != "sandbox" && device.environment != "production"
        {
            return Err(DeviceError::Device);
        }
        let muted = device.muted.clone().unwrap_or_default();
        if muted.len() > 1024
            || muted
                .iter()
                .any(|agent| agent.is_empty() || agent.len() > 128)
        {
            return Err(DeviceError::Device);
        }
        if device.enabled || !device.token.is_empty() {
            let length = hex_length(&device.token).ok_or(DeviceError::Device)?;
            if !(16..=128).contains(&length) {
                return Err(DeviceError::Device);
            }
        }
        let encoded = journal::encoded(&muted)
            .map_err(|_| DeviceError::Db(rusqlite::Error::IntegralValueOutOfRange(0, 0)))?;
        let tx = self.0.transaction()?;
        let count = tx.query_row::<i64, _, _>(
            "SELECT count(*) FROM push_devices WHERE id!=?",
            [&device.id],
            |row| row.get(0),
        )?;
        if count >= 64 {
            return Err(DeviceError::Device);
        }
        tx.execute(
            "UPDATE push_queue SET state='cancelled' WHERE device_id=? AND state='pending' \
             AND (?=0 OR EXISTS(SELECT 1 FROM push_devices WHERE id=? AND \
             (token!=? OR environment!=? OR server!=?)))",
            params![
                device.id,
                device.enabled as i64,
                device.id,
                device.token,
                device.environment,
                device.server
            ],
        )?;
        tx.execute(
            "INSERT INTO push_devices(id,token,environment,server,enabled,muted) \
             VALUES(?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET token=excluded.token, \
             environment=excluded.environment,server=excluded.server,enabled=excluded.enabled, \
             muted=excluded.muted",
            params![
                device.id,
                device.token,
                device.environment,
                device.server,
                device.enabled,
                encoded
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn bind_push(&mut self, id: &str, pairing: &str) -> rusqlite::Result<()> {
        self.0.execute(
            "UPDATE push_devices SET pairing=? WHERE id=?",
            params![pairing, id],
        )?;
        Ok(())
    }

    /// Cancels a revoked pairing's queued pushes and disables its devices.
    pub fn revoke_push(&mut self, pairing: &str) -> rusqlite::Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "UPDATE push_queue SET state='cancelled' WHERE state='pending' \
             AND device_id IN(SELECT id FROM push_devices WHERE pairing=?)",
            [pairing],
        )?;
        tx.execute(
            "UPDATE push_devices SET enabled=0 WHERE pairing=?",
            [pairing],
        )?;
        tx.commit()
    }

    /// Claims the next due delivery, expiring rows whose notice is over an hour old.
    pub fn claim_push(&mut self) -> rusqlite::Result<Option<Push>> {
        let tx = self.0.transaction()?;
        tx.execute(
            "UPDATE push_queue SET state='expired' WHERE state='pending' \
             AND (SELECT julianday(json_extract(data,'$.createdAt')) FROM notices WHERE seq=notice_seq) \
             <julianday('now','-1 hour')",
            [],
        )?;
        let found = tx
            .query_row(
                "SELECT n.data,d.id,d.token,d.environment,d.server,d.pairing \
                 FROM push_queue q JOIN notices n ON n.seq=q.notice_seq \
                 JOIN push_devices d ON d.id=q.device_id \
                 WHERE q.state='pending' AND d.enabled=1 AND (q.retry_at IS NULL OR q.retry_at<=?) \
                 ORDER BY q.notice_seq,d.id LIMIT 1",
                [clock::now().0],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((data, id, token, environment, server, pairing)) = found else {
            return Ok(None);
        };
        let notice: Notice = serde_json::from_str(&data).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        tx.execute(
            "UPDATE push_queue SET state='sending',attempts=attempts+1 WHERE notice_seq=? AND device_id=?",
            params![notice.seq, id],
        )?;
        tx.commit()?;
        Ok(Some(Push {
            notice,
            device: PushDevice {
                id,
                token,
                environment,
                server,
                enabled: true,
                muted: None,
            },
            pairing,
        }))
    }

    /// Records one attempt, queueing a definite retryable failure until the
    /// attempts run out. An invalid token disables the installation.
    pub fn finish_push(&mut self, push: &Push, result: &PushResult) -> rusqlite::Result<()> {
        let tx = self.0.transaction()?;
        if result.state == PushState::Failed {
            let attempts: i64 = tx.query_row(
                "SELECT attempts FROM push_queue WHERE notice_seq=? AND device_id=?",
                params![push.notice.seq, push.device.id],
                |row| row.get(0),
            )?;
            if attempts < PUSH_ATTEMPTS {
                let backoff = result
                    .after
                    .unwrap_or_else(|| Duration::from_secs(60 * (1 << attempts)));
                tx.execute(
                    "UPDATE push_queue SET state='pending',retry_at=? \
                     WHERE notice_seq=? AND device_id=? AND state='sending'",
                    params![
                        clock::now().0 + backoff.as_secs() as i64,
                        push.notice.seq,
                        push.device.id
                    ],
                )?;
                tx.commit()?;
                return Ok(());
            }
        }
        tx.execute(
            "UPDATE push_queue SET state=? WHERE notice_seq=? AND device_id=? AND state='sending'",
            params![result.state.as_str(), push.notice.seq, push.device.id],
        )?;
        if result.state == PushState::Invalid {
            tx.execute(
                "UPDATE push_devices SET enabled=0 WHERE id=? AND token=?",
                params![push.device.id, push.device.token],
            )?;
        }
        tx.commit()
    }

    /// Drops settled delivery rows and old feed entries; paging by sequence means
    /// removing old rows cannot open a gap for a client holding an older cursor.
    pub fn prune_notices(&mut self) -> rusqlite::Result<()> {
        let tx = self.0.transaction()?;
        tx.execute_batch(
            "DELETE FROM push_queue WHERE state IN('sent','expired','invalid')
             AND notice_seq IN(SELECT seq FROM notices WHERE julianday(json_extract(data,'$.createdAt'))<julianday('now','-7 days'));
             DELETE FROM notices WHERE julianday(json_extract(data,'$.createdAt'))<julianday('now','-30 days');",
        )?;
        tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fresh() -> Store {
        let db = crate::migrate::open_schema(Path::new(":memory:")).unwrap();
        Store::new(db)
    }

    fn device() -> PushDevice {
        PushDevice {
            id: "installation-000000".into(),
            token: "0a1b2c3d4e5f60718293a4b5c6d7e8f9".into(),
            environment: "sandbox".into(),
            server: "https://push.example".into(),
            enabled: true,
            muted: Some(vec!["assistant".into()]),
        }
    }

    #[test]
    fn push_devices_validate_and_upsert() {
        let mut store = fresh();
        store.register_push(&device()).unwrap();
        let rows: Vec<(String, String, String, i64, String)> = {
            let mut query = store
                .0
                .prepare("SELECT id,token,environment,enabled,muted FROM push_devices")
                .unwrap();
            query
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].4, r#"["assistant"]"#);

        let mut second = device();
        second.token = "ff".repeat(16);
        second.enabled = false;
        second.muted = None;
        store.register_push(&second).unwrap();
        let (token, enabled, muted): (String, i64, String) = store
            .0
            .query_row("SELECT token,enabled,muted FROM push_devices", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(token, second.token);
        assert_eq!((enabled, muted.as_str()), (0, "[]"));

        store.bind_push(&second.id, "owner").unwrap();
        let pairing: String = store
            .0
            .query_row("SELECT pairing FROM push_devices", [], |row| row.get(0))
            .unwrap();
        assert_eq!(pairing, "owner");

        for bad in [
            PushDevice {
                id: "short".into(),
                ..device()
            },
            PushDevice {
                environment: "development".into(),
                ..device()
            },
            PushDevice {
                token: "not-hex".into(),
                ..device()
            },
            PushDevice {
                token: "00".repeat(15),
                ..device()
            },
            PushDevice {
                muted: Some(vec![String::new()]),
                ..device()
            },
        ] {
            assert!(matches!(
                store.register_push(&bad),
                Err(DeviceError::Device)
            ));
        }
    }

    #[test]
    fn push_retries_once_then_settles() {
        let mut store = fresh();
        store
            .0
            .execute_batch(
                "INSERT INTO agents(id,data) VALUES('assistant','{\"id\":\"assistant\"}');
                 INSERT INTO threads(id,agent_id) VALUES('assistant','assistant');
                 INSERT INTO notices(thread_id,notice_key,data) VALUES('assistant','k',
                 json_set('{\"body\":\"Delivered\",\"outcome\":\"done\",\"seq\":0,\"conversationID\":\"assistant\",\"messageID\":\"m\",\"agentID\":\"assistant\",\"title\":\"Polly\",\"createdAt\":\"\"}',
                 '$.createdAt',strftime('%Y-%m-%dT%H:%M:%SZ','now')));
                 UPDATE notices SET data=json_set(data,'$.seq',seq);",
            )
            .unwrap();
        store.register_push(&device()).unwrap();
        store
            .0
            .execute(
                "INSERT INTO push_queue(notice_seq,device_id) SELECT seq,? FROM notices",
                [&device().id],
            )
            .unwrap();

        let claimed = store.claim_push().unwrap().expect("one due push");
        assert_eq!(claimed.notice.conversation_id, "assistant");
        assert_eq!(claimed.device.token, device().token);
        assert!(store.claim_push().unwrap().is_none(), "row already sending");

        // A definite failure is queued again once, honouring a Retry-After delay.
        let after = PushResult {
            state: PushState::Failed,
            after: Some(Duration::from_secs(5)),
        };
        store.finish_push(&claimed, &after).unwrap();
        let retry: i64 = store
            .0
            .query_row("SELECT retry_at FROM push_queue", [], |row| row.get(0))
            .unwrap();
        assert!((4..=5).contains(&(retry - clock::now().0)), "retry {retry}");
        assert!(
            store.claim_push().unwrap().is_none(),
            "retried before its delay"
        );

        store
            .0
            .execute("UPDATE push_queue SET retry_at=NULL", [])
            .unwrap();
        let claimed = store.claim_push().unwrap().expect("second attempt");
        let failed = PushResult {
            state: PushState::Failed,
            after: None,
        };
        store.finish_push(&claimed, &failed).unwrap();
        let (state, attempts): (String, i64) = store
            .0
            .query_row("SELECT state,attempts FROM push_queue", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!((state.as_str(), attempts), ("failed", 2));
        assert!(store.claim_push().unwrap().is_none(), "no third attempt");
    }

    #[test]
    fn invalid_push_disables_the_installation() {
        let mut store = fresh();
        store
            .0
            .execute_batch(
                "INSERT INTO agents(id,data) VALUES('assistant','{\"id\":\"assistant\"}');
                 INSERT INTO threads(id,agent_id) VALUES('assistant','assistant');
                 INSERT INTO notices(thread_id,notice_key,data) VALUES('assistant','k',
                 json_set('{\"body\":\"Gone\",\"outcome\":\"done\",\"seq\":0,\"conversationID\":\"assistant\",\"messageID\":\"m\",\"agentID\":\"assistant\",\"title\":\"Polly\",\"createdAt\":\"\"}',
                 '$.createdAt',strftime('%Y-%m-%dT%H:%M:%SZ','now')));
                 UPDATE notices SET data=json_set(data,'$.seq',seq);",
            )
            .unwrap();
        store.register_push(&device()).unwrap();
        store
            .0
            .execute(
                "INSERT INTO push_queue(notice_seq,device_id) SELECT seq,? FROM notices",
                [&device().id],
            )
            .unwrap();
        let claimed = store.claim_push().unwrap().expect("one due push");
        let invalid = PushResult {
            state: PushState::Invalid,
            after: None,
        };
        store.finish_push(&claimed, &invalid).unwrap();
        let (state, enabled): (String, i64) = store
            .0
            .query_row(
                "SELECT (SELECT state FROM push_queue),(SELECT enabled FROM push_devices)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((state.as_str(), enabled), ("invalid", 0));
        assert!(
            store.claim_push().unwrap().is_none(),
            "disabled device is skipped"
        );
    }

    #[test]
    fn notices_page_by_sequence() {
        let mut store = fresh();
        store
            .0
            .execute_batch(
                "INSERT INTO agents(id,data) VALUES('assistant','{\"id\":\"assistant\"}');
                 INSERT INTO threads(id,agent_id) VALUES('assistant','assistant');",
            )
            .unwrap();
        let page = store.notices(None).unwrap();
        assert_eq!((page.cursor, page.notices.len()), (0, 0));

        for seq in [1, 2] {
            let notice = Notice {
                body: "Finished".into(),
                outcome: "done".into(),
                seq,
                conversation_id: "assistant".into(),
                agent_id: "assistant".into(),
                title: "Polly".into(),
                created_at: "2026-01-02T03:04:05Z".into(),
                ..Default::default()
            };
            store
                .0
                .execute(
                    "INSERT INTO notices(seq,thread_id,notice_key,data) VALUES(?,?,?,?)",
                    rusqlite::params![
                        seq,
                        "assistant",
                        format!("k{seq}"),
                        journal::encoded(&notice).unwrap()
                    ],
                )
                .unwrap();
        }
        let cursor = store.notices(None).unwrap();
        assert_eq!((cursor.cursor, cursor.notices.len()), (2, 0));
        let first = store.notices(Some(0)).unwrap();
        assert_eq!((first.cursor, first.notices.len()), (2, 2));
        assert_eq!(first.notices[0].title, "Polly");
        let second = store.notices(Some(1)).unwrap();
        assert_eq!((second.cursor, second.notices.len()), (2, 1));
        let json = polymux_settings::to_json(&second).unwrap();
        assert_eq!(
            json,
            r#"{"cursor":2,"notices":[{"body":"Finished","outcome":"done","seq":2,"conversationID":"assistant","messageID":"","agentID":"assistant","title":"Polly","createdAt":"2026-01-02T03:04:05Z"}]}"#
        );

        store
            .0
            .execute(
                "INSERT INTO notices(thread_id,notice_key,data) \
                 VALUES('assistant','fresh',json_set(\
                 '{\"body\":\"Fresh\",\"outcome\":\"done\",\"seq\":0,\"conversationID\":\"assistant\",\
                 \"messageID\":\"\",\"agentID\":\"\",\"title\":\"Polly\",\"createdAt\":\"\"}', \
                 '$.createdAt', datetime('now')))",
                [],
            )
            .unwrap();
        store
            .0
            .execute(
                "UPDATE notices SET data=json_set(data,'$.seq',seq) WHERE notice_key='fresh'",
                [],
            )
            .unwrap();
        store.prune_notices().unwrap();
        let kept = store.notices(Some(0)).unwrap();
        assert_eq!((kept.cursor, kept.notices.len()), (3, 1));
        assert_eq!(kept.notices[0].body, "Fresh");
    }
}
