//! Go's `tool_search` (`packages/durable/toolsearch`): finds a rarely used tool
//! by name or description and reports it so the model calls it next.
//!
//! Octet 0.10.10 has no deferred-tool control: `Capabilities.deferred_tool_loading`
//! is rejected, and a host cannot add schemas to a request already sent. Rust
//! therefore declares the deferred tools directly and this search only helps the
//! model find them; Go hides them until a search loads them. The schema, the
//! result text and the BM25 ranking match Go's `toolsearch` package, and a tool a
//! search has loaded is not offered by a later search, as in Go.
use super::{Result, manage, tools};
use serde_json::{Value, value::RawValue};

pub(super) const TOOL: &str = "tool_search";

const DESCRIPTION: &str = "# Tool discovery\n\nSearches over deferred tool metadata with BM25 and exposes matching tools for the next model call.\n\nSome of the tools, such as tools of MCP servers, may not have been provided to you upfront, and you should use this tool (`tool_search`) to search for the required tools. For MCP tool discovery, always use `tool_search`.";

const DEFAULT_LIMIT: usize = 8;

/// The tools Go defers behind `tool_search` and this slice declares directly.
/// The order Go registers the deferred tools in, which breaks ties between equal search scores.
const REGISTRATION: [&str; 22] = [
    manage::schema::ORGANIZE_CHATS,
    manage::schema::CREATE_GROUP_CHAT,
    "manage_triggers",
    manage::schema::CREATE_AGENT,
    manage::schema::DELETE_AGENT,
    manage::schema::UPDATE_GROUP_CHAT,
    manage::schema::MANAGE_INTEGRATIONS,
    manage::schema::INSTALL_PLUGIN,
    "manage_projects",
    manage::schema::GENERATE_IMAGE,
    manage::schema::GENERATE_VIDEO,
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

pub(super) const DEFERRED: [&str; 22] = [
    manage::schema::CREATE_AGENT,
    manage::schema::DELETE_AGENT,
    manage::schema::CREATE_GROUP_CHAT,
    manage::schema::UPDATE_GROUP_CHAT,
    manage::schema::ORGANIZE_CHATS,
    manage::schema::MANAGE_INTEGRATIONS,
    manage::schema::INSTALL_PLUGIN,
    manage::schema::GENERATE_IMAGE,
    manage::schema::GENERATE_VIDEO,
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
    for name in declared
        .iter()
        .map(String::as_str)
        .filter(|name| DEFERRED.contains(name))
    {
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
    parts.retain(|part| !part.trim().is_empty());
    Candidate {
        name: schema["name"].as_str().unwrap_or_default().to_owned(),
        description,
        text: parts.join(" "),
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

/// Go's `searchtext.Tokenize`: NFC text split at identifier boundaries, lowercased,
/// reduced to letters, marks and numbers, without stop words and plural endings.
/// Plain ASCII splits at spaces; other text splits at the word-like segments of ICU's word
/// breaks, with the dictionaries for Han, kana, Thai, Lao, Khmer and Burmese.
fn tokenize(text: &str) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization;
    let text: Vec<char> = text.nfc().collect();
    let mut split = String::with_capacity(text.len() + 8);
    let lower_digit = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    for (n, &c) in text.iter().enumerate() {
        if n > 0 && c.is_ascii_uppercase() && lower_digit(text[n - 1]) {
            split.push(' ');
        } else if n > 0
            && c.is_ascii_uppercase()
            && text[n - 1].is_ascii_uppercase()
            && text.get(n + 1).is_some_and(char::is_ascii_lowercase)
        {
            split.push(' ');
        }
        split.push(c);
    }
    let mut words = String::with_capacity(split.len());
    let mut separated = false;
    for c in split.to_lowercase().chars() {
        if word_char(c) {
            words.push(c);
            separated = false;
        } else if !separated {
            words.push(' ');
            separated = true;
        }
    }
    let ascii = words
        .bytes()
        .all(|b| b == b' ' || b.is_ascii_lowercase() || b.is_ascii_digit());
    let pieces: Vec<&str> = if ascii {
        words.split(' ').collect()
    } else {
        word_segments(&words)
    };
    pieces
        .into_iter()
        .filter(|word| !word.is_empty() && !STOP_WORDS.contains(word))
        .map(|word| {
            if word
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            {
                stem(word)
            } else {
                word.to_owned()
            }
        })
        .collect()
}

/// The word-like segments of `text`, as `Intl.Segmenter` reports them.
fn word_segments(text: &str) -> Vec<&str> {
    super::words::segments(text)
        .into_iter()
        .filter(|(_, like)| *like)
        .map(|(segment, _)| segment)
        .collect()
}

/// Go's `unicode.IsLetter`, `IsMark` or `IsNumber`: the general categories L, M and N.
fn word_char(c: char) -> bool {
    use icu_properties::{
        CodePointMapData,
        props::{GeneralCategory, GeneralCategoryGroup},
    };
    let category = CodePointMapData::<GeneralCategory>::new().get(c);
    GeneralCategoryGroup::Letter
        .union(GeneralCategoryGroup::Mark)
        .union(GeneralCategoryGroup::Number)
        .contains(category)
}

const STOP_WORDS: [&str; 21] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "is", "it", "of", "on",
    "or", "that", "the", "this", "to", "with",
];

/// A naive singular form, so `issues` matches `issue`.
fn stem(term: &str) -> String {
    if term.len() > 4 && term.ends_with("ies") {
        return format!("{}y", &term[..term.len() - 3]);
    }
    if term.len() > 4
        && ["ches", "shes", "sses", "xes", "zes"]
            .iter()
            .any(|end| term.ends_with(end))
    {
        return term[..term.len() - 2].to_owned();
    }
    if term.len() > 3 && term.ends_with('s') && !term.ends_with("ss") {
        return term[..term.len() - 1].to_owned();
    }
    term.to_owned()
}

/// Go's `normalizeName`: lowercase, every other character a `_`.
fn normalize_name(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '_' | '$' => c.to_string(),
            c if c.len_utf16() == 2 => "__".to_owned(),
            _ => "_".to_owned(),
        })
        .collect()
}

const NAME_WEIGHT: f64 = 3.0;
const K1: f64 = 1.2;
const B: f64 = 0.75;

struct Indexed {
    name_terms: std::collections::HashSet<String>,
    local_terms: Vec<String>,
    counts: std::collections::HashMap<String, usize>,
    length: f64,
}

/// Go's `Bm25Ranker.Rank`: BM25 over the description with the name as a
/// separate, heavier field; more matched terms first, then the score.
fn ranked(query: &str, limit: usize, pool: &[Candidate]) -> Vec<Candidate> {
    let mut terms: Vec<String> = Vec::new();
    for term in tokenize(query) {
        if !terms.contains(&term) {
            terms.push(term);
        }
    }
    if terms.is_empty() || pool.is_empty() || limit == 0 {
        return Vec::new();
    }
    let indexed: Vec<Indexed> = pool
        .iter()
        .map(|candidate| {
            let mut counts = std::collections::HashMap::new();
            let mut length = 0.0;
            for term in tokenize(&candidate.text) {
                *counts.entry(term).or_insert(0) += 1;
                length += 1.0;
            }
            let mut local_terms: Vec<String> = Vec::new();
            let last = candidate.name.rsplit("__").next().unwrap_or_default();
            for term in tokenize(last) {
                if !local_terms.contains(&term) {
                    local_terms.push(term);
                }
            }
            Indexed {
                name_terms: tokenize(&candidate.name).into_iter().collect(),
                local_terms,
                counts,
                length,
            }
        })
        .collect();
    let total: f64 = indexed.iter().map(|document| document.length).sum();
    let mut average = total / pool.len() as f64;
    if average == 0.0 {
        average = 1.0;
    }
    let mut idf = std::collections::HashMap::new();
    let mut bonus = 0.0;
    for term in &terms {
        let frequency = indexed
            .iter()
            .filter(|document| {
                document.name_terms.contains(term) || document.counts.contains_key(term)
            })
            .count();
        let value = (1.0 + ((pool.len() - frequency) as f64 + 0.5) / (frequency as f64 + 0.5)).ln();
        idf.insert(term.clone(), value);
        bonus += value;
    }
    let exact_query = normalize_name(query);
    let mut scored: Vec<(bool, usize, f64, usize)> = Vec::new();
    for (index, document) in indexed.iter().enumerate() {
        let norm = K1 * (1.0 - B + (B * document.length) / average);
        let mut score = 0.0;
        let mut covered = 0;
        for term in &terms {
            let count = document.counts.get(term).copied().unwrap_or(0) as f64;
            let mut weight = if document.name_terms.contains(term) {
                NAME_WEIGHT
            } else {
                0.0
            };
            weight += (count * (K1 + 1.0)) / (count + norm);
            if weight > 0.0 {
                covered += 1;
            }
            score += idf[term] * weight;
        }
        if score == 0.0 {
            continue;
        }
        if !document.local_terms.is_empty()
            && document.local_terms.iter().all(|term| terms.contains(term))
        {
            score += bonus;
        }
        let name = normalize_name(&pool[index].name);
        let exact = name == exact_query || name.ends_with(&format!("__{exact_query}"));
        scored.push((exact, covered, score, index));
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.cmp(&a.1))
            .then(b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, _, index)| pool[index].clone())
        .collect()
}

fn first_line(text: &str) -> &str {
    text.trim()
        .split('\n')
        .next()
        .unwrap_or_default()
        .trim_end_matches('\r')
}

/// The deferred tools a search can still load, in the order Go registers them.
#[derive(Clone, Default)]
pub(super) struct Pool(Vec<Candidate>);

impl Pool {
    /// The pool of the deferred tools a request declared, from their schemas.
    pub(super) fn of_schemas(schemas: &[Value]) -> Self {
        Self::registered(schemas.iter().map(candidate).collect())
    }

    /// The pool of the deferred tools named, from their stored schemas.
    pub(super) fn of_names(names: &[String]) -> Self {
        Self::registered(candidates(names))
    }

    fn registered(mut candidates: Vec<Candidate>) -> Self {
        let rank = |name: &str| {
            REGISTRATION
                .iter()
                .position(|known| *known == name)
                .unwrap_or(usize::MAX)
        };
        candidates.sort_by_key(|candidate| rank(&candidate.name));
        Self(candidates)
    }

    /// Whether the tool is still deferred: declared but not loaded yet.
    pub(super) fn contains(&self, name: &str) -> bool {
        self.0.iter().any(|candidate| candidate.name == name)
    }

    /// Drops the tools a search loaded.
    pub(super) fn remove(&mut self, found: &[String]) {
        self.0.retain(|candidate| !found.contains(&candidate.name));
    }
}

/// Runs one `tool_search` call, answering Go's tool result text.
pub(super) fn execute(args: &RawValue, pool: &Pool) -> Result<String> {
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
    let pool = &pool.0;
    let loaded = ranked(&input.query, limit.min(i32::MAX as f64) as usize, pool);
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
            &Pool::of_names(&declared()),
        )
        .unwrap();
        assert!(text.starts_with("Loaded "));
        assert!(text.contains("- create_agent: "));
        assert!(text.contains("They are available from your next call:"));
    }

    /// Go's tokens for text written without spaces, and for the scripts ICU keeps whole.
    #[test]
    fn splits_text_into_tokens_as_go_does() {
        let golden: Value = serde_json::from_str(include_str!("tool_search_golden.json")).unwrap();
        let mut wrong = Vec::new();
        for case in golden["tokens"].as_array().unwrap() {
            let text = case["text"].as_str().unwrap();
            let want: Vec<&str> = case["tokens"]
                .as_array()
                .unwrap()
                .iter()
                .map(|token| token.as_str().unwrap())
                .collect();
            let have = tokenize(text);
            if have != want {
                wrong.push(format!("{text:?}: have {have:?}, want {want:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn refuses_an_empty_query_and_bad_limit() {
        for args in [
            serde_json::json!({"query": "  "}),
            serde_json::json!({"query": "vault", "limit": 0}),
            serde_json::json!({"query": "vault", "limit": 1.5}),
        ] {
            let raw = serde_json::value::RawValue::from_string(args.to_string()).unwrap();
            assert!(execute(raw.as_ref(), &Pool::of_names(&declared())).is_err());
        }
        let raw = serde_json::value::RawValue::from_string(
            serde_json::json!({"query": "zzzznothing"}).to_string(),
        )
        .unwrap();
        assert_eq!(
            execute(raw.as_ref(), &Pool::of_names(&declared())).unwrap(),
            "No matching tools found."
        );
    }

    /// Go's BM25 ranking of a fixed document set (TestToolSearchGolden writes the file).
    #[test]
    fn ranks_the_documents_as_go_does() {
        let golden: Value = serde_json::from_str(include_str!("tool_search_golden.json")).unwrap();
        let pool: Vec<Candidate> = golden["documents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|document| Candidate {
                name: document["Name"].as_str().unwrap().to_owned(),
                description: String::new(),
                text: document["Text"].as_str().unwrap().to_owned(),
            })
            .collect();
        for case in golden["cases"].as_array().unwrap() {
            let query = case["query"].as_str().unwrap();
            let limit = case["limit"].as_u64().unwrap() as usize;
            let want: Vec<&str> = case["names"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap())
                .collect();
            let have = ranked(query, limit, &pool);
            let have: Vec<&str> = have.iter().map(|tool| tool.name.as_str()).collect();
            assert_eq!(have, want, "query {query:?}");
        }
    }

    #[test]
    fn a_vault_search_lists_the_tools_in_go_s_order() {
        let found = ranked("vault", DEFAULT_LIMIT, &candidates(&declared()));
        let names: Vec<&str> = found.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "vault_reveal",
                "vault_list",
                "vault_write",
                "vault_fill",
                "vault_request",
                "vault_import",
                "vault_manage",
                "vault_passkey"
            ]
        );
    }

    #[test]
    fn a_tool_already_loaded_is_not_offered_again() {
        let args = serde_json::json!({"query": "vault"}).to_string();
        let raw = serde_json::value::RawValue::from_string(args).unwrap();
        let first = execute(raw.as_ref(), &Pool::of_names(&declared())).unwrap();
        assert!(first.starts_with("Loaded 8 tools."));
        let left: Vec<String> = declared()
            .into_iter()
            .filter(|name| !first.contains(&format!("- {name}: ")))
            .collect();
        let second = execute(raw.as_ref(), &Pool::of_names(&left)).unwrap();
        for name in declared()
            .iter()
            .filter(|name| first.contains(&format!("- {name}: ")))
        {
            assert!(
                !second.contains(&format!("- {name}: ")),
                "{name} offered again"
            );
        }
    }

    #[test]
    fn ranks_the_most_explicit_match_first() {
        let found = ranked(
            "organize the chat list into sections",
            DEFAULT_LIMIT,
            &candidates(&declared()),
        );
        assert_eq!(
            found.first().map(|candidate| candidate.name.as_str()),
            Some("organize_chats")
        );
    }
}
