//! Go's `internal/acp`: a bot delegates bounded work to an external Agent
//! Client Protocol agent (Claude Code, opencode, ...) by launching it over
//! stdio and driving one session. The external agent owns its own tools and
//! model; this module only relays the prompt, streams its activity back as
//! deltas, and returns its final text.
mod client;
mod install;
pub(crate) mod registry;
mod types;

pub(crate) use client::{Config, Delta, Failure, Session};
pub(crate) use registry::{Agent, Launch, REGISTRY_URL, Registry};

use std::time::Duration;

/// Fetches `url`, failing on anything but a success.
async fn http_get(url: &str) -> Result<reqwest::Response, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|err| err.to_string())?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|err| format!("acp: {url}: {err}"))?;
    if !response.status().is_success() {
        return Err(format!("acp: registry returned {}", response.status()));
    }
    Ok(response)
}
