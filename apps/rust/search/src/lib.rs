//! Storage-independent hybrid retrieval. The lexical list always stands alone;
//! an embedder's vector list adds reciprocal-rank fusion when it succeeds.

use std::collections::HashMap;

mod word_ranges;

/// A candidate in relevance order from a lexical or vector index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub id: String,
    pub snippet: String,
}

/// Builds an escaped FTS5 disjunction from up to 32 alphanumeric words, with
/// the last word as a prefix match. This mirrors `packages/search.Query`.
pub fn query(text: &str) -> String {
    let words = text
        .split(|c: char| !query_char(c))
        .filter(|word| !word.is_empty())
        .take(32)
        .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
        .collect::<Vec<_>>();
    let last = words.len().saturating_sub(1);
    words
        .into_iter()
        .enumerate()
        .map(|(index, word)| if index == last { word + "*" } else { word })
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn query_char(character: char) -> bool {
    let code = u32::from(character);
    let ranges = word_ranges::WORDS;
    ranges
        .get(ranges.partition_point(|(_, end)| *end < code))
        .is_some_and(|(start, _)| *start <= code)
}

/// Supplies ordered candidates from a caller-owned corpus.
pub trait Source {
    fn lexical(&self, query: &str) -> Result<Vec<Match>, String>;
    fn vector(&self, vector: &[f32], model: &str) -> Result<Vec<Match>, String>;
}

/// A query embedding and the model/size key it belongs to.
#[derive(Clone, Debug, PartialEq)]
pub struct Input {
    pub text: String,
    pub query: bool,
}

/// The optional embedding backend.
pub trait Embedder {
    fn embed(&self, input: &Input) -> Result<(Vec<f32>, String), String>;
}

/// One fused result. Score is reciprocal-rank fusion, not a probability.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub id: String,
    pub snippet: String,
    pub score: f64,
}

/// Combines lexical and optional semantic retrieval.
pub struct Engine<'a> {
    pub embedder: Option<&'a dyn Embedder>,
}

impl Engine<'_> {
    /// Returns up to 40 hits, breaking equal scores by ID. A semantic failure
    /// degrades to lexical search; a lexical failure is returned.
    pub fn search(&self, query: &str, source: &dyn Source) -> Result<(Vec<Hit>, bool), String> {
        let lexical = source.lexical(query)?;
        let (vector, semantic) = match self.embedder {
            None => (Vec::new(), false),
            Some(embedder) => match embedder.embed(&Input {
                text: query.to_owned(),
                query: true,
            }) {
                Ok((vector, model)) => match source.vector(&vector, &model) {
                    Ok(rows) => (rows, true),
                    Err(_) => (Vec::new(), false),
                },
                Err(_) => (Vec::new(), false),
            },
        };
        Ok((fuse(lexical, vector), semantic))
    }
}

pub fn fuse(lexical: Vec<Match>, vector: Vec<Match>) -> Vec<Hit> {
    let mut by_id: HashMap<String, Hit> = HashMap::new();
    for rows in [lexical, vector] {
        for (rank, candidate) in rows.into_iter().enumerate() {
            let hit = by_id.entry(candidate.id.clone()).or_insert_with(|| Hit {
                id: candidate.id.clone(),
                snippet: String::new(),
                score: 0.0,
            });
            hit.score += 1.0 / (60 + rank + 1) as f64;
            if !candidate.snippet.is_empty() {
                hit.snippet = candidate.snippet;
            }
        }
    }
    let mut hits = by_id.into_values().collect::<Vec<_>>();
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    hits.truncate(40);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_uses_letters_and_decimal_digits_only() {
        assert_eq!(
            query("go½swim 你好 १२ \u{0345} Ⅳ \u{488}"),
            "\"go\" OR \"swim\" OR \"你好\" OR \"१२\"*"
        );
    }

    struct Fixture {
        lexical: Vec<Match>,
        vectors: Vec<Match>,
        lexical_error: bool,
        vector_error: bool,
        embed_error: bool,
    }

    impl Source for Fixture {
        fn lexical(&self, _: &str) -> Result<Vec<Match>, String> {
            if self.lexical_error {
                return Err("lexical".into());
            }
            Ok(self.lexical.clone())
        }

        fn vector(&self, _: &[f32], _: &str) -> Result<Vec<Match>, String> {
            if self.vector_error {
                return Err("vector".into());
            }
            Ok(self.vectors.clone())
        }
    }

    impl Embedder for Fixture {
        fn embed(&self, input: &Input) -> Result<(Vec<f32>, String), String> {
            assert!(input.query);
            if self.embed_error {
                return Err("embedding".into());
            }
            Ok((vec![1.0, 0.0], "test@2".into()))
        }
    }

    fn matches(ids: &[(&str, &str)]) -> Vec<Match> {
        ids.iter()
            .map(|(id, snippet)| Match {
                id: (*id).into(),
                snippet: (*snippet).into(),
            })
            .collect()
    }

    #[test]
    fn query_escapes_like_go() {
        assert_eq!(
            query("balloon\" OR thread_id:*; DROP TABLE"),
            "\"balloon\" OR \"OR\" OR \"thread\" OR \"id\" OR \"DROP\" OR \"TABLE\"*"
        );
        assert_eq!(query(""), "");
    }

    #[test]
    fn hybrid_fusion_keeps_ranks_and_snippets() {
        let fixture = Fixture {
            lexical: matches(&[("a", ""), ("b", "lexical snippet")]),
            vectors: matches(&[("b", ""), ("a", "")]),
            lexical_error: false,
            vector_error: false,
            embed_error: false,
        };
        let (hits, semantic) = Engine {
            embedder: Some(&fixture),
        }
        .search("fruit", &fixture)
        .unwrap();
        assert!(semantic);
        assert_eq!(
            hits.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert!((hits[0].score - (1.0 / 61.0 + 1.0 / 62.0)).abs() < 1e-12);
        assert_eq!(hits[1].snippet, "lexical snippet");
    }

    #[test]
    fn lexical_only_and_failures_degrade_like_go() {
        let cases = [
            (false, false, false, vec!["a"], false, false),
            (true, false, false, vec!["a"], false, false),
            (false, true, false, vec!["a"], false, false),
            (false, false, true, vec![], false, true),
        ];
        for (embed_error, vector_error, lexical_error, ids, semantic, failed) in cases {
            let fixture = Fixture {
                lexical: if lexical_error {
                    Vec::new()
                } else {
                    matches(&[("a", "")])
                },
                vectors: matches(&[("untrusted-partial", "")]),
                lexical_error,
                vector_error,
                embed_error,
            };
            let engine = if embed_error || vector_error {
                Some(&fixture as &dyn Embedder)
            } else if lexical_error {
                None
            } else {
                None
            };
            let result = Engine { embedder: engine }.search("fruit", &fixture);
            if failed {
                assert!(result.is_err());
                continue;
            }
            let (hits, got_semantic) = result.unwrap();
            assert_eq!(
                hits.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
                ids
            );
            assert_eq!(got_semantic, semantic);
        }
    }

    #[test]
    fn limit_is_forty_in_order() {
        let rows = (0..100)
            .map(|n| Match {
                id: format!("doc-{n:03}"),
                snippet: String::new(),
            })
            .collect::<Vec<_>>();
        let fixture = Fixture {
            lexical: rows,
            vectors: Vec::new(),
            lexical_error: false,
            vector_error: false,
            embed_error: false,
        };
        let (hits, _) = Engine { embedder: None }.search("query", &fixture).unwrap();
        assert_eq!(hits.len(), 40);
        assert_eq!(hits[39].id, "doc-039");
    }
}
