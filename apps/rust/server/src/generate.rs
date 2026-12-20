//! Go's `generate_image` and `generate_video` tools and the background worker that finishes their
//! jobs. A job is journaled under `media-jobs/` before it is submitted, so a crash or a lost
//! response never pays for a second one.
use crate::State;
use crate::octet::output::{Sink, publish_file};
use crate::octet::tools::credential_origin;
use crate::serve::attachment::upload::mime;
use base64::{Engine, engine::general_purpose::STANDARD};
use polymux_providers::{Keychain, SecretStore, generates, key_id, usable};
use polymux_settings::Provider;
use polymux_store::{Attachment, CredentialError, CredentialStore, Message, MessageEvent, Part};
use reqwest::{Method, redirect::Policy};
use ring::digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    error::Error,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const OUTPUT_LIMIT: u64 = 128 << 20;
const OMNI: &str = "gemini-omni-1.2-flash";
const RETRY: i64 = 30;
const TICK: i64 = 10;

/// All sessions and the worker share the journal lock, including calls recovered after a reconnect.
static JOBS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn fail<T>(text: impl Into<String>) -> Result<T> {
    Err(text.into().into())
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub(crate) struct Job {
    #[serde(default)]
    id: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    conversation: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    provider: String,
    #[serde(rename = "type", default)]
    provider_type: String,
    #[serde(rename = "baseURL", default)]
    base_url: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    call: String,
    #[serde(default)]
    delivered: bool,
    #[serde(rename = "nextAt", default, skip_serializing_if = "is_zero")]
    next_at: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    operation: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    mime: String,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Input {
    prompt: String,
    job_id: String,
}

/// What a generation call can reach: the data directory, the settings, the secrets and the journal.
#[derive(Clone)]
pub(crate) struct Env {
    pub(crate) data: PathBuf,
    pub(crate) secrets: Option<Arc<Mutex<CredentialStore>>>,
    pub(crate) state: State,
}

struct Choice {
    provider: Provider,
    model: String,
}

/// Request headers, named without regard to case like Go's `http.Header`.
#[derive(Clone, Default)]
struct Headers(Vec<(String, String)>);

impl Headers {
    fn set(&mut self, name: &str, value: &str) {
        self.0.retain(|(have, _)| !have.eq_ignore_ascii_case(name));
        self.0.push((name.to_owned(), value.to_owned()));
    }

    fn get(&self, name: &str) -> &str {
        self.0
            .iter()
            .find(|(have, _)| have.eq_ignore_ascii_case(name))
            .map_or("", |(_, value)| value)
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Env {
    fn jobs_dir(&self) -> PathBuf {
        self.data.join("media-jobs")
    }

    /// Go's `mediaTool.candidates`: the usable models in the order the settings give; auto takes
    /// every one in provider order.
    fn candidates(&self, kind: &str) -> Result<Vec<Choice>> {
        let capability = format!("{kind}-gen");
        let settings = polymux_settings::Store::open(&self.data.join("settings.json"))
            .map_err(|error| error.to_string())?;
        let snapshot = settings.snapshot();
        let order = if kind == "video" {
            snapshot.video_order
        } else {
            snapshot.image_order
        };
        let available = settings.providers();
        let mut found = Vec::new();
        let mut unsupported: Option<String> = None;
        let mut consider = |provider: &Provider, model: &polymux_settings::ProviderModel| {
            if !usable(provider)
                || !model.enabled
                || !model.tags.0.iter().flatten().any(|tag| *tag == capability)
            {
                return;
            }
            if let Err(error) = adapter(&provider.kind, kind) {
                unsupported = Some(error);
                return;
            }
            found.push(Choice {
                provider: provider.clone(),
                model: model.id.clone(),
            });
        };
        if order.mode == "custom" {
            for step in order.models.0.iter().flatten() {
                for provider in &available {
                    for model in provider.models.0.iter().flatten() {
                        if provider.id == step.provider && model.id == step.model {
                            consider(provider, model);
                        }
                    }
                }
            }
        } else {
            for provider in &available {
                for model in provider.models.0.iter().flatten() {
                    consider(provider, model);
                }
            }
        }
        if !found.is_empty() {
            return Ok(found);
        }
        if let Some(error) = unsupported {
            return fail(error);
        }
        fail(format!(
            "no enabled {capability} provider/model is configured for native generation"
        ))
    }

    fn job_provider(&self, job: &Job) -> Result<Provider> {
        let settings = polymux_settings::Store::open(&self.data.join("settings.json"))
            .map_err(|error| error.to_string())?;
        for provider in settings.providers() {
            if provider.id == job.provider
                && usable(&provider)
                && provider.kind == job.provider_type
                && provider.base_url.trim_end_matches('/') == job.base_url
            {
                credential_origin(&job.base_url)?;
                adapter(&job.provider_type, &job.kind)?;
                return Ok(provider);
            }
        }
        fail(
            "media job provider changed or is disabled; restore its original provider configuration to check this job",
        )
    }

    /// Go's `mediaTool.headers`: the provider's own headers, else its saved key.
    fn headers(&self, owner: &str, provider: &Provider) -> Result<Headers> {
        let mut headers = Headers::default();
        for (name, value) in provider.headers.0.iter().flatten() {
            headers.set(name, value);
        }
        if !headers.get("Authorization").is_empty()
            || (provider.kind == "gemini" && !headers.get("x-goog-api-key").is_empty())
        {
            return Ok(headers);
        }
        let mut keys = Keychain::new(self.data.join("provider-keys"));
        let key = match keys.get(&key_id(provider)) {
            Ok(key) if !key.is_empty() => Some(String::from_utf8_lossy(&key).into_owned()),
            _ => self
                .credential(owner, &provider.id, &provider.base_url)
                .ok(),
        };
        let Some(key) = key.filter(|key| !key.trim().is_empty()) else {
            return fail(format!(
                "credential {} is unavailable; use request_secret for origin {}",
                provider.id, provider.base_url
            ));
        };
        if provider.kind == "gemini" {
            headers.set("x-goog-api-key", &key);
        } else {
            headers.set("Authorization", &format!("Bearer {key}"));
        }
        Ok(headers)
    }

    /// Go's `Server.credential`: a saved secret, only for the origin it is bound to.
    fn credential(&self, owner: &str, name: &str, origin: &str) -> Result<String> {
        let unavailable =
            || format!("credential {name} is unavailable; use request_secret for this provider");
        let secrets = self.secrets.as_ref().ok_or_else(unavailable)?;
        let value = {
            let store = self.state.lock().unwrap();
            secrets.lock().unwrap().get(&store, owner, name)
        };
        let value = match value {
            Ok(value) => value,
            Err(CredentialError::Missing) | Err(_) => return fail(unavailable()),
        };
        if value.is_ssh() {
            return fail("credential is an SSH key; commands reach it through SSH_AUTH_SOCK");
        }
        match credential_origin(origin) {
            Ok(want) if value.allows(&want) => Ok(value.value),
            _ => fail("credential is bound to another origin"),
        }
    }
}

fn adapter(provider: &str, kind: &str) -> std::result::Result<(), String> {
    if generates(provider).contains(&format!("{kind}-gen").as_str()) {
        return Ok(());
    }
    Err(format!(
        "native {kind} generation is not supported for provider type {provider}"
    ))
}

/// Go's `url.PathEscape`.
fn path_escape(text: &str) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    const KEEP: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~')
        .remove(b'$')
        .remove(b'&')
        .remove(b'+')
        .remove(b'=')
        .remove(b':')
        .remove(b'@');
    utf8_percent_encode(text, KEEP).to_string()
}

fn save_job(path: &Path, job: &Job) -> Result<()> {
    save_bytes(path, &marshal(job)?)
}

/// Go's `json.Marshal`: HTML-sensitive characters leave as escapes.
fn marshal(value: &impl Serialize) -> Result<Vec<u8>> {
    let text = String::from_utf8(serde_json::to_vec(value)?)?;
    Ok(text
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
        .into_bytes())
}

/// Go's `saveMediaBytes`: a durable atomic replace.
fn save_bytes(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().ok_or("missing media directory")?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    let mut random = [0u8; 8];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random)
        .map_err(|_| "media temporary name randomness unavailable")?;
    let tmp = dir.join(format!(".media-{}", hex(&random)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> Result<()> {
        let mut file = options.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Go's `mediaTool.request`: one provider call. A signed public download may redirect, but
/// provider credentials must not follow it to another host.
async fn request(
    method: Method,
    endpoint: &str,
    headers: &Headers,
    body: Option<&Value>,
    limit: u64,
) -> Result<Vec<u8>> {
    let incomplete = || "media provider request did not complete";
    let first = url::Url::parse(endpoint).map_err(|_| "invalid media provider endpoint")?;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|_| incomplete())?;
    let (mut url, mut method, mut headers, mut body) =
        (first.clone(), method, headers.clone(), body.cloned());
    let mut hops = 0;
    let response = loop {
        let mut call = client.request(method.clone(), url.clone());
        for (name, value) in &headers.0 {
            call = call.header(name.as_str(), value.as_str());
        }
        if let Some(body) = &body {
            call = call
                .header("Content-Type", "application/json")
                .body(marshal(body)?);
        }
        let response = call.send().await.map_err(|_| incomplete())?;
        let status = response.status().as_u16();
        if !matches!(status, 301 | 302 | 303 | 307 | 308) {
            break response;
        }
        let Some(next) = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| url.join(value).ok())
        else {
            break response;
        };
        // Go's client follows at most ten redirects.
        hops += 1;
        if hops >= 11 {
            return fail(incomplete());
        }
        if next.scheme() != first.scheme()
            || next.host_str() != first.host_str()
            || next.port() != first.port()
        {
            headers = Headers::default();
            if next.scheme() != "https" {
                return fail(incomplete());
            }
        }
        if matches!(status, 301 | 302 | 303) && method != Method::GET {
            method = Method::GET;
            body = None;
        }
        url = next;
    };
    read_response(response, limit).await
}

async fn read_response(mut response: reqwest::Response, limit: u64) -> Result<Vec<u8>> {
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        // Provider bodies may echo request headers or credentials.
        return fail(format!("media provider returned HTTP {status}"));
    }
    let broken = || "media response is incomplete or exceeds the output limit";
    if response.content_length().is_some_and(|size| size > limit) {
        return fail(broken());
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| broken())? {
        if chunk.len() as u64 > limit - data.len() as u64 {
            return fail(broken());
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

fn detect(bytes: &[u8]) -> String {
    mime::detect(&bytes[..bytes.len().min(512)])
}

/// Go's `mediaTool.image`: one image, from OpenAI's images endpoint or Gemini's generateContent.
async fn image(job: &Job, headers: &Headers) -> Result<(Vec<u8>, String)> {
    let (endpoint, body) = if job.provider_type == "gemini" {
        (
            format!(
                "{}/models/{}:generateContent",
                job.base_url,
                path_escape(job.model.strip_prefix("models/").unwrap_or(&job.model))
            ),
            json!({
                "contents": [{"parts": [{"text": job.prompt}]}],
                "generationConfig": {"responseModalities": ["TEXT", "IMAGE"]},
            }),
        )
    } else {
        (
            format!("{}/images/generations", job.base_url),
            json!({"model": job.model, "n": 1, "output_format": "png", "prompt": job.prompt}),
        )
    };
    let data = request(Method::POST, &endpoint, headers, Some(&body), 180 << 20).await?;
    let mut encoded = String::new();
    if job.provider_type == "openai" {
        #[derive(Deserialize)]
        struct Response {
            #[serde(default)]
            data: Vec<Item>,
        }
        #[derive(Deserialize)]
        struct Item {
            #[serde(default)]
            b64_json: String,
        }
        match serde_json::from_slice::<Response>(&data) {
            Ok(response) if !response.data.is_empty() => {
                encoded = response.data[0].b64_json.clone();
            }
            _ => return fail("image provider returned no image"),
        }
    } else {
        #[derive(Deserialize)]
        struct Response {
            #[serde(default)]
            candidates: Vec<Candidate>,
        }
        #[derive(Deserialize)]
        struct Candidate {
            #[serde(default)]
            content: Content,
        }
        #[derive(Deserialize, Default)]
        struct Content {
            #[serde(default)]
            parts: Vec<Piece>,
        }
        #[derive(Deserialize)]
        struct Piece {
            #[serde(default)]
            thought: bool,
            #[serde(default, rename = "inlineData")]
            inline: Inline,
        }
        #[derive(Deserialize, Default)]
        struct Inline {
            #[serde(default, rename = "mimeType")]
            mime: String,
            #[serde(default)]
            data: String,
        }
        let response: Response =
            serde_json::from_slice(&data).map_err(|_| "image provider returned invalid JSON")?;
        'found: for candidate in &response.candidates {
            for part in &candidate.content.parts {
                if !part.thought
                    && part.inline.mime.starts_with("image/")
                    && !part.inline.data.is_empty()
                {
                    encoded = part.inline.data.clone();
                    break 'found;
                }
            }
        }
    }
    let invalid = || "image provider returned no valid image bytes";
    let bytes = STANDARD.decode(&encoded).map_err(|_| invalid())?;
    let kind = detect(&bytes);
    if bytes.is_empty() || bytes.len() as u64 > OUTPUT_LIMIT || !kind.starts_with("image/") {
        return fail(invalid());
    }
    Ok((bytes, kind.split(';').next().unwrap_or_default().to_owned()))
}

// A synchronous, paid Interaction must not follow a redirect or replay a POST.
async fn omni(job: &Job, headers: &Headers) -> Result<(Vec<u8>, String)> {
    let incomplete = |_| "media provider request did not complete";
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(incomplete)?;
    let mut call = client.post(format!("{}/interactions", job.base_url));
    for (name, value) in &headers.0 {
        call = call.header(name.as_str(), value.as_str());
    }
    let response = call
        .header("Content-Type", "application/json")
        .body(marshal(
            &json!({"model": OMNI, "input": job.prompt, "store": false}),
        )?)
        .send()
        .await
        .map_err(incomplete)?;
    // Allow one MiB for the interaction envelope in addition to base64 expansion.
    let data = read_response(response, OUTPUT_LIMIT.div_ceil(3) * 4 + (1 << 20)).await?;
    Ok((inline_video(&data, OUTPUT_LIMIT)?, "video/mp4".into()))
}

fn inline_video(data: &[u8], limit: u64) -> Result<Vec<u8>> {
    #[derive(Deserialize)]
    struct Interaction {
        status: String,
        steps: Vec<Step>,
    }
    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Step {
        ModelOutput {
            content: Vec<Content>,
        },
        #[serde(other)]
        Other,
    }
    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Content {
        Video {
            mime_type: String,
            data: String,
        },
        #[serde(other)]
        Other,
    }
    let interaction: Interaction = serde_json::from_slice(data)
        .map_err(|_| "video provider returned an invalid interaction")?;
    if interaction.status != "completed" {
        return fail("video interaction did not complete");
    }
    let mut video = None;
    for step in interaction.steps {
        let Step::ModelOutput { content } = step else {
            continue;
        };
        for part in content {
            let Content::Video { mime_type, data } = part else {
                continue;
            };
            if video.is_some()
                || mime_type != "video/mp4"
                || data.len() as u64 > limit.div_ceil(3) * 4
            {
                return fail("expected one inline MP4 within the output limit");
            }
            let bytes = STANDARD.decode(data).map_err(|_| "invalid base64 video")?;
            if bytes.len() as u64 > limit || detect(&bytes) != "video/mp4" {
                return fail(
                    "video provider returned no valid video bytes within the output limit",
                );
            }
            video = Some(bytes);
        }
    }
    video.ok_or_else(|| "video provider returned no inline video".into())
}

async fn submit_video(job: &Job, headers: &Headers) -> Result<String> {
    let endpoint = format!(
        "{}/models/{}:predictLongRunning",
        job.base_url,
        path_escape(job.model.strip_prefix("models/").unwrap_or(&job.model))
    );
    let body = json!({"instances": [{"prompt": job.prompt}]});
    let data = request(Method::POST, &endpoint, headers, Some(&body), 1 << 20).await?;
    #[derive(Deserialize)]
    struct Response {
        #[serde(default)]
        name: String,
    }
    match serde_json::from_slice::<Response>(&data) {
        Ok(response) if operation(&response.name) => Ok(response.name),
        _ => fail("video provider returned no valid operation name"),
    }
}

fn operation(name: &str) -> bool {
    if name.is_empty() || name.contains(['?', '#', '%', '\\', ':']) || name.starts_with('/') {
        return false;
    }
    name.split('/')
        .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Go's `mediaTool.pollVideo`: the finished video's address, and whether the operation is done.
async fn poll_video(job: &Job, headers: &Headers) -> Result<(String, bool)> {
    if !operation(&job.operation) {
        return fail("invalid saved video operation");
    }
    let endpoint = format!("{}/{}", job.base_url, job.operation);
    let data = request(Method::GET, &endpoint, headers, None, 1 << 20).await?;
    #[derive(Deserialize)]
    struct Response {
        #[serde(default)]
        done: bool,
        #[serde(default)]
        error: Option<Value>,
        #[serde(default)]
        response: Outcome,
    }
    #[derive(Deserialize, Default)]
    struct Outcome {
        #[serde(default, rename = "generateVideoResponse")]
        generated: Generated,
    }
    #[derive(Deserialize, Default)]
    struct Generated {
        #[serde(default, rename = "generatedSamples")]
        samples: Vec<Sample>,
    }
    #[derive(Deserialize)]
    struct Sample {
        #[serde(default)]
        video: Video,
    }
    #[derive(Deserialize, Default)]
    struct Video {
        #[serde(default)]
        uri: String,
    }
    let response: Response =
        serde_json::from_slice(&data).map_err(|_| "video provider returned invalid JSON")?;
    if !response.done {
        return Ok((String::new(), false));
    }
    if response.error.is_some() || response.response.generated.samples.is_empty() {
        return Ok((String::new(), true));
    }
    Ok((
        response.response.generated.samples[0].video.uri.clone(),
        true,
    ))
}

async fn download(base: &str, uri: &str, headers: &Headers) -> Result<Vec<u8>> {
    let origin = url::Url::parse(base).map_err(|_| "invalid media provider origin")?;
    let target = url::Url::parse(uri).ok().filter(|target| {
        target.username().is_empty() && target.password().is_none() && target.fragment().is_none()
    });
    let Some(target) = target else {
        return fail("invalid video download URL");
    };
    if target.scheme() != origin.scheme()
        || target.host_str() != origin.host_str()
        || target.port() != origin.port()
    {
        return fail("video download must begin at the configured provider origin");
    }
    request(Method::GET, target.as_str(), headers, None, OUTPUT_LIMIT).await
}

impl Env {
    /// Go's `mediaTool.advance`: asks the provider about a pending video, fetching it once done.
    async fn advance(&self, job: &mut Job, headers: &Headers) -> Result<()> {
        let (uri, done) = poll_video(job, headers).await?;
        job.next_at = now() + TICK;
        if done {
            if uri.is_empty() {
                job.status = "failed".into();
            } else {
                let video = download(&job.base_url, &uri, headers).await?;
                if !detect(&video).starts_with("video/") {
                    return fail("video provider returned no valid video bytes");
                }
                save_bytes(&self.jobs_dir().join(format!("{}.bin", job.id)), &video)?;
                job.status = "ready".into();
                job.mime = "video/mp4".into();
            }
        }
        save_job(&self.jobs_dir().join(format!("{}.json", job.id)), job)
    }

    /// Go's `mediaTool.deliver`: attaches a finished job's media once, through `sink`.
    fn deliver(&self, sink: &mut dyn Sink, job: &mut Job) -> Result<String> {
        let dir = self.jobs_dir();
        let id = hex(&digest::digest(
            &digest::SHA256,
            format!("output\x00{}\x00{}", job.message, job.call).as_bytes(),
        )
        .as_ref()[..16]);
        if let Some((saved, _)) = sink.find(&id) {
            job.delivered = true;
            save_job(&dir.join(format!("{}.json", job.id)), job)?;
            return Ok(format!("Attached {} to the conversation.", saved.name));
        }
        let bin = dir.join(format!("{}.bin", job.id));
        std::fs::File::open(&bin).map_err(|error| format!("read generated media: {error}"))?;
        let extension = match job.mime.as_str() {
            "image/jpeg" => ".jpg",
            "image/webp" => ".webp",
            "video/mp4" => ".mp4",
            _ => ".png",
        };
        let receipt = publish_file(
            sink,
            &self.data,
            &job.message,
            &job.call,
            &format!("Generated {}{extension}", job.kind),
            &job.mime,
            &bin,
        )?;
        job.delivered = true;
        save_job(&dir.join(format!("{}.json", job.id)), job)?;
        Ok(receipt)
    }
}

/// Runs one `generate_image` or `generate_video` call for a turn. `sink` attaches the result to
/// the turn's reply.
pub(crate) async fn execute(
    env: &Env,
    sink: &mut dyn Sink,
    kind: &str,
    owner: &str,
    conversation: &str,
    message: &str,
    call: &str,
    args: &str,
) -> Result<String> {
    let input: Input =
        serde_json::from_str(args).map_err(|error| format!("read tool arguments: {error}"))?;
    if call.is_empty() || message.is_empty() {
        return fail("file delivery requires an active reply and tool call identity");
    }
    if input.prompt.is_empty() == input.job_id.is_empty()
        || (kind != "video" && !input.job_id.is_empty())
    {
        return fail("provide a prompt, or a video job_id to check");
    }
    if !input.prompt.is_empty()
        && (input.prompt.trim().is_empty() || input.prompt.chars().count() > 4000)
    {
        return fail("prompt must contain 1 to 4000 UTF-8 characters");
    }
    let id = if input.job_id.is_empty() {
        hex(&digest::digest(
            &digest::SHA256,
            format!("{owner}\x00{conversation}\x00{message}\x00{call}").as_bytes(),
        )
        .as_ref()[..16])
    } else {
        input.job_id.clone()
    };
    if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return fail("invalid media job_id");
    }
    let _journal = JOBS.lock().await;
    let dir = env.jobs_dir();
    let path = dir.join(format!("{id}.json"));
    let mut job;
    match std::fs::read(&path) {
        Ok(data) => {
            job = serde_json::from_slice::<Job>(&data)
                .map_err(|error| format!("read media job: {error}"))?;
            if job.owner != owner || job.conversation != conversation || job.kind != kind {
                return fail("media job is unavailable in this conversation");
            }
            if job.id != id
                || job.message.is_empty()
                || job.call.is_empty()
                || !["uncertain", "failed", "pending", "ready"].contains(&job.status.as_str())
            {
                return fail("media job journal is invalid; do not resubmit automatically");
            }
            if !input.prompt.is_empty() && job.prompt != input.prompt {
                return fail("media tool identity was reused with a different prompt");
            }
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        Err(_) => {
            if !input.job_id.is_empty() {
                return fail("media job is unavailable in this conversation");
            }
            let choices = env.candidates(kind)?;
            // Moving past a model with no credential is safe: nothing has been submitted yet.
            let mut pick = None;
            let mut last = None;
            for choice in choices {
                match env.headers(owner, &choice.provider) {
                    Ok(_) => {
                        pick = Some(choice);
                        break;
                    }
                    Err(error) => last = Some(error),
                }
            }
            let Some(pick) = pick else {
                return Err(last.unwrap_or_else(|| "no provider".into()));
            };
            job = Job {
                id: id.clone(),
                owner: owner.to_owned(),
                conversation: conversation.to_owned(),
                kind: kind.to_owned(),
                prompt: input.prompt.clone(),
                provider: pick.provider.id.clone(),
                provider_type: pick.provider.kind.clone(),
                base_url: pick.provider.base_url.trim_end_matches('/').to_owned(),
                model: pick.model,
                status: "new".into(),
                message: message.to_owned(),
                call: call.to_owned(),
                ..Default::default()
            };
        }
    }
    if job.status == "uncertain" || job.status == "failed" {
        return fail(format!(
            "media job {} is {}; do not resubmit automatically",
            job.id, job.status
        ));
    }
    if job.status == "ready" {
        return env.deliver(sink, &mut job);
    }
    let provider = env.job_provider(&job)?;
    let headers = env.headers(owner, &provider)?;
    if job.status == "new" {
        // A crash or lost response after submission must never create a second paid job.
        job.status = "uncertain".into();
        save_job(&path, &job)?;
        let model = job.model.strip_prefix("models/").unwrap_or(&job.model);
        if kind == "image" || (job.provider_type == "gemini" && model == OMNI) {
            let result = if kind == "image" {
                image(&job, &headers).await
            } else {
                omni(&job, &headers).await
            };
            let (bytes, mime) = result.map_err(|error| {
                format!(
                    "{kind} job {id} could not complete; do not resubmit automatically: {error}"
                )
            })?;
            save_bytes(&dir.join(format!("{id}.bin")), &bytes)?;
            job.status = "ready".into();
            job.mime = mime;
        } else {
            let name = submit_video(&job, &headers).await.map_err(|error| {
                format!("video job {id} could not submit; do not resubmit automatically: {error}")
            })?;
            job.status = "pending".into();
            job.operation = name;
            job.next_at = now() + TICK;
        }
        save_job(&path, &job)?;
    } else if job.status == "pending" && !input.job_id.is_empty() {
        env.advance(&mut job, &headers)
            .await
            .map_err(|error| format!("check video job {id}: {error}"))?;
    }
    if job.status == "ready" {
        return env.deliver(sink, &mut job);
    }
    if job.status == "failed" {
        return fail("video generation finished without a video; do not resubmit automatically");
    }
    Ok(format!(
        "Video is pending and will be attached here automatically. To check status use job_id {id}; do not submit the prompt again."
    ))
}

#[cfg(test)]
mod tests;

/// Publishes a finished job onto its own `media-result:` message, which the worker uses where no
/// turn is running.
struct Finished<'a> {
    state: &'a State,
    job: &'a Job,
}

impl Sink for Finished<'_> {
    fn find(&mut self, id: &str) -> Option<(Attachment, String)> {
        self.state.lock().unwrap().attachment(id).ok()
    }

    fn publish(&mut self, attachment: Attachment, path: &str) -> Result<()> {
        publish_media(self.state, self.job, Some((attachment, path)))
    }
}

fn publish_media(state: &State, job: &Job, attachment: Option<(Attachment, &str)>) -> Result<()> {
    let id = format!("media-result:{}", job.id);
    let mut store = state.lock().unwrap();
    if !store.member(&job.owner, &job.conversation)? {
        return fail("agent is not a member of this conversation");
    }
    if store.message_by_id(&id)?.is_some() {
        return Ok(());
    }
    let mut message = Message {
        id: id.clone(),
        thread_id: job.conversation.clone(),
        agent_id: Some(job.owner.clone()),
        role: "assistant".into(),
        status: "done".into(),
        created_at: store.timestamp()?,
        parts: Some(Vec::new()),
        ..Default::default()
    };
    let event = MessageEvent {
        conversation_id: job.conversation.clone(),
        kind: "message.end".into(),
        message_id: Some(id),
        agent_id: Some(job.owner.clone()),
        ..Default::default()
    };
    match attachment {
        Some((attachment, path)) => {
            message.parts.get_or_insert_default().push(Part {
                kind: "attachment".into(),
                attachment: Some(attachment.clone()),
                ..Default::default()
            });
            store.publish_attachment(&attachment, path, event, Some(message))?;
        }
        None => {
            message.parts.get_or_insert_default().push(Part {
                kind: "text".into(),
                text: Some(
                    "Video generation finished without a video. The request has not been resubmitted."
                        .into(),
                ),
                ..Default::default()
            });
            store.append_message(event, message)?;
        }
    }
    Ok(())
}

/// Go's `Server.runMedia`: finishes pending jobs in the background, now and every ten seconds.
pub(crate) async fn run(env: Env, mut stop: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    tick.tick().await;
    loop {
        if *stop.borrow() {
            return;
        }
        check(&env, now()).await;
        tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => return,
            _ = tick.tick() => {}
        }
    }
}

async fn check(env: &Env, now: i64) {
    let Ok(entries) = std::fs::read_dir(env.jobs_dir()) else {
        return;
    };
    let mut jobs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") || entry.path().is_dir() {
            continue;
        }
        let Ok(data) = std::fs::read(entry.path()) else {
            continue;
        };
        let Ok(job) = serde_json::from_slice::<Job>(&data) else {
            continue;
        };
        if job.id.clone() + ".json" != name
            || job.owner.is_empty()
            || job.conversation.is_empty()
            || job.message.is_empty()
            || job.call.is_empty()
        {
            continue;
        }
        if !job.delivered
            && job.next_at <= now
            && ["pending", "ready", "failed"].contains(&job.status.as_str())
        {
            jobs.push(job);
        }
    }
    jobs.sort_by(|a, b| a.next_at.cmp(&b.next_at).then_with(|| a.id.cmp(&b.id)));
    for job in jobs.into_iter().take(16) {
        let _ = tokio::time::timeout(Duration::from_secs(30), complete(env, &job.id, now)).await;
    }
}

async fn complete(env: &Env, id: &str, now: i64) {
    let _journal = JOBS.lock().await;
    let path = env.jobs_dir().join(format!("{id}.json"));
    let Ok(data) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut job) = serde_json::from_slice::<Job>(&data) else {
        return;
    };
    if job.delivered || job.next_at > now {
        return;
    }
    if !env
        .state
        .lock()
        .unwrap()
        .member(&job.owner, &job.conversation)
        .unwrap_or(false)
    {
        return;
    }
    if job.status == "pending" {
        let advanced = async {
            let provider = env.job_provider(&job)?;
            let headers = env.headers(&job.owner, &provider)?;
            env.advance(&mut job, &headers).await
        }
        .await;
        if advanced.is_err() {
            job.next_at = now + RETRY;
            let _ = save_job(&path, &job);
            return;
        }
    }
    if job.status != "ready" && job.status != "failed" {
        return;
    }
    if job.status == "ready" {
        let snapshot = job.clone();
        let mut sink = Finished {
            state: &env.state,
            job: &snapshot,
        };
        let _ = env.deliver(&mut sink, &mut job);
    } else if publish_media(&env.state, &job, None).is_ok() {
        job.delivered = true;
        let _ = save_job(&path, &job);
    }
}
