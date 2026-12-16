use crate::Store;
use rusqlite::{OptionalExtension, params};

// A shared MCP server's stored row: its name and config document.
#[derive(Clone, Debug)]
pub struct McpRecord {
    pub name: String,
    pub data: String,
}

// The store's own refusals, mirroring the Go sentinel errors.
#[derive(Debug, PartialEq, Eq)]
pub enum McpError {
    Hidden,
    Unknown,
    Limit,
}

// A register or bind attempt: a refusal above, or the database's own error.
#[derive(Debug)]
pub enum McpWriteError {
    Refused(McpError),
    Failed(rusqlite::Error),
}

impl From<rusqlite::Error> for McpWriteError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Failed(error)
    }
}

pub type McpWrite = Result<(), McpWriteError>;

// json.Valid in Go: an unusable document reads as the unknown-connection error.
fn invalid_json(_: serde_json::Error) -> McpWriteError {
    McpWriteError::Refused(McpError::Unknown)
}

impl Store {
    pub fn mcp_records(&self) -> rusqlite::Result<Vec<McpRecord>> {
        let mut statement = self
            .0
            .prepare("SELECT name,data FROM mcp_servers ORDER BY name")?;
        let rows = statement.query_map([], |row| {
            Ok(McpRecord {
                name: row.get(0)?,
                data: row.get(1)?,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    // register_mcp stores a shared server; an owner also binds it enabled.
    // A hidden binding refuses the update, as in Go's RegisterMCP.
    pub fn register_mcp(
        &mut self,
        name: &str,
        data: &str,
        owner: Option<&str>,
        local: Option<&str>,
    ) -> McpWrite {
        serde_json::from_str::<serde_json::Value>(data).map_err(invalid_json)?;
        if let Some(local) = local {
            serde_json::from_str::<serde_json::Value>(local).map_err(invalid_json)?;
        }
        let tx = self.0.transaction()?;
        let others: i64 = tx.query_row(
            "SELECT count(*) FROM mcp_servers WHERE name<>?",
            params![name],
            |row| row.get(0),
        )?;
        if others >= 64 {
            return Err(McpWriteError::Refused(McpError::Limit));
        }
        if let Some(owner) = owner {
            let agents: i64 = tx.query_row(
                "SELECT count(*) FROM agents WHERE id=?",
                params![owner],
                |row| row.get(0),
            )?;
            if agents != 1 {
                return Err(McpWriteError::Refused(McpError::Unknown));
            }
            let hidden: i64 = tx
                .query_row(
                    "SELECT hidden FROM mcp_bindings WHERE agent_id=? AND name=?",
                    params![owner, name],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(0);
            if hidden != 0 {
                return Err(McpWriteError::Refused(McpError::Hidden));
            }
        }
        tx.execute(
            "INSERT INTO mcp_servers(name,data) VALUES(?,?)
             ON CONFLICT(name) DO UPDATE SET data=excluded.data",
            params![name, data],
        )?;
        if let Some(owner) = owner {
            tx.execute(
                "INSERT INTO mcp_bindings(agent_id,name,enabled,hidden) VALUES(?,?,1,0)
                 ON CONFLICT(agent_id,name) DO UPDATE SET enabled=1",
                params![owner, name],
            )?;
            if let Some(local) = local {
                tx.execute(
                    "UPDATE agent_definitions SET data=json_set(data,'$.mcp',json(?)) WHERE agent_id=?",
                    params![local, owner],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // bind_mcp updates one binding, seeded from the row or the legacy default;
    // hiding also disables, and enabling a hidden binding refuses.
    pub fn bind_mcp(
        &mut self,
        id: &str,
        name: &str,
        enabled: Option<bool>,
        hidden: Option<bool>,
        legacy: bool,
    ) -> McpWrite {
        let tx = self.0.transaction()?;
        let agents: i64 = tx.query_row(
            "SELECT count(*) FROM agents WHERE id=?",
            params![id],
            |row| row.get(0),
        )?;
        if agents != 1 {
            return Err(McpWriteError::Refused(McpError::Unknown));
        }
        let shared: i64 = tx.query_row(
            "SELECT count(*) FROM mcp_servers WHERE name=?",
            params![name],
            |row| row.get(0),
        )?;
        if shared == 0 && !legacy {
            return Err(McpWriteError::Refused(McpError::Unknown));
        }
        let (mut on, mut off): (bool, bool) = tx
            .query_row(
                "SELECT enabled,hidden FROM mcp_bindings WHERE agent_id=? AND name=?",
                params![id, name],
                |row| Ok((row.get::<_, i64>(0)? != 0, row.get::<_, i64>(1)? != 0)),
            )
            .optional()?
            .unwrap_or((legacy, false));
        if let Some(hidden) = hidden {
            off = hidden;
            if off {
                on = false;
            }
        }
        if let Some(enabled) = enabled {
            if enabled && off {
                return Err(McpWriteError::Refused(McpError::Hidden));
            }
            on = enabled;
        }
        tx.execute(
            "INSERT INTO mcp_bindings(agent_id,name,enabled,hidden) VALUES(?,?,?,?)
             ON CONFLICT(agent_id,name) DO UPDATE SET enabled=excluded.enabled,hidden=excluded.hidden",
            params![id, name, on, off],
        )?;
        tx.commit()?;
        Ok(())
    }
}
