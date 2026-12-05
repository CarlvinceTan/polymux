//! Go's `packages/search` backend: the optional embedding endpoint, the
//! llama-server it can own, and the media-text extractor. Each piece stays off
//! unless its environment variable is set, so search stays lexical on a server
//! with no provider, exactly as Go's zero `Backend` does.

use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

const MODEL: &str = "google/embeddinggemma-2";
const DIMS: usize = 768;
const REQUEST: Duration = Duration::from_secs(120);
const EXTRACT: Duration = Duration::from_secs(180);
const READY: Duration = Duration::from_secs(90);
const REPLY_LIMIT: usize = 4 << 20;
// EmbeddingGemma steers retrieval with a task prefix, so queries and documents
// are kept apart. Media input is never prefixed.
const QUERY_PREFIX: &str = "task: search result | query: ";
const DOCUMENT_PREFIX: &str = "title: none | text: ";

/// The configured search providers. Empty fields stay off, as in Go.
pub(crate) struct Backend {
    embedder: Option<Embedder>,
    extractor: Option<Extractor>,
    // Owns the embedding server so shutdown stops it; never read afterwards.
    _llama: Option<Llama>,
}

impl Backend {
    pub(crate) fn embedder(&self) -> Option<&Embedder> {
        self.embedder.as_ref()
    }

    pub(crate) fn extractor(&self) -> Option<&Extractor> {
        self.extractor.as_ref()
    }
}

/// A media file the caller already authorized.
pub(crate) struct Asset {
    pub(crate) path: String,
    pub(crate) mime_type: String,
}

/// Targets an EmbeddingGemma-compatible endpoint and returns a vector with the
/// model and size key its stored rows are indexed under.
pub(crate) struct Embedder {
    url: String,
    model: String,
    dims: usize,
    client: reqwest::Client,
}

impl Embedder {
    /// Normalizes the requested vector prefix and answers Go's `model@dims` key.
    pub(crate) async fn embed(
        &self,
        text: &str,
        query: bool,
    ) -> Result<(Vec<f32>, String), String> {
        // EmbeddingGemma keeps queries and documents apart with a task prefix.
        let text = if query {
            format!("{QUERY_PREFIX}{text}")
        } else {
            format!("{DOCUMENT_PREFIX}{text}")
        };
        let request = if self.url.ends_with("/embeddings") {
            json!({"input": text, "model": self.model, "dimensions": self.dims})
        } else {
            json!({"text": text, "attachments": [], "query": query})
        };
        let response = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .body(request.to_string())
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("index provider returned HTTP {}", status.as_u16()));
        }
        let body = limited(response, REPLY_LIMIT).await?;
        let mut reply: Reply = serde_json::from_slice(&body).map_err(|error| error.to_string())?;
        let mut vector = std::mem::take(&mut reply.embedding);
        if vector.is_empty() && !reply.data.is_empty() {
            vector = std::mem::take(&mut reply.data[0].embedding);
        }
        if vector.len() < self.dims {
            return Err(format!(
                "embedding has {} dimensions, need {}",
                vector.len(),
                self.dims
            ));
        }
        vector.truncate(self.dims);
        let mut norm = 0.0f64;
        for value in &vector {
            if !value.is_finite() {
                return Err("invalid embedding".to_owned());
            }
            norm += f64::from(*value) * f64::from(*value);
        }
        if norm == 0.0 {
            return Err("empty embedding".to_owned());
        }
        norm = norm.sqrt();
        for value in &mut vector {
            *value /= norm as f32;
        }
        // The server names the model it actually ran, so a swapped GGUF cannot
        // be scored against older vectors, and the size is part of the key
        // because vectors of another size cannot be compared.
        let model = reply.model.unwrap_or_else(|| self.model.clone());
        Ok((vector, format!("{model}@{}", self.dims)))
    }
}

#[derive(Deserialize)]
struct Reply {
    #[serde(default)]
    embedding: Vec<f32>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    data: Vec<ReplyRow>,
}

#[derive(Deserialize)]
struct ReplyRow {
    #[serde(default)]
    embedding: Vec<f32>,
}

/// Reads a bounded reply, as Go decodes through `io.LimitReader`.
async fn limited(mut response: reqwest::Response, cap: usize) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        body.extend_from_slice(&chunk);
        if body.len() > cap {
            return Err("index provider reply is too large".to_owned());
        }
    }
    Ok(body)
}

/// Runs the media-text tool: `<bin> <path> <mime type>`, answering its
/// `{"text": ...}` result.
pub(crate) struct Extractor {
    bin: String,
    timeout: Duration,
}

impl Extractor {
    pub(crate) async fn extract(&self, asset: &Asset) -> Result<String, String> {
        let mut command = tokio::process::Command::new(&self.bin);
        command
            .arg(&asset.path)
            .arg(&asset.mime_type)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null());
        let output = tokio::time::timeout(self.timeout, command.output())
            .await
            .map_err(|_| "media-text: timed out".to_owned())?
            .map_err(|error| format!("media-text: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "media-text: {} ({})",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        #[derive(Deserialize)]
        struct Text {
            #[serde(default)]
            text: String,
        }
        serde_json::from_slice::<Text>(&output.stdout)
            .map(|text| text.text)
            .map_err(|error| format!("media-text output: {error}"))
    }
}

/// The llama-server Polymux spawns to embed on this machine.
struct Llama {
    child: tokio::process::Child,
    url: String,
}

impl Llama {
    async fn start(bin: &str, model: &str, projector: &str) -> Result<Self, String> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|error| format!("embedding server port: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        drop(listener);
        let mut command = tokio::process::Command::new(bin);
        command
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--embeddings",
            ])
            .kill_on_drop(true)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        if model.is_empty() {
            command.arg("--embd-gemma-default");
        } else {
            command.args(["-m", model]);
        }
        if !projector.is_empty() {
            command.args(["--mmproj", projector]);
        }
        let child = command
            .spawn()
            .map_err(|error| format!("start embedding server: {error}"))?;
        let mut process = Self {
            child,
            url: format!("http://127.0.0.1:{port}/v1/embeddings"),
        };
        match process.ready(port).await {
            Ok(()) => Ok(process),
            Err(error) => Err(format!("embedding server did not become healthy: {error}")),
        }
    }

    async fn ready(&mut self, port: u16) -> Result<(), String> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .map_err(|error| error.to_string())?;
        let health = format!("http://127.0.0.1:{port}/health");
        let deadline = tokio::time::Instant::now() + READY;
        let mut last = String::from("no health check answered");
        loop {
            if let Ok(response) = client.get(&health).send().await {
                if response.status().is_success() {
                    return Ok(());
                }
                last = format!("health check returned HTTP {}", response.status().as_u16());
            }
            // A binary that exits on its own arguments never becomes healthy.
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return Err("process exited before it was ready".to_owned());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(last);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

impl Drop for Llama {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id() {
            // SIGTERM first, as Go's Close asks the child to stop.
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        }
    }
}

/// Configures the optional providers from the environment Go reads.
pub(crate) async fn start() -> Result<Backend, String> {
    let mut backend = Backend {
        embedder: None,
        extractor: None,
        _llama: None,
    };
    let llama = std::env::var("POLYMUX_LLAMA").unwrap_or_default();
    let url = std::env::var("POLYMUX_EMBED_URL").unwrap_or_default();
    if !llama.is_empty() {
        let model = std::env::var("POLYMUX_EMBED_MODEL").unwrap_or_default();
        let projector = std::env::var("POLYMUX_EMBED_MMPROJ").unwrap_or_default();
        let process = Llama::start(&llama, &model, &projector).await?;
        // A loopback llama-server is never redirected.
        let client = reqwest::Client::builder()
            .timeout(REQUEST)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        backend.embedder = Some(Embedder {
            url: process.url.clone(),
            model: MODEL.to_owned(),
            dims: DIMS,
            client,
        });
        backend._llama = Some(process);
    } else if !url.is_empty() {
        let client = reqwest::Client::builder()
            .timeout(REQUEST)
            .build()
            .map_err(|error| error.to_string())?;
        backend.embedder = Some(Embedder {
            url,
            model: MODEL.to_owned(),
            dims: DIMS,
            client,
        });
    }
    let extractor = std::env::var("POLYMUX_EXTRACTOR").unwrap_or_default();
    if !extractor.is_empty() {
        backend.extractor = Some(Extractor {
            bin: extractor,
            timeout: EXTRACT,
        });
    }
    Ok(backend)
}
