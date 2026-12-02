use crate::{JournalError, Message, Store, vector};
use polymux_search::{Hit, Match};
use rusqlite::{Params, params};
use serde::Serialize;
use std::collections::HashMap;

const SCOPE: &str = "m.thread_id=? AND m.seq<?
AND m.status='done' AND m.role IN('user','assistant')
AND EXISTS(SELECT 1 FROM thread_members tm WHERE tm.thread_id=m.thread_id AND tm.agent_id=?)";
const CANDIDATES: i64 = 80;

#[derive(Debug, Serialize)]
pub struct HistoryMessage {
    #[serde(flatten)]
    pub message: Message,
    #[serde(rename = "Snippet")]
    pub snippet: String,
}

#[derive(Clone, Copy)]
pub struct HistoryScope<'a> {
    pub agent: &'a str,
    pub thread: &'a str,
    pub before: i64,
    pub limit: i64,
}

impl HistoryScope<'_> {
    fn bounds(mut self) -> Self {
        if self.before <= 0 {
            self.before = 1 << 62;
        }
        if !(1..=24).contains(&self.limit) {
            self.limit = 24;
        }
        self
    }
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
        let HistoryScope { before, limit, .. } = (HistoryScope {
            agent,
            thread,
            before,
            limit,
        })
        .bounds();
        if query.is_empty() {
            return self.history_rows(
                &format!(
                    "SELECT m.data,'' FROM messages m WHERE {SCOPE} ORDER BY m.seq DESC LIMIT ?"
                ),
                params![thread, before, agent, limit],
            );
        }
        self.history_rows(
            &lexical_sql("m.data"),
            params![thread, before, agent, query, thread, limit],
        )
    }

    /// Ranks stored history using text and an optional caller-supplied embedding.
    /// The caller owns embedding generation and its timeout.
    pub fn search_indexed_history(
        &self,
        scope: HistoryScope<'_>,
        query: &str,
        embedding: Option<(&[f32], &str)>,
    ) -> Result<Option<Vec<HistoryMessage>>, JournalError> {
        let scope = scope.bounds();
        let lexical = self.lexical(scope, query)?;
        let semantic = embedding
            .and_then(|(values, model)| self.vector(scope, values, model).ok())
            .unwrap_or_default();
        let hits = polymux_search::fuse(lexical, semantic);
        if hits.is_empty() {
            return Ok(None);
        }
        self.materialize(scope, &hits).map(Some)
    }

    fn lexical(&self, scope: HistoryScope<'_>, query: &str) -> rusqlite::Result<Vec<Match>> {
        let query = polymux_search::query(query);
        let mut sql = self.0.prepare(&lexical_sql("m.id"))?;
        sql.query_map(
            params![
                scope.thread,
                scope.before,
                scope.agent,
                query,
                scope.thread,
                CANDIDATES
            ],
            |row| {
                Ok(Match {
                    id: row.get(0)?,
                    snippet: row.get(1)?,
                })
            },
        )?
        .collect()
    }

    fn vector(
        &self,
        scope: HistoryScope<'_>,
        values: &[f32],
        model: &str,
    ) -> rusqlite::Result<Vec<Match>> {
        let mut query = self.0.prepare(&format!(
            "SELECT m.id FROM media_vectors v JOIN messages m ON m.id=v.message_id
             WHERE {SCOPE} AND v.thread_id=m.thread_id AND v.model=?
             ORDER BY vec_distance_cosine(v.embedding,?), m.seq DESC LIMIT ?"
        ))?;
        query
            .query_map(
                params![
                    scope.thread,
                    scope.before,
                    scope.agent,
                    model,
                    vector::float_blob(values),
                    CANDIDATES
                ],
                |row| {
                    Ok(Match {
                        id: row.get(0)?,
                        snippet: String::new(),
                    })
                },
            )?
            .collect()
    }

    fn materialize(
        &self,
        scope: HistoryScope<'_>,
        hits: &[Hit],
    ) -> Result<Vec<HistoryMessage>, JournalError> {
        let ids: Vec<_> = hits.iter().map(|hit| &hit.id).collect();
        let ids = serde_json::to_string(&ids).map_err(|_| JournalError::Encode)?;
        let snippets: HashMap<_, _> = hits.iter().map(|hit| (&hit.id, &hit.snippet)).collect();
        let mut messages = self.history_rows(
            &format!(
                "SELECT m.data,'' FROM messages m JOIN json_each(?) hit ON m.id=hit.value
                 WHERE {SCOPE} ORDER BY hit.key LIMIT ?"
            ),
            params![ids, scope.thread, scope.before, scope.agent, scope.limit],
        )?;
        for result in &mut messages {
            if let Some(snippet) = snippets.get(&result.message.id) {
                result.snippet.clone_from(snippet);
            }
        }
        Ok(messages)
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

fn lexical_sql(column: &str) -> String {
    format!(
        "SELECT {column},snippet(messages_fts,2,char(1),char(2),'…',64)
         FROM messages m JOIN messages_fts ON m.id=messages_fts.message_id
         WHERE {SCOPE} AND messages_fts MATCH ? AND messages_fts.thread_id=?
         ORDER BY bm25(messages_fts), m.seq DESC LIMIT ?"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_materialization_rechecks_membership_after_ranking() {
        let store = Store::new(rusqlite::Connection::open_in_memory().unwrap());
        store
            .0
            .execute_batch(
                "CREATE TABLE messages(id TEXT,thread_id TEXT,seq INTEGER,status TEXT,role TEXT,data TEXT);
                 CREATE TABLE thread_members(thread_id TEXT,agent_id TEXT);
                 INSERT INTO messages VALUES('one','chat',1,'done','user','{\"id\":\"one\"}');
                 INSERT INTO thread_members VALUES('chat','agent');",
            )
            .unwrap();
        let scope = HistoryScope {
            agent: "agent",
            thread: "chat",
            before: 2,
            limit: 1,
        };
        let hits = [Hit {
            id: "one".to_owned(),
            snippet: "evidence".to_owned(),
            score: 1.0,
        }];
        let items = store.materialize(scope, &hits).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].snippet, "evidence");
        store.0.execute("DELETE FROM thread_members", []).unwrap();
        assert!(store.materialize(scope, &hits).unwrap().is_empty());
    }
}
