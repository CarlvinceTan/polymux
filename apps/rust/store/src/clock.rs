use rusqlite::Connection;
use std::time::{SystemTime, UNIX_EPOCH};

fn time_parts() -> (i64, u32) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(time) => (time.as_secs() as i64, time.subsec_nanos()),
        Err(error) => {
            let time = error.duration();
            let nanos = time.subsec_nanos();
            if nanos == 0 {
                (-(time.as_secs() as i64), 0)
            } else {
                (-(time.as_secs() as i64) - 1, 1_000_000_000 - nanos)
            }
        }
    }
}

pub(crate) fn millis() -> i64 {
    let (seconds, nanos) = time_parts();
    seconds * 1_000 + i64::from(nanos / 1_000_000)
}

pub(crate) fn now() -> (i64, String) {
    let (seconds, nanos) = time_parts();
    let fraction = if nanos == 0 {
        String::new()
    } else {
        format!(".{nanos:09}").trim_end_matches('0').to_owned()
    };
    (seconds, fraction)
}

pub(crate) fn utc(db: &Connection) -> rusqlite::Result<String> {
    format_utc(db, now())
}

pub(crate) fn utc_nanos(db: &Connection) -> rusqlite::Result<String> {
    let (seconds, nanos) = time_parts();
    format_utc(db, (seconds, format!(".{nanos:09}")))
}

fn format_utc(db: &Connection, parts: (i64, String)) -> rusqlite::Result<String> {
    db.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S',?1,'unixepoch') || ?2 || 'Z'",
        parts,
        |row| row.get(0),
    )
}
