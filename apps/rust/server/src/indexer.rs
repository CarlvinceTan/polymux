use crate::serve::Http;
use polymux_store::{Message, MessageEvent, corpus_text};
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;
use tokio::sync::watch;

// Go's search.Index.Run with no embedding endpoint configured: every second,
// finished messages move into the keyword corpus. Attachment text is read
// straight from disk for text-like types, and everything else waits for the
// extractor providers port, failing exactly as Go fails without one.

const MAX_EXTRACTIONS: u32 = 3;

pub(crate) async fn run(http: Arc<Http>, mut stop: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.tick().await;
    let mut failures: HashMap<String, u32> = HashMap::new();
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
        batch(&http.state, &mut failures);
        drop(admit);
    }
}

fn batch(state: &crate::State, failures: &mut HashMap<String, u32>) {
    let ids = match state.lock().unwrap().pending_index() {
        Ok(ids) => ids,
        Err(error) => {
            eprintln!("index batch: {error}");
            return;
        }
    };
    for id in ids {
        if let Err(error) = ingest(state, failures, &id) {
            eprintln!("index message {id}: {error}");
            if let Err(error) = state.lock().unwrap().index_failed(&id) {
                eprintln!("index batch: {error}");
                return;
            }
        }
    }
}

fn ingest(
    state: &crate::State,
    failures: &mut HashMap<String, u32>,
    id: &str,
) -> Result<(), String> {
    let mut message = {
        let store = state.lock().unwrap();
        let found = store.message_by_id(id).map_err(failure)?;
        found.ok_or_else(|| "message not found".to_owned())?
    };
    prepare(state, failures, &mut message)?;
    // Go still resolves every attachment's stored file before writing, even
    // when nothing is embedded from it.
    for part in message.parts.iter().flatten() {
        if let Some(attachment) = &part.attachment {
            state
                .lock()
                .unwrap()
                .attachment(&attachment.id)
                .map_err(failure)?;
        }
    }
    let text = corpus_text(&message);
    state
        .lock()
        .unwrap()
        .index_message(id, &message.thread_id, &text)
        .map_err(failure)
}

fn prepare(
    state: &crate::State,
    failures: &mut HashMap<String, u32>,
    message: &mut Message,
) -> Result<(), String> {
    for index in 0..message.parts.as_ref().map_or(0, Vec::len) {
        let Some(reference) = message
            .parts
            .as_ref()
            .and_then(|parts| parts[index].attachment.clone())
        else {
            continue;
        };
        let (mut record, path) = state
            .lock()
            .unwrap()
            .attachment(&reference.id)
            .map_err(failure)?;
        let retry = record.indexing_state == "error"
            && failures.get(&record.id).copied().unwrap_or_default() < MAX_EXTRACTIONS;
        let mut changed = false;
        if record.indexing_state == "pending" || retry {
            match extract(&record.mime_type, &path) {
                Ok(text) => {
                    failures.remove(&record.id);
                    record.extracted_text = Some(text);
                    record.indexing_state = "ready".to_owned();
                }
                Err(error) => {
                    *failures.entry(record.id.clone()).or_default() += 1;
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
            state
                .lock()
                .unwrap()
                .note_attachment(&record, event, message.clone())
                .map_err(failure)?;
        }
    }
    Ok(())
}

// packages/search.Extract with no extractor configured.
fn extract(mime: &str, path: &str) -> Result<String, String> {
    if mime.starts_with("text/") || mime == "application/json" || mime == "application/xml" {
        let file = std::fs::File::open(path).map_err(failure)?;
        let mut bytes = Vec::new();
        file.take(1 << 20)
            .read_to_end(&mut bytes)
            .map_err(failure)?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    Err("media extraction tool is not configured".to_owned())
}

fn failure<T: std::fmt::Display>(error: T) -> String {
    error.to_string()
}
