use hyper::{HeaderMap, header::HeaderName};
use serde::Deserialize;
use std::{
    collections::HashMap,
    env,
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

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
}

impl Model {
    pub(crate) fn load(dir: &Path) -> Result<Self> {
        let mut config: Self = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(dir.join("model.json"))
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
            Err(err) if err.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(err) => return Err(err.into()),
        };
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
        if let Some(url) = nonempty_env("POLYMUX_MODEL_URL") {
            config.provider_diagnostics &= url == config.url;
            config.image_input &= url == config.url;
            config.url = url;
        }
        if let Some(model) = nonempty_env("POLYMUX_MODEL") {
            config.image_input &= model == config.model;
            config.model = model;
        }
        if config.model.is_empty() {
            config.model = "openai/gpt-6.1-sol".into();
        }
        Ok(config)
    }

    pub(crate) fn key(&self) -> Result<Zeroizing<String>> {
        if let Some(key) = nonempty_env("POLYMUX_MODEL_KEY").or_else(|| nonempty_env(&self.key_env))
        {
            return Ok(Zeroizing::new(key));
        }
        if self.key_file.is_empty() {
            return Err("serve Octet requires a model credential".into());
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&self.key_file)?;
        let info = file.metadata()?;
        if !info.is_file() || info.permissions().mode() & 0o077 != 0 {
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

fn nonempty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}
