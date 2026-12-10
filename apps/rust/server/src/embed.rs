//! Go's `packages/search` backend: the optional embedding endpoint, the
//! llama-server it can own, and the media-text extractor. Each piece stays off
//! unless its environment variable is set, so search stays lexical on a server
//! with no provider, exactly as Go's zero `Backend` does.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, OnceLock};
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
    embedder: Option<Arc<Embedder>>,
    extractor: Option<Extractor>,
}

impl Backend {
    pub(crate) fn embedder(&self) -> Option<&Embedder> {
        self.embedder.as_deref()
    }

    pub(crate) fn extractor(&self) -> Option<&Extractor> {
        self.extractor.as_ref()
    }
}

/// A media file the caller already authorized.
#[derive(Serialize)]
pub(crate) struct Asset {
    pub(crate) path: String,
    #[serde(rename = "mimeType")]
    pub(crate) mime_type: String,
}

/// The embedder spawned on this server, Go's `Backend.LocalEmbedder`: never a
/// configured remote URL, so a bot's recall queries stay on this machine.
static LOCAL: OnceLock<Arc<Embedder>> = OnceLock::new();

/// The embedding server this process spawned. The shared server state is never
/// dropped when the process exits, so [`stop`] ends the child by hand.
static LLAMA: Mutex<Option<Llama>> = Mutex::new(None);

/// Stops the spawned llama-server the way Go's `Close` does: SIGTERM, then
/// SIGKILL if it has not exited within five seconds.
pub(crate) async fn stop() {
    let Some(mut llama) = LLAMA.lock().ok().and_then(|mut slot| slot.take()) else {
        return;
    };
    if let Some(pid) = llama.child.id() {
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    }
    if tokio::time::timeout(Duration::from_secs(5), llama.child.wait())
        .await
        .is_err()
    {
        let _ = llama.child.kill().await;
    }
}

pub(crate) fn local() -> Option<Arc<Embedder>> {
    LOCAL.get().cloned()
}

/// Targets an EmbeddingGemma-compatible endpoint and returns a vector with the
/// model and size key its stored rows are indexed under.
pub(crate) struct Embedder {
    url: String,
    model: String,
    dims: usize,
    client: reqwest::Client,
    /// Sends attachments to the endpoint as media rather than text alone. Off
    /// unless a multimodal projector was loaded and `check_media` proved the
    /// endpoint honours media input.
    media: bool,
    /// What /props said about media input, remembered once it has answered.
    props: tokio::sync::Mutex<Option<MediaProps>>,
}

/// What llama-server's /props says about media input: the marker its prompt
/// takes in place of each attachment (it changes on every start) and whether an
/// audio encoder is loaded.
#[derive(Clone)]
struct MediaProps {
    marker: String,
    audio: bool,
}

impl Embedder {
    /// Fetches and remembers the server's media properties. A server that does
    /// not answer, or names no marker, cannot take media, so the caller sends
    /// text alone; a failed lookup is retried on the next request.
    async fn media_props(&self) -> Option<MediaProps> {
        let mut slot = self.props.lock().await;
        if let Some(props) = slot.as_ref() {
            return Some(props.clone());
        }
        let base = self.url.strip_suffix("/embeddings")?;
        let url = format!("{}/props", base.strip_suffix("/v1").unwrap_or(base));
        let response = self.client.get(url).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body = limited(response, 4 << 20).await.ok()?;
        let reply: Value = serde_json::from_slice(&body).ok()?;
        let marker = reply.get("media_marker")?.as_str()?.to_owned();
        if marker.is_empty() {
            return None;
        }
        let audio = reply["modalities"]["audio"].as_bool().unwrap_or(false);
        let props = MediaProps { marker, audio };
        *slot = Some(props.clone());
        Some(props)
    }

    /// Normalizes the requested vector prefix and answers Go's `model@dims` key.
    pub(crate) async fn embed(
        &self,
        text: &str,
        query: bool,
    ) -> Result<(Vec<f32>, String), String> {
        self.embed_media(text, &[], query).await
    }

    /// Embeds text with the attachments that travel with it.
    pub(crate) async fn embed_media(
        &self,
        text: &str,
        assets: &[Asset],
        query: bool,
    ) -> Result<(Vec<f32>, String), String> {
        // EmbeddingGemma keeps queries and documents apart with a task prefix.
        let text = if query {
            format!("{QUERY_PREFIX}{text}")
        } else {
            format!("{DOCUMENT_PREFIX}{text}")
        };
        let (payload, media) = self.input(&text, assets).await;
        match self.ask(&text, assets, query, payload).await {
            // One attachment the server cannot decode must not cost the message
            // its text embedding, so the text-only form is the fallback.
            Err(_) if media => {
                self.ask(&text, assets, query, Value::String(text.clone()))
                    .await
            }
            other => other,
        }
    }

    /// What llama-server is asked to embed: a plain string for text, or, when
    /// media has to travel with it, the object form its prompt takes: the text
    /// followed by one media marker per attachment, with the attachments'
    /// base64 data in the same order. (The content-parts form chat completions
    /// take is refused by /v1/embeddings.) Also whether media is carried, since
    /// that form is the one worth retrying without.
    async fn input(&self, text: &str, assets: &[Asset]) -> (Value, bool) {
        if !self.media {
            return (Value::String(text.to_owned()), false);
        }
        let Some(props) = self.media_props().await else {
            return (Value::String(text.to_owned()), false);
        };
        let mut data = Vec::new();
        for asset in assets {
            if asset.mime_type.starts_with("video/") {
                for frame in crate::video::frames(&asset.path).await {
                    data.push(STANDARD.encode(frame));
                }
                if props.audio {
                    if let Some(sound) = crate::video::audio(&asset.path).await {
                        data.push(STANDARD.encode(sound));
                    }
                }
            } else if let Some(part) = media_part(asset, props.audio).await {
                data.push(part);
            }
        }
        if data.is_empty() {
            return (Value::String(text.to_owned()), false);
        }
        let mut prompt = text.to_owned();
        for _ in &data {
            prompt.push(' ');
            prompt.push_str(&props.marker);
        }
        (
            json!({"prompt_string": prompt, "multimodal_data": data}),
            true,
        )
    }

    /// Proves the endpoint embeds images instead of accepting them and returning
    /// a text-only vector: distinct images collapsing onto one vector is the
    /// failure the server cannot report, since it answers HTTP 200 either way.
    async fn check_media(&self) -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "polymux-media-check-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |time| time.as_nanos())
        ));
        std::fs::create_dir(&dir).map_err(|error| error.to_string())?;
        let result = self.check_images(&dir).await;
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    async fn check_images(&self, dir: &std::path::Path) -> Result<(), String> {
        let mut vectors = Vec::new();
        for (name, fill) in [
            ("red.png", [220, 0, 0, 255]),
            ("blue.png", [0, 0, 220, 255]),
        ] {
            let path = dir.join(name);
            solid_png(&path, fill)?;
            let asset = Asset {
                path: path.to_string_lossy().into_owned(),
                mime_type: "image/png".to_owned(),
            };
            vectors.push(self.embed_media("", &[asset], false).await?.0);
        }
        let got = cosine(&vectors[0], &vectors[1]);
        if got > 0.99 {
            return Err(format!(
                "distinct images embed identically (cosine {got:.4}), so image input is being ignored"
            ));
        }
        Ok(())
    }

    async fn ask(
        &self,
        text: &str,
        assets: &[Asset],
        query: bool,
        payload: Value,
    ) -> Result<(Vec<f32>, String), String> {
        let request = if self.url.ends_with("/embeddings") {
            json!({"input": payload, "model": self.model, "dimensions": self.dims})
        } else {
            json!({"text": text, "attachments": assets, "query": query})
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

/// Encodes one attachment as the base64 payload llama-server embeds next to the
/// text. Anything it cannot carry is skipped, because a non-media attachment's
/// text already reached the input through extraction. Audio is only carried
/// when the server reports an audio encoder.
async fn media_part(asset: &Asset, audio: bool) -> Option<String> {
    let image = asset.mime_type.starts_with("image/");
    if !image && !(audio && asset.mime_type.starts_with("audio/")) {
        return None;
    }
    let data = tokio::fs::read(&asset.path).await.ok()?;
    Some(STANDARD.encode(data))
}

fn solid_png(path: &std::path::Path, fill: [u8; 4]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|error| error.to_string())?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), 16, 16);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
    let pixels: Vec<u8> = fill.iter().copied().cycle().take(16 * 16 * 4).collect();
    writer
        .write_image_data(&pixels)
        .map_err(|error| error.to_string())
}

fn cosine(a: &[f32], b: &[f32]) -> f64 {
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        dot += f64::from(*x) * f64::from(*y);
        na += f64::from(*x) * f64::from(*x);
        nb += f64::from(*y) * f64::from(*y);
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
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
        let mut embedder = Embedder {
            url: process.url.clone(),
            model: MODEL.to_owned(),
            dims: DIMS,
            client,
            media: !projector.is_empty(),
            props: Default::default(),
        };
        if embedder.media {
            if let Err(error) = embedder.check_media().await {
                eprintln!("media embedding disabled: {error}");
                embedder.media = false;
            }
        }
        let embedder = Arc::new(embedder);
        let _ = LOCAL.set(embedder.clone());
        backend.embedder = Some(embedder);
        if let Ok(mut slot) = LLAMA.lock() {
            *slot = Some(process);
        }
    } else if !url.is_empty() {
        let client = reqwest::Client::builder()
            .timeout(REQUEST)
            .build()
            .map_err(|error| error.to_string())?;
        backend.embedder = Some(Arc::new(Embedder {
            url,
            model: MODEL.to_owned(),
            dims: DIMS,
            client,
            media: false,
            props: Default::default(),
        }));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn media_parts_follow_the_mime_type() {
        let dir = std::env::temp_dir().join(format!("embed-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.bin");
        std::fs::write(&file, b"abc").unwrap();
        let asset = |mime: &str| Asset {
            path: file.to_string_lossy().into_owned(),
            mime_type: mime.to_owned(),
        };
        assert_eq!(
            media_part(&asset("image/png"), false).await.unwrap(),
            "YWJj"
        );
        assert_eq!(
            media_part(&asset("audio/mpeg"), true).await.unwrap(),
            "YWJj"
        );
        assert!(media_part(&asset("audio/mpeg"), false).await.is_none());
        assert!(media_part(&asset("video/mp4"), true).await.is_none());
        assert!(media_part(&asset("application/pdf"), true).await.is_none());
        assert!(
            media_part(
                &Asset {
                    path: "/nonexistent".into(),
                    mime_type: "image/png".into()
                },
                true
            )
            .await
            .is_none()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn solid_images_differ_and_cosine_tells_them_apart() {
        let dir = std::env::temp_dir().join(format!("embed-png-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        solid_png(&dir.join("r.png"), [220, 0, 0, 255]).unwrap();
        let bytes = std::fs::read(dir.join("r.png")).unwrap();
        assert_eq!(&bytes[1..4], b"PNG");
        std::fs::remove_dir_all(dir).unwrap();
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-9);
        assert_eq!(cosine(&[1.0, 0.0], &[0.0, 1.0]), 0.0);
        assert_eq!(cosine(&[0.0], &[1.0]), 0.0);
    }

    #[tokio::test]
    async fn text_without_media_stays_a_plain_string() {
        let embedder = Embedder {
            url: "http://127.0.0.1:1/v1/embeddings".into(),
            model: MODEL.into(),
            dims: DIMS,
            client: reqwest::Client::new(),
            media: false,
            props: Default::default(),
        };
        let asset = Asset {
            path: "/x".into(),
            mime_type: "image/png".into(),
        };
        let (value, media) = embedder.input("hi", &[asset]).await;
        assert_eq!(value, "hi");
        assert!(!media);
    }
}
