//! Go's `tool_search` (`packages/durable/toolsearch`): finds a rarely used tool
//! by name or description and reports it so the model calls it next.
//!
//! Octet 0.10.7 has no deferred-tool control: `Capabilities.deferred_tool_loading`
//! is rejected, and a host cannot add schemas to a request already sent. Rust
//! therefore declares the deferred tools directly and this search only helps the
//! model find them; Go hides them until a search loads them. The schema and
//! result text match Go, and the ranking is a simpler exact/term score.
use super::{Result, manage, tools};
use serde_json::{Value, value::RawValue};

pub(super) const TOOL: &str = "tool_search";

const DESCRIPTION: &str = "# Tool discovery\n\nSearches over deferred tool metadata with BM25 and exposes matching tools for the next model call.\n\nSome of the tools, such as tools of MCP servers, may not have been provided to you upfront, and you should use this tool (`tool_search`) to search for the required tools. For MCP tool discovery, always use `tool_search`.";

const DEFAULT_LIMIT: usize = 8;

/// The tools Go defers behind `tool_search` and this slice declares directly.
pub(super) const DEFERRED: [&str; 18] = [
    manage::schema::CREATE_AGENT,
    manage::schema::DELETE_AGENT,
    manage::schema::CREATE_GROUP_CHAT,
    manage::schema::UPDATE_GROUP_CHAT,
    manage::schema::ORGANIZE_CHATS,
    "manage_projects",
    "manage_triggers",
    tools::LIST_SECRETS,
    tools::FORGET_SECRET,
    tools::WRITE_SECRET,
    tools::VAULT_LIST,
    tools::VAULT_MANAGE,
    tools::VAULT_IMPORT,
    tools::VAULT_REVEAL,
    tools::VAULT_REQUEST,
    tools::VAULT_WRITE,
    tools::VAULT_FILL,
    tools::VAULT_PASSKEY,
];

/// Go's `tool_search` schema.
pub(super) fn schema() -> Value {
    serde_json::json!({
        "name": TOOL,
        "description": DESCRIPTION,
        "parameters": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Search query for deferred tools."},
                "limit": {"type": "number", "description": "Maximum number of tools to return. Defaults to 8."}
            },
            "required": ["query"]
        }
    })
}

/// One deferred tool's searchable metadata.
#[derive(Clone)]
struct Candidate {
    name: String,
    description: String,
    text: String,
}

/// Collects the deferred tools this turn declares, with their schema text. Go
/// hides these until a search loads them; Octet has no such control, so Rust
/// declares them and this only lists the ones the request really carries.
fn candidates(declared: &[String]) -> Vec<Candidate> {
    let mut out = Vec::new();
    for name in DEFERRED {
        if !declared.iter().any(|declared| declared == name) {
            continue;
        }
        let mut schema = manage::declared(&[name]);
        schema.extend(super::core::declared(&[name]));
        schema.extend(coordinate_schemas(name));
        schema.extend(tools::schemas(&[name]));
        if let Some(value) = schema.into_iter().find(|value| value["name"] == name) {
            out.push(candidate(&value));
        }
    }
    out
}

fn coordinate_schemas(name: &str) -> Vec<Value> {
    // Only the ranking text, so the installed-agent list adds no signal here;
    // the turn declares the real schema from `turn_profile`.
    super::coordinate::schemas(&[name], true, false, &[])
}

fn candidate(schema: &Value) -> Candidate {
    let description = schema["description"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let mut parts = vec![description.clone()];
    collect(schema.get("parameters"), &mut parts);
    Candidate {
        name: schema["name"].as_str().unwrap_or_default().to_owned(),
        description,
        text: parts.join(" ").to_lowercase(),
    }
}

/// Go's `schemaText`: every description and property name in a schema.
fn collect(schema: Option<&Value>, parts: &mut Vec<String>) {
    let Some(object) = schema.and_then(Value::as_object) else {
        return;
    };
    if let Some(text) = object.get("description").and_then(Value::as_str) {
        parts.push(text.to_owned());
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        let mut names = properties.keys().collect::<Vec<_>>();
        names.sort();
        for name in names {
            parts.push(name.clone());
            collect(properties.get(name), parts);
        }
    }
    collect(object.get("items"), parts);
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(variants) = object.get(key).and_then(Value::as_array) {
            for variant in variants {
                collect(Some(variant), parts);
            }
        }
    }
}

/// Ranks the deferred tools for `query`, Go's "Loaded N tools" answer.
fn ranked(query: &str, limit: usize, declared: &[String]) -> Vec<Candidate> {
    let terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(|term| term.to_lowercase())
        .collect::<Vec<String>>();
    if terms.is_empty() || limit == 0 {
        return Vec::new();
    }
    let candidates = candidates(declared);
    let mut scored: Vec<(i64, usize)> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            let mut score = 0i64;
            for term in &terms {
                if candidate.name.to_lowercase().contains(term) {
                    score += 10;
                }
                if candidate.text.contains(term) {
                    score += 1;
                }
            }
            (score > 0).then_some((score, index))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(limit)
        .filter_map(|(_, index)| candidates.get(index).cloned())
        .collect()
}

fn first_line(text: &str) -> &str {
    text.trim()
        .split('\n')
        .next()
        .unwrap_or_default()
        .trim_end_matches('\r')
}

/// Runs one `tool_search` call, answering Go's tool result text.
pub(super) fn execute(args: &RawValue, declared: &[String]) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct Input {
        query: String,
        limit: Option<f64>,
    }
    let input: Input = serde_json::from_str(args.get())?;
    if input.query.trim().is_empty() {
        return Err("query must not be empty".into());
    }
    let limit = input.limit.unwrap_or(DEFAULT_LIMIT as f64);
    if !limit.is_finite() || limit.fract() != 0.0 || limit <= 0.0 {
        return Err("limit must be a positive integer".into());
    }
    let loaded = ranked(&input.query, limit.min(i32::MAX as f64) as usize, declared);
    if loaded.is_empty() {
        return Ok("No matching tools found.".to_owned());
    }
    let plural = if loaded.len() == 1 { "" } else { "s" };
    let lines = loaded
        .iter()
        .map(|candidate| {
            format!(
                "- {}: {}",
                candidate.name,
                first_line(&candidate.description)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(format!(
        "Loaded {} tool{plural}. They are available from your next call:\n{lines}",
        loaded.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared() -> Vec<String> {
        DEFERRED.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn finds_a_tool_by_name_and_reports_go_s_shape() {
        let args = serde_json::json!({"query": "create_agent"}).to_string();
        let text = execute(
            serde_json::value::RawValue::from_string(args)
                .unwrap()
                .as_ref(),
            &declared(),
        )
        .unwrap();
        assert!(text.starts_with("Loaded "));
        assert!(text.contains("- create_agent: "));
        assert!(text.contains("They are available from your next call:"));
    }

    #[test]
    fn refuses_an_empty_query_and_bad_limit() {
        for args in [
            serde_json::json!({"query": "  "}),
            serde_json::json!({"query": "vault", "limit": 0}),
            serde_json::json!({"query": "vault", "limit": 1.5}),
        ] {
            let raw = serde_json::value::RawValue::from_string(args.to_string()).unwrap();
            assert!(execute(raw.as_ref(), &declared()).is_err());
        }
        let raw = serde_json::value::RawValue::from_string(
            serde_json::json!({"query": "zzzznothing"}).to_string(),
        )
        .unwrap();
        assert_eq!(
            execute(raw.as_ref(), &declared()).unwrap(),
            "No matching tools found."
        );
    }

    #[test]
    fn ranks_the_most_explicit_match_first() {
        let found = ranked(
            "organize the chat list into sections",
            DEFAULT_LIMIT,
            &declared(),
        );
        assert_eq!(
            found.first().map(|candidate| candidate.name.as_str()),
            Some("organize_chats")
        );
    }
}
