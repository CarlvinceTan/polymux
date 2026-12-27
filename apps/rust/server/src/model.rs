use base64::{Engine, engine::general_purpose::STANDARD};
use hyper::{HeaderMap, Uri, header::HeaderName};
use polymux_providers::{Keychain, active};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::OpenOptions,
    io::{self, Read},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

pub(crate) mod route;

/// A bot's own model and the policy that sends a request elsewhere when it cannot answer.
#[derive(Clone, Debug)]
pub(crate) struct Chain {
    pub key_dir: PathBuf,
    pub allow_keyless: bool,
    /// The connection and model the bot is pinned to.
    pub own: (String, String),
    pub level: String,
    pub policy: crate::octet::fallback::Policy,
    /// The entry this turn stays on until it fails.
    pub current: Option<String>,
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug)]
pub(crate) enum Unconfigured {
    Missing,
    None,
    /// Providers are set up, but none has a model a bot with no model of its own may take.
    Unsuitable,
}

impl std::fmt::Display for Unconfigured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Missing => "this bot's provider is no longer configured; choose a model in its profile",
            Self::None => "no provider is set up",
            Self::Unsuitable => "no suitable model is turned on",
        })
    }
}

impl std::error::Error for Unconfigured {}

pub(crate) fn connected(providers: &[polymux_settings::Provider], id: &str) -> bool {
    providers.iter().filter_map(active).flatten().any(|c| c.id == id)
}

fn chat_model(model: &polymux_settings::ProviderModel) -> bool {
    let tags = model.tags.0.as_deref().unwrap_or_default();
    model.enabled && (tags.is_empty() || tags.iter().any(|tag| tag == "text"))
}

fn auto_model<'a>(
    providers: &'a [polymux_settings::Provider],
    default: (&str, &str),
) -> Option<(&'a str, &'a str)> {
    let mut first = None;
    for provider in providers.iter().filter(|p| polymux_providers::usable(p)) {
        let models: Vec<&str> = provider
            .models
            .0
            .iter()
            .flatten()
            .filter(|m| chat_model(m))
            .map(|m| m.id.as_str())
            .collect();
        if let Some(model) = models
            .iter()
            .find(|m| (provider.id.as_str(), **m) == default)
        {
            return Some((provider.id.as_str(), model));
        }
        // As auto fallbacks choose: a built-in provider with none of its preferences enabled offers nothing.
        let preferences = polymux_providers::preferences(&provider.kind);
        let choice = if preferences.is_empty() {
            models.first().copied()
        } else {
            preferences
                .iter()
                .find_map(|preferred| models.iter().copied().find(|m| m == preferred))
        };
        first = first.or(choice.map(|model| (provider.id.as_str(), model)));
    }
    first
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Model {
    pub url: String,
    pub model: String,
    key_env: String,
    key_file: String,
    pub headers: HashMap<String, String>,
    pub session_header: String,
    pub context_window: u64,
    pub provider_diagnostics: bool,
    pub image_input: bool,
    #[serde(rename = "providerCAFile")]
    provider_ca_file: String,
    #[serde(skip)]
    pub configured_https: bool,
    #[serde(skip)]
    registry_key: Option<RegistryKey>,
    /// A signed-in provider, whose endpoint and credential come from the sign-in.
    #[serde(skip)]
    pub route: Option<route::Route>,
    /// Where requests go when this model cannot answer.
    #[serde(skip)]
    pub chain: Option<Chain>,
    /// The reasoning level a custom endpoint is asked for.
    #[serde(skip)]
    pub thinking: Option<String>,
}

impl Model {
    pub(crate) fn load(dir: &Path, registered: impl FnOnce() -> Result<Self>) -> Result<Self> {
        Self::load_with(dir, nonempty_env, registered)
    }

    /// As Go's autoModel: the server's own endpoint serves only a bot no provider can.
    pub(crate) fn or_server(data: &Path, turn: Result<Self>) -> Result<Self> {
        Self::or_endpoint(data, nonempty_env, turn)
    }

    fn or_endpoint(
        data: &Path,
        env: impl Fn(&str) -> Option<String>,
        turn: Result<Self>,
    ) -> Result<Self> {
        match turn {
            Err(error)
                if matches!(
                    error.downcast_ref(),
                    Some(Unconfigured::None | Unconfigured::Unsuitable)
                ) =>
            {
                Self::load_with(data, env, || Err(error))
            }
            model => model,
        }
    }

    fn load_with(
        dir: &Path,
        env: impl Fn(&str) -> Option<String>,
        registered: impl FnOnce() -> Result<Self>,
    ) -> Result<Self> {
        let mut config: Self = match crate::sys::open(OpenOptions::new().read(true), dir.join("model.json"), crate::sys::O_NONBLOCK)
        {
            Ok(file) => {
                if !file.metadata()?.is_file() {
                    return Err("model configuration must be a regular file".into());
                }
                let mut bytes = Vec::new();
                file.take(8193).read_to_end(&mut bytes)?;
                if bytes.len() > 8192 {
                    return Err("invalid model configuration".into());
                }
                serde_json::from_slice(&bytes).map_err(|_| "invalid model configuration")?
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if ["POLYMUX_MODEL_URL", "POLYMUX_MODEL", "POLYMUX_MODEL_KEY"]
                    .iter()
                    .any(|name| env(name).is_some())
                {
                    Self::default()
                } else {
                    match std::fs::symlink_metadata(dir.join("model.json")) {
                        Err(err) if err.kind() == io::ErrorKind::NotFound => registered()?,
                        _ => return Err(err.into()),
                    }
                }
            }
            Err(err) => return Err(err.into()),
        };
        config.validate_profile()?;
        if config.registry_key.is_some() || config.route.is_some() {
            return Ok(config);
        }
        if let Some(url) = env("POLYMUX_MODEL_URL") {
            if config.configured_https && url != config.url {
                return Err("POLYMUX_MODEL_URL cannot override a configured HTTPS provider".into());
            }
            config.provider_diagnostics &= url == config.url;
            config.image_input &= url == config.url;
            config.url = url;
        }
        if let Some(model) = env("POLYMUX_MODEL") {
            config.image_input &= model == config.model;
            config.model = model;
        }
        if config.model.is_empty() {
            config.model = "openai/gpt-6.2-sol".into();
        }
        Ok(config)
    }

    pub(crate) fn validate_profile(&mut self) -> Result<()> {
        let config = self;
        if !config.key_env.is_empty()
            && !config
                .key_env
                .bytes()
                .enumerate()
                .all(|(i, b)| b.is_ascii_uppercase() || b == b'_' || (i > 0 && b.is_ascii_digit()))
        {
            return Err("model keyEnv must name an existing environment variable".into());
        }
        if !config.key_file.is_empty() && !Path::new(&config.key_file).is_absolute() {
            return Err("model keyFile must be an absolute path".into());
        }
        if config
            .headers
            .iter()
            .any(|(name, value)| name.len() > 256 || value.is_empty() || value.len() > 1024)
            || HeaderMap::<hyper::header::HeaderValue>::try_from(&config.headers).is_err()
            || (!config.session_header.is_empty()
                && (config.session_header.len() > 256
                    || config.session_header.parse::<HeaderName>().is_err()))
        {
            return Err("invalid model headers".into());
        }
        if !config.url.is_empty() {
            let url: Uri = config.url.parse().map_err(|_| {
                if config.registry_key.is_some() {
                    "invalid registry provider URL"
                } else {
                    "invalid model.json provider URL"
                }
            })?;
            config.configured_https = url.scheme_str() == Some("https");
        }
        Ok(())
    }

    pub(crate) fn registered(
        data: &Path,
        key_dir: &Path,
        store: &polymux_store::Store,
        agent: &str,
    ) -> Result<Self> {
        let definition = store
            .agent_model(agent)
            .map_err(|_| "serve registry model requires a persisted Go agent definition")?;
        let settings = polymux_settings::Store::open(&data.join("settings.json"))?;
        Self::registered_agent(key_dir, &definition, &settings.providers())
    }

    pub(crate) fn registered_agent(
        key_dir: &Path,
        definition: &polymux_store::Agent,
        providers: &[polymux_settings::Provider],
    ) -> Result<Self> {
        let (provider_id, model_id) = definition
            .chat_model()
            .ok_or("serve registry model requires a pinned provider and model")?;
        Self::selected(key_dir, definition, providers, provider_id, model_id, false)
    }

    pub(crate) fn for_turn(
        key_dir: &Path,
        definition: &polymux_store::Agent,
        providers: &[polymux_settings::Provider],
        default: (&str, &str),
    ) -> Result<Self> {
        let (provider, model) = if definition.model().is_empty() {
            auto_model(providers, default).ok_or_else(|| {
                if providers.iter().any(polymux_providers::usable) {
                    Unconfigured::Unsuitable
                } else {
                    Unconfigured::None
                }
            })?
        } else {
            definition.chat_model().ok_or("missing model provider")?
        };
        if !connected(providers, provider) {
            return Err(Unconfigured::Missing.into());
        }
        Self::selected(key_dir, definition, providers, provider, model, true)
    }

    fn selected(
        key_dir: &Path,
        definition: &polymux_store::Agent,
        providers: &[polymux_settings::Provider],
        provider_id: &str,
        model_id: &str,
        allow_keyless: bool,
    ) -> Result<Self> {
        let mut model = Self::connection(
            key_dir,
            providers,
            provider_id,
            model_id,
            definition.reasoning(),
            false,
        )?;
        let (mode, steps) = definition.fallback_policy();
        model.chain = Some(Chain {
            key_dir: key_dir.to_owned(),
            allow_keyless,
            own: (provider_id.to_owned(), model_id.to_owned()),
            level: definition.reasoning().to_owned(),
            policy: crate::octet::fallback::Policy {
                mode: mode.to_owned(),
                steps: steps
                    .into_iter()
                    .map(|(p, m, r)| (p.to_owned(), m.to_owned(), r.to_owned()))
                    .collect(),
            },
            current: None,
        });
        Ok(model)
    }

    /// One model of one connection: Go registers each enabled connection as its own endpoint, and a chat names it by
    /// that ID. A level of "" or "off" asks for no reasoning.
    pub(crate) fn connection(
        key_dir: &Path,
        providers: &[polymux_settings::Provider],
        provider_id: &str,
        model_id: &str,
        reasoning: &str,
        fit: bool,
    ) -> Result<Self> {
        let mut matching = providers.iter().filter(|provider| {
            active(provider)
                .is_some_and(|connections| connections.iter().any(|c| c.id == provider_id))
        });
        let provider = matching
            .next()
            .filter(|p| servable(&p.kind))
            .ok_or(
                "serve registry model requires a configured custom OpenAI-compatible provider",
            )?;
        let signed_in = !local(&provider.kind);
        // Go registers each enabled connection as an endpoint, and the agent names that ID.
        if matching.next().is_some()
            || providers
                .iter()
                .filter_map(active)
                .flatten()
                .filter(|connection| connection.id == provider_id)
                .count()
                != 1
        {
            return Err(
                "serve registry model requires one enabled connection with the provider ID".into(),
            );
        }

        let mut matching = provider
            .models
            .0
            .iter()
            .flatten()
            .filter(|model| model.id == model_id);
        let model = matching
            .next()
            .filter(|model| chat_model(model))
            .ok_or("serve registry model requires an enabled text model")?;
        if matching.next().is_some() {
            return Err("serve registry model requires a unique model ID".into());
        }

        let mut names = HashSet::new();
        let mut headers = HashMap::new();
        for (name, value) in provider.headers.0.iter().flatten() {
            check_registry_header(name, &mut names)?;
            headers.insert(name.clone(), value.clone());
        }
        if !provider.session_header.is_empty() {
            check_registry_header(&provider.session_header, &mut names)?;
        }
        let image_input = model.tags.0.iter().flatten().any(|tag| tag == "vision");
        let context_window = u64::try_from(model.context_window).unwrap_or_default();
        if signed_in {
            // The sign-in is read and refreshed at each request, not here.
            return Ok(Self {
                model: model_id.to_owned(),
                headers,
                session_header: provider.session_header.clone(),
                context_window,
                image_input,
                route: Some(
                    route::Route::new(&provider.kind, model_id, provider_id, key_dir)?
                        .with_reasoning(reasoning),
                ),
                ..Self::default()
            });
        }
        let mut local = Self {
            url: provider.base_url.trim_end_matches('/').to_owned(),
            model: model_id.to_owned(),
            headers,
            session_header: provider.session_header.clone(),
            context_window,
            image_input,
            thinking: Some(if fit {
                fit_level(&model.reasoning.0, reasoning)
            } else {
                reasoning.to_owned()
            })
            .filter(|level| !matches!(level.as_str(), "" | "off")),
            registry_key: Some(RegistryKey {
                directory: key_dir.into(),
                id: provider_id.into(),
            }),
            ..Self::default()
        };
        local.validate_profile()?;
        Ok(local)
    }

    /// A Settings provider, which Go serves at whatever HTTP or HTTPS URL Settings holds.
    pub(crate) fn registry(&self) -> bool {
        self.registry_key.is_some()
    }

    pub(crate) fn provider_ca(&self) -> Result<Option<String>> {
        if self.provider_ca_file.is_empty() {
            return Ok(None);
        }
        if !self.configured_https || !Path::new(&self.provider_ca_file).is_absolute() {
            return Err(
                "providerCAFile requires a configured HTTPS provider and an absolute path".into(),
            );
        }
        const MAX_CA: usize = 16 << 10;
        let file = crate::sys::open(OpenOptions::new().read(true), &self.provider_ca_file, crate::sys::O_NOFOLLOW | crate::sys::O_NONBLOCK)?;
        let info = file.metadata()?;
        if !info.is_file()
            || crate::sys::mode(&info) & 0o022 != 0
            || !crate::sys::owned_or_root(&file)?
        {
            return Err("provider CA must be a regular PEM file owned by the server user or root and not writable by others".into());
        }
        let mut bytes = Vec::new();
        file.take((MAX_CA + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.is_empty() || bytes.len() > MAX_CA {
            return Err("invalid provider CA PEM size".into());
        }
        let mut pem = String::new();
        for item in rustls_pemfile::read_all(&mut bytes.as_slice()) {
            let rustls_pemfile::Item::X509Certificate(der) = item? else {
                return Err("provider CA file must contain only certificates".into());
            };
            if !x509_parser::parse_x509_certificate(&der).is_ok_and(|(rest, _)| rest.is_empty()) {
                return Err("invalid provider CA certificate".into());
            }
            pem.push_str("-----BEGIN CERTIFICATE-----\n");
            STANDARD.encode_string(&der, &mut pem);
            pem.push_str("\n-----END CERTIFICATE-----\n");
        }
        if pem.is_empty() {
            return Err("provider CA file contains no certificates".into());
        }
        Ok(Some(pem))
    }

    pub(crate) fn key(&self, allow_keyless: bool) -> Result<Zeroizing<String>> {
        if let Some(key) = &self.registry_key {
            return key.read(allow_keyless);
        }
        if let Some(key) = nonempty_env("POLYMUX_MODEL_KEY").or_else(|| nonempty_env(&self.key_env))
        {
            return Ok(Zeroizing::new(key));
        }
        if self.key_file.is_empty() {
            return Err("serve Octet requires a model credential".into());
        }
        let file = crate::sys::open(OpenOptions::new().read(true), &self.key_file, crate::sys::O_NONBLOCK)?;
        let info = file.metadata()?;
        if !info.is_file() || crate::sys::mode(&info) & 0o077 != 0 {
            return Err("model key file must be a private regular file".into());
        }
        let mut text = Zeroizing::new(String::new());
        file.take(8193).read_to_string(&mut text)?;
        let key = text.trim();
        if text.len() > 8192 || key.is_empty() || key.len() > 4096 || key.contains(['\r', '\n']) {
            return Err("invalid model key file".into());
        }
        Ok(Zeroizing::new(key.to_owned()))
    }
}

/// Go serves a type PiG has no provider for (custom, Ollama, LM Studio) over the OpenAI-compatible API at its URL.
fn local(kind: &str) -> bool {
    polymux_providers::catalogue(kind).is_some()
}

/// Whether chat can reach a provider of this type: a local one at its URL, or a PiG built-in this server routes.
pub(crate) fn servable(kind: &str) -> bool {
    local(kind) || route::known(kind)
}

pub(crate) fn check_registry_header(name: &str, names: &mut HashSet<String>) -> Result<()> {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "x-api-key"
            | "api-key"
            | "x-goog-api-key"
            | "host"
            | "connection"
            | "content-length"
            | "transfer-encoding"
            | "upgrade"
            | "content-type"
            | "accept"
            | "te"
            | "trailer"
            | "expect"
    ) || !names.insert(lower)
    {
        return Err("unsupported or duplicate serve registry provider header".into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn raw_registry_key(directory: &Path, id: &str) -> Result<Zeroizing<String>> {
    RegistryKey {
        directory: directory.into(),
        id: id.to_owned(),
    }
    .read(false)
}

struct RegistryKey {
    directory: PathBuf,
    id: String,
}

impl RegistryKey {
    fn read(&self, allow_keyless: bool) -> Result<Zeroizing<String>> {
        let keys = Keychain::new(&self.directory);
        let manifest = format!("{}#auth", self.id);
        #[cfg(any(target_os = "macos", windows))]
        let result = if !polymux_providers::keychain::file_backend() {
            self.read_scoped(&keys, &manifest)
        } else {
            self.read_file(&keys, &manifest)
        };
        #[cfg(not(any(target_os = "macos", windows)))]
        let result = self.read_file(&keys, &manifest);
        Self::validate(result?, allow_keyless)
    }

    fn validate(key: Option<Zeroizing<String>>, allow_keyless: bool) -> Result<Zeroizing<String>> {
        let Some(key) = key else {
            if allow_keyless {
                return Ok(Zeroizing::new(String::new()));
            }
            return Err("serve registry model requires a scoped provider API key".into());
        };
        // Go stores simple API keys of up to CHUNK bytes raw, with no whitespace normalization.
        if key.is_empty()
            || key.len() > polymux_providers::CHUNK
            || !key.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err("invalid scoped provider API key".into());
        }
        Ok(key)
    }

    fn read_file(&self, keys: &Keychain, manifest: &str) -> Result<Option<Zeroizing<String>>> {
        match std::fs::symlink_metadata(keys.file(manifest)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            _ => {
                return Err(
                    "serve registry model does not support structured provider credentials".into(),
                );
            }
        }
        let file = match crate::sys::open(OpenOptions::new().read(true), keys.file(&self.id), crate::sys::O_NOFOLLOW | crate::sys::O_NONBLOCK)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("serve registry model requires a scoped provider API key".into()),
        };
        let info = file.metadata()?;
        if !info.is_file()
            || crate::sys::mode(&info) & 0o077 != 0
            || !crate::sys::owned(&file)?
        {
            return Err(
                "serve registry provider API key must be an owner-only regular file".into(),
            );
        }
        let mut key = Zeroizing::new(String::new());
        file.take(polymux_providers::CHUNK as u64 + 1)
            .read_to_string(&mut key)
            .map_err(|_| "invalid scoped provider API key")?;
        Ok(Some(key))
    }

    #[cfg(windows)]
    fn read_scoped(&self, keys: &Keychain, manifest: &str) -> Result<Option<Zeroizing<String>>> {
        let lookup = |id: &str| -> Result<Option<Zeroizing<Vec<u8>>>> {
            keys.credential_lookup(id)
                .map(|found| found.map(Zeroizing::new))
                .map_err(|_| "could not check the scoped provider credential type".into())
        };
        if lookup(manifest)?.is_some() {
            return Err(
                "serve registry model does not support structured provider credentials".into(),
            );
        }
        let Some(raw) = lookup(&self.id)? else {
            return Ok(None);
        };
        let text = std::str::from_utf8(&raw).map_err(|_| "invalid scoped provider API key")?;
        Ok(Some(Zeroizing::new(text.to_owned())))
    }

    #[cfg(target_os = "macos")]
    fn read_scoped(&self, keys: &Keychain, manifest: &str) -> Result<Option<Zeroizing<String>>> {
        use std::{
            ffi::{c_char, c_void},
            ptr::{null, null_mut},
        };

        #[link(name = "Security", kind = "framework")]
        unsafe extern "C" {
            fn SecKeychainFindGenericPassword(
                keychains: *const c_void,
                service_len: u32,
                service: *const c_char,
                account_len: u32,
                account: *const c_char,
                password_len: *mut u32,
                password: *mut *mut c_void,
                item: *mut *mut c_void,
            ) -> i32;
        }

        let service = polymux_providers::SERVICE;
        let exists = |id: &str| -> Result<bool> {
            let account = keys.account(id);
            let status = unsafe {
                SecKeychainFindGenericPassword(
                    null(),
                    service.len() as u32,
                    service.as_ptr().cast(),
                    u32::try_from(account.len()).map_err(|_| "invalid provider account")?,
                    account.as_ptr().cast(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            };
            const ITEM_NOT_FOUND: i32 = -25300;
            match status {
                ITEM_NOT_FOUND => Ok(false),
                0 => Ok(true),
                _ => Err("could not check the scoped provider credential type".into()),
            }
        };
        if exists(manifest)? {
            return Err("serve registry model does not support structured provider credentials".into());
        }
        if !exists(&self.id)? {
            return Ok(None);
        }
        let raw = Zeroizing::new(
            keys.get_scoped(&self.id)
                .map_err(|_| "serve registry model requires a scoped provider API key")?,
        );
        let text = std::str::from_utf8(&raw).map_err(|_| "invalid scoped provider API key")?;
        Ok(Some(Zeroizing::new(text.to_owned())))
    }
}

fn nonempty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

/// Go's `ClampThinkingLevel` for a custom endpoint's model: it supports off, minimal, low, medium and high when it
/// declares a level above off (high when it declares none), and the nearest supported level answers any other.
fn fit_level(declared: &Option<Vec<String>>, level: &str) -> String {
    const RANK: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    if level.is_empty() {
        return String::new();
    }
    let levels = declared.as_deref().filter(|levels| !levels.is_empty());
    let reasons = levels.is_none_or(|levels| {
        levels
            .iter()
            .any(|l| RANK.contains(&l.as_str()) && l != "off")
    });
    let supported: &[&str] = if reasons { &RANK[..5] } else { &RANK[..1] };
    if supported.contains(&level) {
        return level.to_owned();
    }
    let Some(requested) = RANK.iter().position(|l| *l == level) else {
        return supported[0].to_owned();
    };
    RANK[requested..]
        .iter()
        .chain(RANK[..requested].iter().rev())
        .find(|candidate| supported.contains(candidate))
        .unwrap_or(&supported[0])
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fresh_sol_selection_respects_defaults_and_pins() {
        let meta = polymux_providers::Meta::catalogue();
        let dir = Path::new(".");
        for (kind, auth, window) in [
            ("openai", polymux_providers::AuthKind::ApiKey, 272_000),
            ("openai-codex", polymux_providers::AuthKind::OAuth, 500_000),
        ] {
            let models = polymux_providers::models(&meta, kind, auth, &[]).unwrap();
            let providers = serde_json::from_value::<Vec<polymux_settings::Provider>>(json!([{
                "id":"work","type":kind,"enabled":true,"models":models
            }])).unwrap();
            let unset = polymux_store::Agent::default();
            let fresh = Model::for_turn(dir, &unset, &providers, ("", "")).unwrap();
            assert_eq!(fresh.model, "gpt-6.2-sol");
            assert!(fresh.route.is_some() && fresh.image_input);
            assert_eq!(fresh.context_window, window);
            let old = ("work", "gpt-6.1-sol");
            assert_eq!(Model::for_turn(dir, &unset, &providers, old).unwrap().model, old.1);
            let pinned = serde_json::from_value(json!({"provider":"work","model":old.1})).unwrap();
            let pinned = Model::for_turn(dir, &pinned, &providers, ("work", "gpt-6.2-sol")).unwrap();
            assert_eq!(pinned.model, old.1);
            assert!(pinned.image_input);
        }
    }

    #[test]
    fn text_membership_controls_auto_and_pinned_choices() {
        let providers: Vec<polymux_settings::Provider> = serde_json::from_value(json!([{
            "id":"p","type":"custom","enabled":true,"models":[
                {"id":"blind","enabled":true,"tags":["vision"]},
                {"id":"off","enabled":false,"tags":["text","vision"]},
                {"id":"mixed","enabled":true,"tags":["vision","text","image-gen"]},
                {"id":"plain","enabled":true,"tags":[]}
            ]
        }])).unwrap();
        let dir = Path::new(".");
        let unset = polymux_store::Agent::default();
        let fresh = Model::for_turn(dir, &unset, &providers, ("p", "blind")).unwrap();
        assert_eq!(fresh.model, "mixed");
        assert!(fresh.image_input && fresh.route.is_none());
        for id in ["blind", "off"] {
            let pinned = serde_json::from_value(json!({"provider":"p","model":id})).unwrap();
            assert!(Model::for_turn(dir, &pinned, &providers, ("", "")).is_err());
        }
        assert!(!Model::connection(dir, &providers, "p", "plain", "", false).unwrap().image_input);
    }

    #[test]
    fn unset_follows_settings_but_removed_pins_do_not() {
        let providers: Vec<polymux_settings::Provider> = serde_json::from_value(json!([
            {"id":"first","type":"custom","enabled":true,"models":[{"id":"a","enabled":true}]},
            {"id":"second","type":"custom","enabled":true,"models":[{"id":"b","enabled":true}]}
        ])).unwrap();
        let unset = polymux_store::Agent::default();
        let dir = Path::new(".");
        let select = |default| Model::for_turn(dir, &unset, &providers, default).unwrap().model;
        assert_eq!(select(("second", "b")), "b");
        assert_eq!(select(("removed", "b")), "a");
        assert!(unset.model().is_empty());
        let pinned = serde_json::from_value(json!({"provider":"removed","model":"b"})).unwrap();
        let err = Model::for_turn(dir, &pinned, &providers, ("second", "b")).err().unwrap();
        assert!(matches!(err.downcast_ref(), Some(Unconfigured::Missing)));
        let err = Model::for_turn(dir, &unset, &[], ("", "")).err().unwrap();
        assert!(matches!(err.downcast_ref(), Some(Unconfigured::None)));
    }

    #[test]
    fn unset_walks_the_preferences_and_never_takes_a_model_for_being_first() {
        let providers = |list: serde_json::Value| -> Vec<polymux_settings::Provider> {
            serde_json::from_value(list).unwrap()
        };
        let legacy = json!({"id":"legacy","type":"openai","enabled":true,"models":[
            {"id":"gpt-4","enabled":true,"tags":["text"]},
            {"id":"gpt-6.2-sol","enabled":false,"tags":["text"]}]});
        let next = json!({"id":"next","type":"openai","enabled":true,"models":[
            {"id":"gpt-4","enabled":true,"tags":["text"]},
            {"id":"gpt-6.2-sol","enabled":false,"tags":["text"]},
            {"id":"gpt-6-sol","enabled":true,"tags":["text"]}]});
        let local = json!({"id":"local","type":"custom","enabled":true,"models":[
            {"id":"first","enabled":true},{"id":"second","enabled":true}]});
        let none = ("", "");
        assert_eq!(
            auto_model(&providers(json!([legacy, next])), none),
            Some(("next", "gpt-6-sol"))
        );
        assert_eq!(
            auto_model(&providers(json!([legacy, local])), none),
            Some(("local", "first"))
        );
        assert_eq!(auto_model(&providers(json!([legacy])), none), None);
        let unset = polymux_store::Agent::default();
        let reason = |list: serde_json::Value| {
            let err = Model::for_turn(Path::new("."), &unset, &providers(list), none)
                .err()
                .unwrap();
            match err.downcast_ref::<Unconfigured>() {
                Some(Unconfigured::None) => "none",
                Some(Unconfigured::Unsuitable) => "unsuitable",
                _ => "other",
            }
        };
        assert_eq!(
            reason(json!([legacy])),
            "unsuitable",
            "a provider is set up, just nothing suitable on it"
        );
        assert_eq!(reason(json!([])), "none");
        let off = json!({"id":"off","type":"custom","enabled":false,"models":[
            {"id":"m","enabled":true}]});
        assert_eq!(
            reason(json!([off])),
            "none",
            "a turned-off provider is not set up for a turn"
        );
        assert_eq!(
            auto_model(&providers(json!([legacy])), ("legacy", "gpt-4")),
            Some(("legacy", "gpt-4")),
            "the default model the user chose still wins"
        );
    }

    #[test]
    fn own_provider_precedes_server_endpoint() {
        let fixture = "http://127.0.0.1:9/v1";
        let vars = |name: &str| (name == "POLYMUX_MODEL_URL").then(|| fixture.to_owned());
        let data = env::temp_dir().join(format!("polymux-no-profile-{}", std::process::id()));
        let providers: Vec<polymux_settings::Provider> = serde_json::from_value(json!([
            {"id":"p","type":"custom","enabled":true,"models":[{"id":"m","enabled":true}]}
        ])).unwrap();
        let unset = polymux_store::Agent::default();
        let turn = |providers: &[polymux_settings::Provider]| {
            Model::for_turn(&data, &unset, providers, ("", ""))
        };
        let own = Model::or_endpoint(&data, vars, turn(&providers)).unwrap();
        assert_eq!(own.model, "m");
        assert_ne!(own.url, fixture);
        assert_eq!(own.chain.unwrap().own.0, "p");
        let server = Model::or_endpoint(&data, vars, turn(&[])).unwrap();
        assert_eq!(server.url, fixture);
        assert!(server.chain.is_none());
    }

    #[test]
    fn disabled_primary_is_not_a_pin_to_its_enabled_sibling() {
        let providers: Vec<polymux_settings::Provider> = serde_json::from_value(json!([{
            "id":"p","type":"custom","enabled":true,"models":[{"id":"m","enabled":true}],
            "connections":[{"id":"p","enabled":false},{"id":"p~2","enabled":true}]
        }])).unwrap();
        let dir = Path::new(".");
        let unset = polymux_store::Agent::default();
        let pinned = serde_json::from_value(json!({"provider":"p","model":"m"})).unwrap();
        // Go's autoModel selects the provider ID, then modelRef requires that exact connection.
        for agent in [&unset, &pinned] {
            for default in [("", ""), ("p", "m")] {
                let err = Model::for_turn(dir, agent, &providers, default).err().unwrap();
                assert!(matches!(err.downcast_ref(), Some(Unconfigured::Missing)));
            }
        }
        let sibling = serde_json::from_value(json!({"provider":"p~2","model":"m"})).unwrap();
        let model = Model::for_turn(dir, &sibling, &providers, ("", "")).unwrap();
        assert_eq!(model.chain.unwrap().own.0, "p~2");
    }

    #[test]
    fn only_absent_custom_keys_can_be_keyless() {
        let dir = env::temp_dir().join(format!("polymux-scoped-key-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let keys = Keychain::with_backend(&dir, polymux_providers::Backend::File);
        let key = RegistryKey { directory: dir.clone(), id: "p".into() };
        let read = |allow| RegistryKey::validate(key.read_file(&keys, "p#auth")?, allow);
        assert!(read(true).unwrap().is_empty());
        assert!(read(false).is_err());
        let file = keys.file("p");
        std::fs::write(&file, "saved").unwrap();
        crate::sys::set_mode(&file, 0o600).unwrap();
        assert_eq!(read(true).unwrap().as_str(), "saved");
        for bad in ["", " bad", "key\n"] {
            std::fs::write(&file, bad).unwrap();
            assert!(read(true).is_err());
        }
        // Windows has no group or other bits to widen.
        #[cfg(unix)]
        {
            std::fs::write(&file, "saved").unwrap();
            crate::sys::set_mode(&file, 0o644).unwrap();
            assert!(read(true).is_err());
        }
        std::fs::remove_file(file).unwrap();
        std::fs::write(keys.file("p#auth"), "manifest").unwrap();
        assert!(read(true).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
