use crate::Store;
use rusqlite::{Result, params};

#[derive(Debug, PartialEq, Eq)]
pub struct Cleanup {
    pub kind: String,
    pub target: String,
}

impl Store {
    pub fn octet_pointers(&self) -> Result<Vec<String>> {
        let mut pointers = self.0.prepare(
            "SELECT path FROM (SELECT path FROM sessions UNION ALL SELECT path FROM group_sessions)
             WHERE path GLOB 'octet:*' OR path GLOB 'octet-pending:*'",
        )?;
        pointers.query_map([], |row| row.get(0))?.collect()
    }

    pub fn session(&self, agent: &str) -> Result<String> {
        self.0.query_row(
            "SELECT path FROM sessions WHERE agent_id=?",
            [agent],
            |row| row.get(0),
        )
    }

    pub fn save_session(&self, agent: &str, path: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO sessions(agent_id,path) VALUES(?,?) ON CONFLICT(agent_id) DO UPDATE SET path=excluded.path",
            params![agent, path],
        )?;
        Ok(())
    }

    pub fn commit_octet_session(&self, agent: &str, path: &str) -> Result<()> {
        let changed = self.0.execute(
            "UPDATE sessions SET path=?1 WHERE agent_id=?2 AND path=?3",
            params![
                format!("octet:{path}"),
                agent,
                format!("octet-pending:{path}")
            ],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    pub fn migrate_pig_session(&self, agent: &str, source: &str, destination: &str) -> Result<()> {
        let changed = self.0.execute(
            "UPDATE sessions SET path=?1 WHERE agent_id=?2 AND path=?3",
            params![destination, agent, source],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    pub fn forget_pending_octet(&self, agent: &str, path: &str) -> Result<()> {
        self.0.execute(
            "DELETE FROM sessions WHERE agent_id=?1 AND path=?2",
            params![agent, format!("octet-pending:{path}")],
        )?;
        Ok(())
    }

    pub fn group_session(&self, thread: &str, agent: &str) -> Result<String> {
        self.0.query_row(
            "SELECT path FROM group_sessions WHERE thread_id=? AND agent_id=?",
            params![thread, agent],
            |row| row.get(0),
        )
    }

    pub fn save_group_session(&self, thread: &str, agent: &str, path: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO group_sessions(thread_id,agent_id,path) VALUES(?,?,?) ON CONFLICT(thread_id,agent_id) DO UPDATE SET path=excluded.path",
            params![thread, agent, path],
        )?;
        Ok(())
    }

    pub fn commit_octet_group_session(&self, thread: &str, agent: &str, path: &str) -> Result<()> {
        let changed = self.0.execute(
            "UPDATE group_sessions SET path=?1 WHERE thread_id=?2 AND agent_id=?3 AND path=?4",
            params![
                format!("octet:{path}"),
                thread,
                agent,
                format!("octet-pending:{path}")
            ],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    pub fn forget_pending_octet_group(&self, thread: &str, agent: &str, path: &str) -> Result<()> {
        self.0.execute(
            "DELETE FROM group_sessions WHERE thread_id=?1 AND agent_id=?2 AND path=?3",
            params![thread, agent, format!("octet-pending:{path}")],
        )?;
        Ok(())
    }

    pub fn forget_all_pending_octet_groups(&self) -> Result<()> {
        self.0.execute(
            "DELETE FROM group_sessions WHERE path GLOB 'octet-pending:*'",
            [],
        )?;
        Ok(())
    }

    pub fn saved_sessions(&self) -> Result<Vec<String>> {
        let mut query = self
            .0
            .prepare("SELECT path FROM sessions UNION SELECT path FROM group_sessions")?;
        query.query_map([], |row| row.get(0))?.collect()
    }

    pub fn add_cleanup(&self, kind: &str, target: &str) -> Result<()> {
        self.0.execute(
            "INSERT OR IGNORE INTO cleanups(kind,target) VALUES(?,?)",
            params![kind, target],
        )?;
        Ok(())
    }

    pub fn cleanups(&self) -> Result<Vec<Cleanup>> {
        let mut query = self
            .0
            .prepare("SELECT kind,target FROM cleanups ORDER BY rowid")?;
        query
            .query_map([], |row| {
                Ok(Cleanup {
                    kind: row.get(0)?,
                    target: row.get(1)?,
                })
            })?
            .collect()
    }

    pub fn cleaned(&self, kind: &str, target: &str) -> Result<()> {
        self.0.execute(
            "DELETE FROM cleanups WHERE kind=? AND target=?",
            params![kind, target],
        )?;
        Ok(())
    }
}
