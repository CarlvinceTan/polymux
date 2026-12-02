use crate::Store;
use ring::digest;
use rusqlite::{Result, params};
use std::fmt::Write;

impl Store {
    /// Reserves one direct-turn tool call before its effect can run.
    pub fn begin_effect(&self, run: &str, call: &str, name: &str, args: &[u8]) -> Result<()> {
        let mut hash = String::with_capacity(64);
        for byte in digest::digest(&digest::SHA256, args).as_ref() {
            write!(hash, "{byte:02x}").expect("writing to a string cannot fail");
        }
        self.0.execute(
            "INSERT INTO effects(run_id,call_id,name,digest,status) VALUES(?,?,?,?,'started')",
            params![run, call, name, hash],
        )?;
        Ok(())
    }

    pub fn end_effect(&self, run: &str, call: &str, failed: bool) -> Result<()> {
        let status = if failed { "unknown" } else { "returned" };
        self.0.execute(
            "UPDATE effects SET status=? WHERE run_id=? AND call_id=? AND status='started'",
            params![status, run, call],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn reservation_uses_raw_argument_bytes_and_cannot_be_reused() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE effects(run_id TEXT,call_id TEXT,name TEXT,digest TEXT,status TEXT,
                                  PRIMARY KEY(run_id,call_id));",
        )
        .unwrap();
        let store = Store::new(db);
        store.begin_effect("run", "call", "effect", b"{ }").unwrap();
        assert!(store.begin_effect("run", "call", "effect", b"{}").is_err());
        store.end_effect("run", "call", true).unwrap();
        store.end_effect("run", "call", false).unwrap();
        let row: (String, String) = store
            .0
            .query_row("SELECT digest,status FROM effects", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(
            row.0,
            "257c1be96ae69f4b01c2c69bdb6d78605f59175819fb007d0bf245bf48444c4a"
        );
        assert_eq!(row.1, "unknown");
    }
}
