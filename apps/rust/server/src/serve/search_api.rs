use crate::embed::Backend;
use crate::{Body, State, fail, read};
use hyper::{StatusCode, header};
use polymux_search::{Embedder, Engine, Input, Match, Source};
use polymux_store::{Attachment, Message, Store, corpus_text};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

// Go's global search and thread search, over the keyword corpus the indexer
// keeps and, when an embedding endpoint is configured, the vectors it stored.
// With no embedder both stay lexical, the way they are on a Go server with no
// search endpoint configured.

pub(crate) async fn global(
    state: &State,
    search: &Backend,
    query: Option<String>,
    kind: Option<String>,
    thread: Option<String>,
) -> hyper::Response<Body> {
    let query = query.unwrap_or_default().trim().to_owned();
    if query.len() > 2048 {
        return fail(
            StatusCode::BAD_REQUEST,
            "query",
            "Search query is too long.",
        );
    }
    let kind = kind.unwrap_or_default();
    let kind = if kind.is_empty() {
        "all".to_owned()
    } else {
        kind
    };
    if !matches!(
        kind.as_str(),
        "all" | "conversations" | "bots" | "messages" | "media" | "files"
    ) {
        return fail(StatusCode::BAD_REQUEST, "type", "Unknown search type.");
    }
    let scope_thread = thread.unwrap_or_default();
    // The query embedding is fetched before the store lock so the caller never
    // holds it across the endpoint round trip.
    let query_embedding = embed_query(search, &query).await;
    let store = state.lock().unwrap();
    let entities = match store.search_entities() {
        Ok(entities) => entities,
        Err(_) => return mode(server_error(), false),
    };
    let entities: Vec<Entity> = entities
        .into_iter()
        .map(|entity| Entity {
            entry: Entry {
                id: entity.id,
                kind: entity.kind,
                title: entity.title,
                snippet: entity.snippet,
                thread_id: entity.thread_id,
                score: 0.0,
                message_id: None,
                agent_id: Some(entity.agent_id),
                attachment: None,
                message: None,
            },
            body: entity.body,
        })
        .collect();
    let bots: HashSet<&str> = entities
        .iter()
        .filter(|entity| entity.entry.kind == "bots")
        .map(|entity| entity.entry.thread_id.as_str())
        .collect();
    let mut titles: HashMap<&str, &str> = HashMap::new();
    let mut scope: Vec<&Entity> = Vec::new();
    let mut metadata: HashMap<&str, &Entry> = HashMap::new();
    for entity in &entities {
        if entity.entry.kind == "conversations" {
            titles.insert(entity.entry.thread_id.as_str(), entity.entry.title.as_str());
        }
        if kind == "all"
            && entity.entry.kind == "conversations"
            && bots.contains(entity.entry.thread_id.as_str())
        {
            continue;
        }
        if scope_thread.is_empty() && (kind == "all" || kind == entity.entry.kind) {
            scope.push(entity);
            metadata.insert(entity.entry.id.as_str(), &entity.entry);
        }
    }
    if query.is_empty() {
        let listed: Vec<&Entry> = scope.iter().map(|entity| &entity.entry).collect();
        return reply(&listed, false);
    }
    let corpus = Corpus {
        store: &store,
        kind: &kind,
        thread: &scope_thread,
        entities: scope
            .iter()
            .map(|entity| (entity.entry.id.as_str(), entity.body.as_str()))
            .collect(),
    };
    let (hits, semantic) = match (Engine {
        embedder: query_embedding
            .as_ref()
            .map(|frozen| frozen as &dyn Embedder),
    })
    .search(&query, &corpus)
    {
        Ok(found) => found,
        Err(_) => return mode(server_error(), false),
    };
    let mut out: Vec<Entry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for hit in &hits {
        if let Some(entry) = metadata.get(hit.id.as_str()) {
            let mut entry = (*entry).clone();
            entry.score = hit.score;
            out.push(entry);
            continue;
        }
        let message = match store.message_by_id(&hit.id) {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(_) => return mode(server_error(), semantic),
        };
        if store.message_index_state(&hit.id).is_err() {
            return mode(server_error(), semantic);
        }
        let result = Entry {
            id: format!("message/{}", message.id),
            kind: "messages",
            title: titles
                .get(message.thread_id.as_str())
                .copied()
                .unwrap_or_default()
                .to_owned(),
            snippet: snippet(&hit.snippet, &message),
            thread_id: message.thread_id.clone(),
            score: hit.score,
            message_id: Some(message.id.clone()),
            agent_id: None,
            attachment: None,
            message: Some(message.clone()),
        };
        if kind == "all" || kind == "messages" {
            out.push(result.clone());
        }
        for part in message.parts.iter().flatten() {
            let Some(attachment) = &part.attachment else {
                continue;
            };
            if seen.contains(&attachment.id) || kind == "messages" {
                continue;
            }
            let category = if is_media(&attachment.mime_type) {
                "media"
            } else {
                "files"
            };
            if kind != "all" && kind != category {
                continue;
            }
            seen.insert(attachment.id.clone());
            let mut file = result.clone();
            file.id = format!("attachment/{}", attachment.id);
            file.kind = category;
            file.title = attachment.name.clone();
            file.attachment = Some(attachment.clone());
            out.push(file);
        }
    }
    out.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out.truncate(40);
    reply(&out, semantic)
}

pub(crate) async fn thread(
    state: &State,
    search: &Backend,
    id: &str,
    query: Option<String>,
) -> hyper::Response<Body> {
    match state.lock().unwrap().thread(id) {
        Ok(Some(_)) => {}
        Ok(None) => {
            return fail(
                StatusCode::NOT_FOUND,
                "not_found",
                "Conversation not found.",
            );
        }
        Err(_) => return server_error(),
    }
    let query = query.unwrap_or_default().trim().to_owned();
    if query.len() > 2048 {
        return fail(
            StatusCode::BAD_REQUEST,
            "query",
            "Search query is too long.",
        );
    }
    if query.is_empty() {
        return read::json_reply("[]".to_owned());
    }
    let query_embedding = embed_query(search, &query).await;
    let store = state.lock().unwrap();
    let corpus = Corpus {
        store: &store,
        kind: "",
        thread: id,
        entities: Vec::new(),
    };
    let (hits, semantic) = match (Engine {
        embedder: query_embedding
            .as_ref()
            .map(|frozen| frozen as &dyn Embedder),
    })
    .search(&query, &corpus)
    {
        Ok(found) => found,
        Err(_) => return mode(server_error(), false),
    };
    let mut out: Vec<SearchHit> = Vec::new();
    for hit in &hits {
        let message = match store.message_by_id(&hit.id) {
            Ok(Some(message)) => message,
            Ok(None) | Err(_) => return mode(server_error(), false),
        };
        let state_name = match store.message_index_state(&hit.id) {
            Ok(state) => state,
            Err(_) => return mode(server_error(), false),
        };
        let snippet = snippet(&hit.snippet, &message);
        out.push(SearchHit {
            message,
            score: hit.score,
            snippet,
            indexing_state: Some(state_name),
        });
    }
    reply(&out, semantic)
}

/// The query embedding one search ranks against, or nothing when no endpoint is
/// configured or it failed. Go degrades to lexical-only in both cases.
async fn embed_query(search: &Backend, query: &str) -> Option<Query> {
    if query.is_empty() {
        return None;
    }
    let embedder = search.embedder()?;
    let (vector, model) = embedder.embed(query, true).await.ok()?;
    Some(Query { vector, model })
}

/// The embedding already fetched for this query, handed to the engine so it
/// fuses the vector ranks the same way Go fuses a live endpoint's.
struct Query {
    vector: Vec<f32>,
    model: String,
}

impl Embedder for Query {
    fn embed(&self, _: &Input) -> Result<(Vec<f32>, String), String> {
        Ok((self.vector.clone(), self.model.clone()))
    }
}

// Go's snippet, or the first 240 characters of the message when a vector hit
// carries none.
fn snippet(found: &str, message: &Message) -> String {
    if !found.is_empty() {
        return found.to_owned();
    }
    let text = corpus_text(message);
    let letters: Vec<char> = text.chars().collect();
    if letters.len() > 240 {
        return format!("{}…", letters[..240].iter().collect::<String>());
    }
    text
}

fn is_media(mime: &str) -> bool {
    mime.starts_with("image/") || mime.starts_with("video/") || mime.starts_with("audio/")
}

struct Corpus<'a> {
    store: &'a Store,
    kind: &'a str,
    thread: &'a str,
    entities: Vec<(&'a str, &'a str)>,
}

impl Source for Corpus<'_> {
    fn lexical(&self, query: &str) -> Result<Vec<Match>, String> {
        let rows = self
            .store
            .search_lexical(self.kind, self.thread, &polymux_search::query(query))
            .map_err(|_| "search failed".to_owned())?;
        let needle = query.to_lowercase();
        let mut matches: Vec<Match> = self
            .entities
            .iter()
            .filter(|(_, body)| body.to_lowercase().contains(&needle))
            .map(|(id, _)| Match {
                id: (*id).to_owned(),
                snippet: String::new(),
            })
            .collect();
        // Go prepends each entity match, so the last one ends up first.
        matches.reverse();
        matches.extend(rows.into_iter().map(|(id, snippet)| Match { id, snippet }));
        Ok(matches)
    }

    fn vector(&self, values: &[f32], model: &str) -> Result<Vec<Match>, String> {
        let mut rows = self
            .store
            .search_vectors(self.kind, self.thread, values, model)
            .map_err(|_| "search failed".to_owned())?;
        if !self.entities.is_empty() {
            let live: HashMap<&str, &str> = self.entities.iter().copied().collect();
            let ranks = self
                .store
                .search_entity_ranks(model, values)
                .map_err(|_| "search failed".to_owned())?;
            // Only a chat or bot whose stored text still matches its vector may
            // rank, as Go's entityRanks checks.
            rows.extend(
                ranks
                    .into_iter()
                    .filter(|(id, body, _)| live.get(id.as_str()) == Some(&body.as_str()))
                    .map(|(id, _, distance)| (id, distance)),
            );
            rows.sort_by(|left, right| {
                left.1
                    .partial_cmp(&right.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        Ok(rows
            .into_iter()
            .map(|(id, _)| Match {
                id,
                snippet: String::new(),
            })
            .collect())
    }
}

// Go's encoding/json drops the fraction on whole floats; serde keeps it.
fn go_score<S: serde::Serializer>(score: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if score.fract() == 0.0 && score.abs() < 1e21 {
        return serializer.serialize_i64(*score as i64);
    }
    serializer.serialize_f64(*score)
}

// contract.SearchResult, field for field.
#[derive(Clone, Serialize)]
struct Entry {
    id: String,
    kind: &'static str,
    title: String,
    snippet: String,
    #[serde(rename = "threadID")]
    thread_id: String,
    #[serde(serialize_with = "go_score")]
    score: f64,
    #[serde(rename = "messageID", skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    #[serde(rename = "agentID", skip_serializing_if = "Option::is_none")]
    agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attachment: Option<Attachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<Message>,
}

struct Entity {
    entry: Entry,
    body: String,
}

// contract.SearchHit.
#[derive(Serialize)]
struct SearchHit {
    message: Message,
    #[serde(serialize_with = "go_score")]
    score: f64,
    snippet: String,
    #[serde(rename = "indexingState", skip_serializing_if = "Option::is_none")]
    indexing_state: Option<String>,
}

fn reply(items: &impl Serialize, semantic: bool) -> hyper::Response<Body> {
    let json = polymux_settings::to_json(items).unwrap_or_default();
    mode(read::json_reply(json), semantic)
}

fn mode(mut reply: hyper::Response<Body>, semantic: bool) -> hyper::Response<Body> {
    reply.headers_mut().insert(
        header::HeaderName::from_static("x-polymux-search"),
        header::HeaderValue::from_static(if semantic { "hybrid" } else { "lexical" }),
    );
    reply
}

fn server_error() -> hyper::Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}
