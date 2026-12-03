use base64::{Engine, engine::general_purpose::STANDARD};
use hyper::{HeaderMap, Uri, header::HeaderName};
use serde::Deserialize;
use std::{
    collections::HashMap,
    env,
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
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
    #[serde(rename = "providerCAFile")]
    provider_ca_file: String,
    #[serde(skip)]
    pub configured_https: bool,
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
        if !config.url.is_empty() {
            let url: Uri = config
                .url
                .parse()
                .map_err(|_| "invalid model.json provider URL")?;
            config.configured_https = url.scheme_str() == Some("https");
        }
        if let Some(url) = nonempty_env("POLYMUX_MODEL_URL") {
            if config.configured_https && url != config.url {
                return Err("POLYMUX_MODEL_URL cannot override a configured HTTPS provider".into());
            }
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
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.provider_ca_file)?;
        let info = file.metadata()?;
        if !info.is_file()
            || info.permissions().mode() & 0o022 != 0
            || info.uid() != 0 && info.uid() != unsafe { libc::geteuid() }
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
