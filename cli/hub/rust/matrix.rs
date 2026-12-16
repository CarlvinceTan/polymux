// Matrix client: the access token comes from the Keychain on every call, so a
// command is stateless and never relies on a login step.
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{process::Command, time::Duration};

use crate::hub::{TOKEN_SERVICE, homeserver, mxid};

/// One read-only session keeps the same endpoint and credential through a wait operation.
pub struct Reader {
    base: String,
    token: String,
    agent: ureq::Agent,
}

impl Reader {
    pub fn open() -> Result<Self> {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .max_redirects(0)
            .build()
            .into();
        Ok(Self {
            base: homeserver().trim_end_matches('/').to_owned(),
            token: read_token()?,
            agent,
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let mut response = self
            .agent
            .get(format!("{}{}", self.base, path))
            .header("Authorization", &format!("Bearer {}", self.token))
            .call()
            .context("read Matrix reply timeline")?;
        if response.status() != 200 {
            bail!("Matrix returned HTTP {}", response.status());
        }
        Ok(response
            .body_mut()
            .with_config()
            .limit(8 << 20)
            .read_json::<T>()?)
    }
}

pub fn read_token() -> Result<String> {
    // Keychain first, then ~/.config/hub/matrix-token (mode 600) for headless use.
    if let Ok(output) = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-a", &mxid(), "-s", TOKEN_SERVICE, "-w"])
        .output()
    {
        if output.status.success() {
            let token = String::from_utf8(output.stdout)
                .context("token is not UTF-8")?
                .trim()
                .to_string();
            if !token.is_empty() {
                return Ok(token);
            }
        }
    }
    read_token_file()
}

fn read_token_file() -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let home = std::env::var("HOME").context("HOME is not set")?;
    let path = std::path::Path::new(&home).join(".config/hub/matrix-token");
    let meta = std::fs::metadata(&path).with_context(|| {
        format!("no Matrix access token in the Keychain (service {TOKEN_SERVICE}) or at {}", path.display())
    })?;
    if meta.permissions().mode() & 0o077 != 0 {
        bail!("{} must be mode 600", path.display());
    }
    let token = std::fs::read_to_string(&path)
        .context("read token file")?
        .trim()
        .to_string();
    if token.is_empty() {
        bail!("token file {} is empty", path.display());
    }
    Ok(token)
}

/// Raw bytes of a GET (media downloads), refusing anything over `max` bytes.
pub fn get_bytes(path: &str, max: usize) -> Result<Vec<u8>> {
    let token = read_token()?;
    let url = format!("{}{}", homeserver(), path);
    let mut response = ureq::get(&url)
        .header("Authorization", &format!("Bearer {token}"))
        .config()
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .call()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let bytes = response.body_mut().with_config().limit(max as u64).read_to_vec()?;
    Ok(bytes)
}

pub fn get(path: &str) -> Result<Value> {
    request("GET", path, None)
}

pub fn post(path: &str, body: &Value) -> Result<Value> {
    request("POST", path, Some(body))
}

pub fn put(path: &str, body: &Value) -> Result<Value> {
    request("PUT", path, Some(body))
}

fn request(method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    let token = read_token()?;
    let url = format!("{}{}", homeserver(), path);
    let auth = format!("Bearer {token}");
    let timeout = Duration::from_secs(30);
    let result = match (method, body) {
        ("GET", None) => ureq::get(&url)
            .header("Authorization", &auth)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .call(),
        ("GET", Some(_)) => bail!("GET does not take a body"),
        ("POST", Some(value)) => ureq::post(&url)
            .header("Authorization", &auth)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .send_json(value),
        ("PUT", Some(value)) => ureq::put(&url)
            .header("Authorization", &auth)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .send_json(value),
        ("POST", None) => ureq::post(&url)
            .header("Authorization", &auth)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .send_empty(),
        ("PUT", None) => ureq::put(&url)
            .header("Authorization", &auth)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .send_empty(),
        (other, _) => bail!("unsupported HTTP method {other}"),
    };
    match result {
        Ok(mut response) => Ok(response
            .body_mut()
            .read_json::<Value>()
            .unwrap_or(Value::Null)),
        Err(ureq::Error::StatusCode(code)) => bail!("Matrix {code}"),
        Err(error) => bail!("{error}"),
    }
}
