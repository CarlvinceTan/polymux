//! BM25 ranking of a script's tools for searchTools, ported from PiG's toolsearch package.
//!
//! Text is tokenized as PiG's searchtext does, with ICU word breaks for text that is not plain ASCII.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

pub(crate) struct Document {
    pub(crate) name: String,
    pub(crate) text: String,
}

const STOP: [&str; 21] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "is", "it", "of", "on",
    "or", "that", "the", "this", "to", "with",
];

fn stem(term: &str) -> String {
    let n = term.len();
    if n > 4 && term.ends_with("ies") {
        return format!("{}y", &term[..n - 3]);
    }
    if n > 4
        && ["ches", "shes", "sses", "xes", "zes"]
            .iter()
            .any(|end| term.ends_with(end))
    {
        return term[..n - 2].to_owned();
    }
    if n > 3 && term.ends_with('s') && !term.ends_with("ss") {
        return term[..n - 1].to_owned();
    }
    term.to_owned()
}

/// Splits camelCase boundaries as the two replacements of the tokenizer do.
fn split_identifiers(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    for (i, c) in chars.iter().enumerate() {
        if i > 0 {
            let prev = chars[i - 1];
            let lower_upper =
                (prev.is_ascii_lowercase() || prev.is_ascii_digit()) && c.is_ascii_uppercase();
            let run_end = prev.is_ascii_uppercase()
                && c.is_ascii_uppercase()
                && chars
                    .get(i + 1)
                    .is_some_and(|next| next.is_ascii_lowercase());
            if lower_upper || run_end {
                out.push(' ');
            }
        }
        out.push(*c);
    }
    out
}

/// Go's `searchtext.Tokenize`: NFC text split at identifier boundaries, lowercased, reduced to letters, marks and
/// numbers, without stop words and plural endings. Plain ASCII splits at spaces; other text splits at the word-like
/// segments of ICU's word breaks, with the dictionaries for Han, kana, Thai, Lao, Khmer and Burmese.
pub(crate) fn tokenize(text: &str) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization as _;
    let nfc: String = text.nfc().collect();
    let lowered = split_identifiers(&nfc).to_lowercase();
    let mut words = String::with_capacity(lowered.len());
    let mut separated = false;
    for c in lowered.chars() {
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
        crate::octet::words::segments(&words)
            .into_iter()
            .filter(|(_, like)| *like)
            .map(|(segment, _)| segment)
            .collect()
    };
    pieces
        .into_iter()
        .filter(|word| !word.is_empty() && !STOP.contains(word))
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

/// Go's `unicode.IsLetter`, `IsMark` or `IsNumber`: the general categories L, M and N.
fn word_char(c: char) -> bool {
    use icu_properties::{
        CodePointMapData,
        props::{GeneralCategory, GeneralCategoryGroup},
    };
    GeneralCategoryGroup::Letter
        .union(GeneralCategoryGroup::Mark)
        .union(GeneralCategoryGroup::Number)
        .contains(CodePointMapData::<GeneralCategory>::new().get(c))
}

fn schema_text(schema: &Value, parts: &mut Vec<String>) {
    let Some(object) = schema.as_object() else {
        return;
    };
    if let Some(text) = object.get("description").and_then(Value::as_str) {
        parts.push(text.to_owned());
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        let mut names: Vec<&String> = properties.keys().collect();
        names.sort();
        for name in names {
            parts.push(name.clone());
            schema_text(&properties[name], parts);
        }
    }
    if let Some(items) = object.get("items") {
        schema_text(items, parts);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(variants)) = object.get(key) {
            for variant in variants {
                schema_text(variant, parts);
            }
        }
    }
}

/// A tool's search text: its description with the schema's descriptions and property names.
pub(crate) fn document(name: &str, description: &str, parameters: &str) -> Document {
    let mut parts = vec![description.to_owned()];
    if let Ok(schema) = serde_json::from_str::<Value>(parameters) {
        schema_text(&schema, &mut parts);
    }
    let kept: Vec<String> = parts
        .into_iter()
        .filter(|part| !super::js::trim(part).is_empty())
        .collect();
    Document {
        name: name.to_owned(),
        text: kept.join(" "),
    }
}

fn normalize_name(name: &str) -> String {
    let mut out = String::new();
    for c in super::js::trim(name).to_lowercase().chars() {
        match c {
            'a'..='z' | '0'..='9' | '_' | '$' => out.push(c),
            c if (c as u32) > 0xffff => out.push_str("__"),
            _ => out.push('_'),
        }
    }
    out
}

struct Indexed {
    name: String,
    name_terms: HashSet<String>,
    local_terms: Vec<String>,
    counts: HashMap<String, usize>,
    length: f64,
}

const K1: f64 = 1.2;
const B: f64 = 0.75;
const NAME_WEIGHT: f64 = 3.0;

/// The names of at most limit documents with a positive score, best first.
pub(crate) fn rank(query: &str, documents: &[Document], limit: usize) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for term in tokenize(query) {
        if !terms.contains(&term) {
            terms.push(term);
        }
    }
    if terms.is_empty() || documents.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut indexed: Vec<Indexed> = Vec::new();
    let mut total = 0.0;
    for document in documents {
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut length = 0.0;
        for term in tokenize(&document.text) {
            *counts.entry(term).or_default() += 1;
            length += 1.0;
        }
        let local = document.name.rsplit("__").next().unwrap_or_default();
        let mut local_terms: Vec<String> = Vec::new();
        for term in tokenize(local) {
            if !local_terms.contains(&term) {
                local_terms.push(term);
            }
        }
        total += length;
        indexed.push(Indexed {
            name: document.name.clone(),
            name_terms: tokenize(&document.name).into_iter().collect(),
            local_terms,
            counts,
            length,
        });
    }
    let mut average = total / documents.len() as f64;
    if average == 0.0 {
        average = 1.0;
    }
    let mut idf: HashMap<&str, f64> = HashMap::new();
    let mut bonus = 0.0;
    for term in &terms {
        let frequency = indexed
            .iter()
            .filter(|doc| doc.name_terms.contains(term) || doc.counts.contains_key(term))
            .count();
        let value =
            (1.0 + ((documents.len() - frequency) as f64 + 0.5) / (frequency as f64 + 0.5)).ln();
        idf.insert(term, value);
        bonus += value;
    }
    let exact_query = normalize_name(query);
    struct Ranked {
        name: String,
        score: f64,
        exact: bool,
        covered: usize,
    }
    let mut ranked: Vec<Ranked> = Vec::new();
    for doc in &indexed {
        let norm = K1 * (1.0 - B + (B * doc.length) / average);
        let mut score = 0.0;
        let mut covered = 0;
        for term in &terms {
            let count = doc.counts.get(term).copied().unwrap_or(0) as f64;
            let mut weight = if doc.name_terms.contains(term) {
                NAME_WEIGHT
            } else {
                0.0
            };
            weight += (count * (K1 + 1.0)) / (count + norm);
            if weight > 0.0 {
                covered += 1;
            }
            score += idf[term.as_str()] * weight;
        }
        if score == 0.0 {
            continue;
        }
        if !doc.local_terms.is_empty() && !doc.local_terms.iter().any(|term| !terms.contains(term))
        {
            score += bonus;
        }
        let normalized = normalize_name(&doc.name);
        let exact = normalized == exact_query || normalized.ends_with(&format!("__{exact_query}"));
        ranked.push(Ranked {
            name: doc.name.clone(),
            score,
            exact,
            covered,
        });
    }
    ranked.sort_by(|a, b| {
        b.exact.cmp(&a.exact).then(b.covered.cmp(&a.covered)).then(
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    ranked.into_iter().take(limit).map(|r| r.name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_tool_by_its_word() {
        let docs = vec![
            document("docs__echo", "Echoes the text back.", "{}"),
            document("docs__sum", "Adds two numbers.", "{}"),
        ];
        assert_eq!(rank("echo", &docs, 5), vec!["docs__echo"]);
        assert!(rank("zzz", &docs, 5).is_empty());
    }
}
