use crate::embed::{Asset, Backend};
use crate::serve::Http;
use polymux_store::{Message, MessageEvent, Store, corpus_text};
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

// Go's search.Index.Run: every second, finished messages move into the corpus.
// Attachment text is read straight from disk for text-like types and delegated
// to the extractor tool for the rest. With an embedding endpoint configured the
// same pass also stores vectors in media_vectors and search_entities, and both
// search routes then rank semantically; without one every step is keyword-only,
// exactly as it is on a Go server with no provider.

const MAX_EXTRACTIONS: u32 = 3;
const REINDEX: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(60);

pub(crate) async fn run(http: Arc<Http>, mut stop: watch::Receiver<bool>) {
    let mut worker = Worker {
        http: &http,
        failures: HashMap::new(),
        model: None,
        retry_at: None,
    };
    // Go prepares semantic rows and identifies the model before the first pass.
    if worker.search().embedder().is_some() {
        if let Err(error) = worker.state().prepare_semantic() {
            eprintln!("prepare semantic index: {error}");
        }
        if let Err(error) = worker.reindex(true).await {
            eprintln!("reindex stale vectors: {error}");
        }
    }
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.tick().await;
    loop {
        tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => return,
            _ = tick.tick() => {}
        }
        let Some(maintenance) = http.maintenance.as_ref() else {
            continue;
        };
        // Go admits the batch through the same gate as conversation turns.
        let Ok(Some(((), admit))) = maintenance.claim(|| Ok::<_, rusqlite::Error>(Some(()))) else {
            continue;
        };
        if let Err(error) = worker.batch().await {
            eprintln!("index batch: {error}");
        }
        drop(admit);
    }
}

struct Worker<'a> {
    http: &'a Http,
    failures: HashMap<String, u32>,
    /// The model the endpoint identified, once a pass has asked it.
    model: Option<String>,
    retry_at: Option<tokio::time::Instant>,
}

impl Worker<'_> {
    fn state(&self) -> std::sync::MutexGuard<'_, Store> {
        self.http.state.lock().unwrap()
    }

    fn search(&self) -> &Backend {
        &self.http.search
    }

    async fn batch(&mut self) -> Result<(), String> {
        if self.search().embedder().is_some() {
            self.retry()?;
        }
        let ids = self.state().pending_index().map_err(failure)?;
        for id in ids {
            if let Err(error) = self.ingest(&id).await {
                eprintln!("index message {id}: {error}");
                if let Err(error) = self.state().index_failed(&id) {
                    return Err(failure(error));
                }
            }
        }
        if self.search().embedder().is_some() {
            self.reindex(false).await?;
        }
        self.index_entities().await
    }

    /// Requeues failed rows once nothing is left to index, at most once a minute.
    fn retry(&mut self) -> Result<(), String> {
        if self
            .retry_at
            .is_some_and(|at| tokio::time::Instant::now() < at)
        {
            return Ok(());
        }
        self.state().retry_errors().map_err(failure)?;
        self.retry_at = Some(tokio::time::Instant::now() + RETRY);
        Ok(())
    }

    /// Rebuilds the entity list for the current model, once unless forced.
    async fn reindex(&mut self, force: bool) -> Result<(), String> {
        if !force && self.model.is_some() {
            return Ok(());
        }
        self.model = None;
        let Some(embedder) = self.search().embedder() else {
            return Ok(());
        };
        let (_, model) =
            tokio::time::timeout(REINDEX, embedder.embed("Polymux search index", false))
                .await
                .map_err(|_| "identify embedding model: timed out".to_owned())?
                .map_err(|error| format!("identify embedding model: {error}"))?;
        self.state().reindex_stale(&model).map_err(failure)?;
        self.model = Some(model);
        Ok(())
    }

    /// Embeds any chat or bot whose stored text changed.
    async fn index_entities(&mut self) -> Result<(), String> {
        let Some(embedder) = self.search().embedder() else {
            return Ok(());
        };
        let entities = self.state().search_entities().map_err(failure)?;
        let bodies = self.state().entity_bodies().map_err(failure)?;
        for entity in entities {
            if bodies
                .get(&entity.id)
                .is_some_and(|body| *body == entity.body)
            {
                continue;
            }
            let (vector, model) = embedder.embed(&entity.body, false).await?;
            self.state()
                .upsert_entity(&entity.id, &entity.thread_id, &entity.body, &vector, &model)
                .map_err(failure)?;
        }
        Ok(())
    }

    async fn ingest(&mut self, id: &str) -> Result<(), String> {
        let mut message = self
            .state()
            .message_by_id(id)
            .map_err(failure)?
            .ok_or_else(|| "message not found".to_owned())?;
        self.prepare(&mut message).await?;
        // Go still resolves every attachment's stored file before writing, so a
        // phantom attachment fails the message even though nothing is read.
        let mut assets = Vec::new();
        for part in message.parts.iter().flatten() {
            if let Some(attachment) = &part.attachment {
                let (record, path) = self.state().attachment(&attachment.id).map_err(failure)?;
                assets.push(Asset {
                    path,
                    mime_type: record.mime_type,
                });
            }
        }
        let text = corpus_text(&message);
        let Some(embedder) = self.search().embedder() else {
            return self
                .state()
                .index_message(id, &message.thread_id, &text)
                .map_err(failure);
        };
        // Go commits the keyword side first and the vector second, so a failed
        // embedding leaves the message indexed for keywords only and queued as
        // an error for the next retry.
        self.state()
            .index_text(id, &message.thread_id, &text)
            .map_err(failure)?;
        let (vector, model) = embedder.embed_media(&text, &assets, false).await?;
        self.state()
            .index_vector(id, &message.thread_id, &vector, &model)
            .map_err(failure)
    }

    async fn prepare(&mut self, message: &mut Message) -> Result<(), String> {
        for index in 0..message.parts.as_ref().map_or(0, Vec::len) {
            let Some(reference) = message
                .parts
                .as_ref()
                .and_then(|parts| parts[index].attachment.clone())
            else {
                continue;
            };
            let (mut record, path) = self.state().attachment(&reference.id).map_err(failure)?;
            let retry = record.indexing_state == "error"
                && self.failures.get(&record.id).copied().unwrap_or_default() < MAX_EXTRACTIONS;
            let mut changed = false;
            if record.indexing_state == "pending" || retry {
                // Media that came in through a channel is read in the sandbox.
                let channel = self.state().is_channel_media(&record.id);
                match self.extract(&record.mime_type, &path, channel).await {
                    Ok(text) => {
                        self.failures.remove(&record.id);
                        record.extracted_text = Some(text);
                        record.indexing_state = "ready".to_owned();
                    }
                    Err(error) => {
                        *self.failures.entry(record.id.clone()).or_default() += 1;
                        record.indexing_state = "error".to_owned();
                        eprintln!("extract attachment {}: {error}", record.id);
                    }
                }
                changed = true;
            }
            // Go replaces the part with the stored record, changed or not.
            if let Some(parts) = message.parts.as_mut() {
                parts[index].attachment = Some(record.clone());
            }
            if changed {
                let event = MessageEvent {
                    conversation_id: message.thread_id.clone(),
                    kind: "message.attachment".to_owned(),
                    message_id: Some(message.id.clone()),
                    attachment: Some(record.clone()),
                    ..Default::default()
                };
                self.state()
                    .note_attachment(&record, event, message.clone())
                    .map_err(failure)?;
            }
        }
        Ok(())
    }

    /// packages/search.Extract: up to 1 MiB of plain text, else the extractor.
    async fn extract(&self, mime: &str, path: &str, sandboxed: bool) -> Result<String, String> {
        if mime.starts_with("text/") || mime == "application/json" || mime == "application/xml" {
            let file = std::fs::File::open(path).map_err(failure)?;
            let mut bytes = Vec::new();
            file.take(1 << 20)
                .read_to_end(&mut bytes)
                .map_err(failure)?;
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        let asset = Asset {
            path: path.to_owned(),
            mime_type: mime.to_owned(),
        };
        if sandboxed {
            let extractor = crate::embed::Extractor::configured()
                .ok_or_else(|| "media extraction tool is not configured".to_owned())?;
            return extractor.extract_sandboxed(&asset).await;
        }
        let extractor = self
            .search()
            .extractor()
            .ok_or_else(|| "media extraction tool is not configured".to_owned())?;
        extractor.extract(&asset).await
    }
}

fn failure<T: std::fmt::Display>(error: T) -> String {
    error.to_string()
}
