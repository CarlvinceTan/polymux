use crate::{Body, fail, full, response};
use http_body_util::BodyExt;
use hyper::{Request, Response, StatusCode, body::Incoming, header};
use polymux_providers::{Keychain, active};
use polymux_settings::{
    Error, GoList, Provider, Settings as Snapshot, SettingsPatch, Store, to_json,
};
use serde::de::{Deserialize, DeserializeOwned, Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::{
    borrow::Cow,
    fmt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub(super) struct Settings {
    pub(super) store: Store,
    pub(super) key_dir: PathBuf,
    pub(super) writes: std::sync::Mutex<()>,
    provider_version: AtomicU64,
    cached: Mutex<Option<VoiceKeys>>,
}

struct VoiceKeys {
    revision: i64,
    provider_version: u64,
    checked: Instant,
    keys: GoList<String>,
}

impl Settings {
    pub(super) fn open(data: &Path, key_dir: PathBuf) -> Result<Self, polymux_settings::Error> {
        Ok(Self {
            store: Store::open(&data.join("settings.json"))?,
            key_dir,
            writes: std::sync::Mutex::new(()),
            provider_version: AtomicU64::new(0),
            cached: Mutex::new(None),
        })
    }

    pub(super) async fn reply(&self) -> Response<Body> {
        self.snapshot(self.store.snapshot()).await
    }

    pub(super) fn save_providers(
        &self,
        providers: &[Provider],
    ) -> Result<(), polymux_providers::Refusal> {
        polymux_providers::save(&self.store, providers)?;
        self.providers_changed();
        Ok(())
    }

    pub(super) fn providers_changed(&self) {
        // Provider writes leave the persisted settings revision unchanged.
        self.provider_version.fetch_add(1, Ordering::Release);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn providers_epoch(&self) -> u64 {
        self.provider_version.load(Ordering::Acquire)
    }

    pub(super) async fn patch(&self, request: Request<Incoming>) -> Response<Body> {
        if ["origin", "sec-fetch-site"]
            .into_iter()
            .any(|name| request.headers().get(name).is_some_and(|v| !v.is_empty()))
        {
            return fail(
                StatusCode::FORBIDDEN,
                "native_only",
                "Use the Polymux app to manage settings and speech.",
            );
        }
        let patch = match decode(request.into_body()).await {
            Ok(patch) => patch,
            Err(message) => return fail(StatusCode::BAD_REQUEST, "invalid_request", message),
        };
        // Speech, media and new-agent defaults are stored for Go handback.
        // Pairing runs here, so refuse changes its invite route can't apply.
        if patch.transport.is_some() {
            return no_store(fail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_settings",
                "Rust serve does not support changing the pairing transport.",
            ));
        }
        // Store::update syncs to disk. Keep the write in the request's
        // maintenance permit even if the client disconnects during the sync.
        match tokio::task::block_in_place(|| {
            let _write = self.writes.lock().unwrap();
            self.store.update(&patch)
        }) {
            Ok(saved) => self.snapshot(saved).await,
            Err(Error::Invalid) => no_store(fail(
                StatusCode::BAD_REQUEST,
                "invalid_settings",
                "Choose valid settings and a supported voice provider.",
            )),
            Err(_) => server_error(),
        }
    }

    async fn snapshot(&self, mut settings: Snapshot) -> Response<Body> {
        let mut cached = self.cached.lock().await;
        let provider_version = self.provider_version.load(Ordering::Acquire);
        if let Some(found) = &*cached
            && found.revision == settings.revision
            && found.provider_version == provider_version
            && found.checked.elapsed() <= Duration::from_secs(30)
        {
            settings.speech_keys = found.keys.clone();
            return snapshot(&settings);
        }

        let providers = self.store.providers();
        let keys = Keychain::new(self.key_dir.clone());
        // Settings polling should not block an HTTP executor thread on the keychain.
        let found = tokio::task::spawn_blocking(move || {
            ["gemini", "openai"]
                .into_iter()
                .filter(|kind| {
                    providers
                        .iter()
                        .filter(|provider| provider.kind == *kind)
                        .filter_map(active)
                        .flatten()
                        .any(|connection| {
                            keys.get_scoped(&connection.id)
                                .is_ok_and(|key| !key.is_empty())
                        })
                })
                .map(str::to_owned)
                .collect()
        })
        .await;
        let Ok(found) = found else {
            return server_error();
        };
        settings.speech_keys = GoList(Some(found));
        *cached = Some(VoiceKeys {
            revision: settings.revision,
            provider_version,
            checked: Instant::now(),
            keys: settings.speech_keys.clone(),
        });
        snapshot(&settings)
    }
}

const BODY_LIMIT: usize = 1 << 20;
pub(super) const INVALID_JSON: &str = "Invalid JSON request.";
pub(super) const ONE_OBJECT: &str = "Expected one JSON object.";

pub(super) async fn object(mut body: Incoming) -> Result<(Fields, bool), &'static str> {
    let mut data = Vec::new();
    let mut truncated = false;
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            truncated = true;
            break;
        };
        if let Ok(chunk) = frame.into_data() {
            let remaining = BODY_LIMIT - data.len();
            data.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            if chunk.len() > remaining {
                truncated = true;
                break;
            }
        }
    }
    let data = json_text(&data);
    let start = data
        .iter()
        .position(|&b| !json_space(b))
        .ok_or(INVALID_JSON)?;
    let data = &data[start..];
    let mut input = serde_json::Deserializer::from_slice(data).into_iter::<Fields>();
    // Go accepts a top-level null for a struct and checks the suffix separately.
    let (object, end) = if data.starts_with(b"null") && !(truncated && data.len() == 4) {
        (Fields::default(), 4)
    } else {
        let object = input
            .next()
            .ok_or(INVALID_JSON)?
            .map_err(|_| INVALID_JSON)?;
        (object, input.byte_offset())
    };
    Ok((
        object,
        truncated || data[end..].iter().any(|&b| !json_space(b)),
    ))
}

async fn decode(body: Incoming) -> Result<SettingsPatch, &'static str> {
    let (object, trailing) = object(body).await?;
    let mut patch = SettingsPatch::default();
    let mut live = Vec::new();
    let mut images = Vec::new();
    let mut videos = Vec::new();
    for (name, value) in object.0 {
        match name.as_str() {
            "appearance" => patch.appearance = field(&value)?,
            "liveprovider" => patch.live_provider = field(&value)?,
            "livemodel" => patch.live_model = field(&value)?,
            "livevoice" => patch.live_voice = field(&value)?,
            "voiceprompt" => patch.voice_prompt = field(&value)?,
            "voicelanguage" => patch.voice_language = field(&value)?,
            "livefallback" => live.push(value),
            "imageorder" => images.push(value),
            "videoorder" => videos.push(value),
            "defaultprovider" => patch.default_provider = field(&value)?,
            "defaultmodel" => patch.default_model = field(&value)?,
            "defaultreasoning" => patch.default_reasoning = field(&value)?,
            "updatechannel" => patch.update_channel = field(&value)?,
            "updatemode" => patch.update_mode = field(&value)?,
            "switcherbadges" => patch.switcher_badges = field(&value)?,
            "transport" => patch.transport = field(&value)?,
            _ => return Err(INVALID_JSON),
        }
    }
    patch.live_fallback = order(live, |p: &mut polymux_settings::LiveFallback| {
        (&mut p.mode, &mut p.models)
    })?;
    patch.image_order = order(images, |p: &mut polymux_settings::MediaOrder| {
        (&mut p.mode, &mut p.models)
    })?;
    patch.video_order = order(videos, |p: &mut polymux_settings::MediaOrder| {
        (&mut p.mode, &mut p.models)
    })?;
    if trailing {
        return Err(ONE_OBJECT);
    }
    Ok(patch)
}

fn json_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

// Go substitutes U+FFFD for each invalid UTF-8 byte and unpaired surrogate
// in a JSON string. Leave other malformed JSON for the decoder to reject.
pub(super) fn json_text(data: &[u8]) -> Cow<'_, [u8]> {
    let replacement = "�".as_bytes();
    let mut bytes = Cow::Borrowed(data);
    if std::str::from_utf8(data).is_err() {
        let mut text = Vec::with_capacity(data.len());
        let mut rest = data;
        while let Err(error) = std::str::from_utf8(rest) {
            let valid = error.valid_up_to();
            text.extend_from_slice(&rest[..valid]);
            text.extend_from_slice(replacement);
            rest = &rest[valid + 1..];
        }
        text.extend_from_slice(rest);
        bytes = Cow::Owned(text);
    }

    let mut offset = 0;
    let mut quoted = false;
    while offset < bytes.len() {
        match bytes[offset] {
            b'"' => quoted = !quoted,
            b'\\' if quoted => {
                if let Some(code) = unicode_escape(&bytes[offset..]) {
                    if (0xd800..=0xdbff).contains(&code)
                        && unicode_escape(&bytes[offset + 6..])
                            .is_some_and(|low| (0xdc00..=0xdfff).contains(&low))
                    {
                        offset += 12;
                        continue;
                    }
                    if (0xd800..=0xdfff).contains(&code) {
                        bytes.to_mut()[offset..offset + 6].copy_from_slice(b"\\ufffd");
                    }
                    offset += 6;
                    continue;
                }
                offset += 2;
                continue;
            }
            _ => {}
        }
        offset += 1;
    }
    bytes
}

fn unicode_escape(data: &[u8]) -> Option<u16> {
    let digits = data.strip_prefix(b"\\u")?.get(..4)?;
    if !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

pub(super) fn field<T: DeserializeOwned>(value: &RawValue) -> Result<T, &'static str> {
    serde_json::from_str(value.get()).map_err(|_| INVALID_JSON)
}

fn order<O: Default, T: Step>(
    values: Vec<Box<RawValue>>,
    parts: impl Fn(&mut O) -> (&mut String, &mut GoList<T>),
) -> Result<Option<O>, &'static str> {
    let mut result = None;
    let mut steps = StructList::<T>::default();
    for value in values {
        let Some(fields) = field::<Option<Fields>>(&value)? else {
            result = None;
            steps = StructList::default();
            continue;
        };
        let (mode, _) = parts(result.get_or_insert_with(O::default));
        for (name, value) in fields.0 {
            match name.as_str() {
                "mode" => {
                    if let Some(value) = field(&value)? {
                        *mode = value;
                    }
                }
                "models" => steps.merge(&value, |step, name, value| {
                    let text = step.text(name).ok_or(INVALID_JSON)?;
                    if let Some(value) = field(value)? {
                        *text = value;
                    }
                    Ok(())
                })?,
                _ => return Err(INVALID_JSON),
            }
        }
    }
    if let Some(order) = &mut result {
        *parts(order).1 = steps.finish();
    }
    Ok(result)
}

pub(super) struct StructList<T> {
    items: Vec<T>,
    length: Option<usize>,
}

impl<T: Default> Default for StructList<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            length: None,
        }
    }
}

impl<T: Default> StructList<T> {
    /// Starts from an existing slice, the way Go's update decodes onto a saved
    /// provider: JSON elements merge into the ones already there.
    pub(super) fn seeded(list: GoList<T>) -> Self {
        let length = list.0.as_ref().map(Vec::len);
        Self {
            items: list.0.unwrap_or_default(),
            length,
        }
    }

    pub(super) fn merge(
        &mut self,
        value: &RawValue,
        set: impl Fn(&mut T, &str, &RawValue) -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        let list = field::<Option<Vec<Option<Fields>>>>(value)?;
        self.length = list.as_ref().map(Vec::len);
        if self.length.is_none_or(|length| length == 0) {
            self.items.clear();
        }
        // Go decodes a repeated nonempty array into the existing struct slice.
        for (index, fields) in list.into_iter().flatten().enumerate() {
            if index == self.items.len() {
                self.items.push(T::default());
            }
            for (name, value) in fields.unwrap_or_default().0 {
                set(&mut self.items[index], &name, &value)?;
            }
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> GoList<T> {
        GoList(self.length.map(|length| {
            self.items.truncate(length);
            self.items
        }))
    }
}

trait Step: Default {
    fn text(&mut self, name: &str) -> Option<&mut String>;
}

impl Step for polymux_settings::LiveStep {
    fn text(&mut self, name: &str) -> Option<&mut String> {
        match name {
            "provider" => Some(&mut self.provider),
            "model" => Some(&mut self.model),
            "voice" => Some(&mut self.voice),
            _ => None,
        }
    }
}

impl Step for polymux_settings::MediaStep {
    fn text(&mut self, name: &str) -> Option<&mut String> {
        match name {
            "provider" => Some(&mut self.provider),
            "model" => Some(&mut self.model),
            _ => None,
        }
    }
}

// Go matches struct field names case-insensitively and processes duplicates in
// order. Keeping raw values also lets us validate every occurrence.
#[derive(Default)]
pub(super) struct Fields(pub(super) Vec<(String, Box<RawValue>)>);

impl<'de> Deserialize<'de> for Fields {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Fields;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Fields, A::Error> {
                let mut fields = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, _>()? {
                    let name = key
                        .chars()
                        .map(|c| match c {
                            'ſ' => 's',
                            'K' => 'k',
                            _ => c.to_ascii_lowercase(),
                        })
                        .collect();
                    fields.push((name, value));
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_map(Object)
    }
}

fn snapshot(settings: &Snapshot) -> Response<Body> {
    let Some(body) = to_json(settings) else {
        return server_error();
    };
    no_store(response(
        StatusCode::OK,
        "application/json",
        full(format!("{body}\n")),
    ))
}

fn server_error() -> Response<Body> {
    no_store(fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    ))
}

fn no_store(mut reply: Response<Body>) -> Response<Body> {
    reply.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    reply
}
