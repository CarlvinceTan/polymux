//! Go's `recall_history`: browse or search this conversation's finished messages.
use super::{Core, emit};
use crate::octet::Result;
use polymux_store::HistoryMessage;
use serde::Deserialize;
use serde_json::value::RawValue;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Input {
    query: String,
    before: i64,
    limit: i64,
    semantic: bool,
}

/// Go's semantic budget: embedding the query plus ranking by it.
const SEMANTIC: std::time::Duration = std::time::Duration::from_millis(250);

/// The query vector a semantic `recall_history` call ranks by. Empty when the
/// call is not semantic, no local embedder runs, or the endpoint is too slow or
/// fails, in which case Go falls back to keyword matches.
pub(in crate::octet) async fn embed(name: &str, args: &RawValue) -> Option<(Vec<f32>, String)> {
    if name != "recall_history" {
        return None;
    }
    let input: Input = serde_json::from_str(args.get()).ok()?;
    if !input.semantic || polymux_search::query(&input.query).is_empty() {
        return None;
    }
    let local = crate::embed::local()?;
    tokio::time::timeout(SEMANTIC, local.embed(&input.query, true))
        .await
        .ok()?
        .ok()
}

pub(super) fn execute(core: &mut Core<'_>, args: &RawValue) -> Result<String> {
    let input: Input = serde_json::from_str(args.get())?;
    if input.query.len() > 2048 || input.before < 0 || input.limit < 0 || input.limit > 24 {
        return Err("invalid history query".into());
    }
    if !core
        .store
        .member(&core.run.agent_id, &core.run.conversation_id)?
    {
        return Err("invalid group members".into());
    }
    let mut before = input.before;
    // Go clamps to the turn's message so history never crosses into the future.
    let seq = core.message_seq;
    if seq > 0 && (before == 0 || before > seq) {
        before = seq;
    }
    let query = polymux_search::query(&input.query);
    if !input.query.trim().is_empty() && query.is_empty() {
        return Err("history search requires words".into());
    }
    let items = if !query.is_empty() && input.semantic && crate::embed::local().is_some() {
        let scope = polymux_store::HistoryScope {
            agent: &core.run.agent_id,
            thread: &core.run.conversation_id,
            before,
            limit: input.limit,
        };
        let embedding = core
            .embedding
            .as_ref()
            .map(|(vector, model)| (vector.as_slice(), model.as_str()));
        core.store
            .search_indexed_history(scope, &input.query, embedding)?
            .unwrap_or_default()
    } else {
        core.store.history(
            &core.run.agent_id,
            &core.run.conversation_id,
            &query,
            before,
            input.limit,
        )?
    };
    emit(&output(items, &query))
}

/// Go's evidence rows and paging cursor, bounded to 16 KiB of text.
fn output(items: Vec<HistoryMessage>, query: &str) -> Evidence {
    let mut messages = Vec::new();
    let mut next = 0;
    let mut budget = 16_384i64;
    for item in items {
        if budget <= 0 {
            break;
        }
        let limit = budget.min(4096);
        let mut text = message_text(&item.message);
        if !item.snippet.is_empty() {
            text = excerpt(&item.snippet, limit);
        }
        text = bounded(&text, limit);
        budget -= text.len() as i64;
        messages.push(Row {
            id: item.message.id.clone(),
            seq: item.message.seq,
            role: item.message.role.clone(),
            agent_id: item.message.agent_id.clone(),
            at: item.message.created_at.clone(),
            text,
        });
        if query.is_empty() {
            next = item.message.seq;
        }
    }
    Evidence {
        messages,
        next_before: next,
    }
}

#[derive(serde::Serialize)]
struct Evidence {
    messages: Vec<Row>,
    #[serde(skip_serializing_if = "is_zero")]
    next_before: i64,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[derive(serde::Serialize)]
struct Row {
    id: String,
    seq: i64,
    role: String,
    #[serde(rename = "agentID", skip_serializing_if = "Option::is_none")]
    agent_id: Option<String>,
    at: String,
    text: String,
}

/// Go's `historyExcerpt`: keep the match region of a snippet within the budget.
fn excerpt(text: &str, limit: i64) -> String {
    let match_at = text.find('\u{1}').map(|at| at as i64);
    let text: String = text
        .chars()
        .filter(|c| *c != '\u{1}' && *c != '\u{2}')
        .collect();
    if text.len() as i64 <= limit || match_at.is_none() {
        return bounded(&text, limit);
    }
    let mut start = 0.max(match_at.unwrap() - 512.min(limit / 4));
    while start > 0 && !text.is_char_boundary(start as usize) {
        start -= 1;
    }
    let prefix = if start > 0 && limit >= 3 { "…" } else { "" };
    format!(
        "{prefix}{}",
        bounded(&text[start as usize..], limit - prefix.len() as i64)
    )
}

fn bounded(text: &str, limit: i64) -> String {
    let limit = usize::try_from(limit.max(0)).unwrap_or(0);
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

// text mirrors store.Text: text parts, then attachment names and extracts.
fn message_text(message: &polymux_store::Message) -> String {
    let mut parts = Vec::new();
    for part in message.parts.iter().flatten() {
        if let Some(text) = &part.text {
            parts.push(text.clone());
        }
        if let Some(file) = &part.attachment {
            parts.push(file.name.clone());
            if let Some(text) = &file.extracted_text {
                parts.push(text.clone());
            }
        }
    }
    parts.join("\n")
}
