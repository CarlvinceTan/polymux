use rusqlite::Connection;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn now() -> (i64, String) {
    let (seconds, nanos) = match SystemTime::now().duration_since(UNIX_EPOCH) {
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
    };
    let fraction = if nanos == 0 {
        String::new()
    } else {
        format!(".{nanos:09}").trim_end_matches('0').to_owned()
    };
    (seconds, fraction)
}

pub(crate) fn utc(db: &Connection) -> rusqlite::Result<String> {
    db.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S',?1,'unixepoch') || ?2 || 'Z'",
        now(),
        |row| row.get(0),
    )
}
