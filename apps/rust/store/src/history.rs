use crate::{JournalError, Message, Store};
use rusqlite::{Params, params};
use serde::Serialize;

const SCOPE: &str = "m.thread_id=? AND m.seq<?
AND m.status='done' AND m.role IN('user','assistant')
AND EXISTS(SELECT 1 FROM thread_members tm WHERE tm.thread_id=m.thread_id AND tm.agent_id=?)";

#[derive(Debug, Serialize)]
pub struct HistoryMessage {
    #[serde(flatten)]
    pub message: Message,
    #[serde(rename = "Snippet")]
    pub snippet: String,
}

impl Store {
    pub fn member(&self, agent: &str, thread: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_members WHERE thread_id=? AND agent_id=?)",
            params![thread, agent],
            |row| row.get(0),
        )
    }

    /// Lists or performs an FTS query over finished history visible to this agent.
    pub fn history(
        &self,
        agent: &str,
        thread: &str,
        query: &str,
        before: i64,
        limit: i64,
    ) -> Result<Vec<HistoryMessage>, JournalError> {
        let before = if before <= 0 { 1 << 62 } else { before };
        let limit = if (1..=24).contains(&limit) { limit } else { 24 };
        if query.is_empty() {
            return self.history_rows(
                &format!(
                    "SELECT m.data,'' FROM messages m WHERE {SCOPE} ORDER BY m.seq DESC LIMIT ?"
                ),
                params![thread, before, agent, limit],
            );
        }
        self.history_rows(
            &format!(
                "SELECT m.data,snippet(messages_fts,2,char(1),char(2),'…',64)
                 FROM messages m JOIN messages_fts ON m.id=messages_fts.message_id
                 WHERE {SCOPE} AND messages_fts MATCH ? AND messages_fts.thread_id=?
                 ORDER BY bm25(messages_fts), m.seq DESC LIMIT ?"
            ),
            params![thread, before, agent, query, thread, limit],
        )
    }

    fn history_rows(
        &self,
        sql: &str,
        params: impl Params,
    ) -> Result<Vec<HistoryMessage>, JournalError> {
        let mut query = self.0.prepare(sql)?;
        let mut rows = query.query(params)?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let data: String = row.get(0)?;
            let message = serde_json::from_str(&data).map_err(JournalError::Decode)?;
            result.push(HistoryMessage {
                message,
                snippet: row.get(1)?,
            });
        }
        Ok(result)
    }
}
