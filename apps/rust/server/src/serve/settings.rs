use crate::{Body, fail, full, response};
use hyper::{Response, StatusCode, header};
use polymux_providers::{Keychain, active};
use polymux_settings::{GoList, Store, to_json};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub(super) struct Settings {
    store: Store,
    key_dir: PathBuf,
    cached: Mutex<Option<(Instant, String)>>,
}

impl Settings {
    pub(super) fn open(data: &Path, key_dir: PathBuf) -> Result<Self, polymux_settings::Error> {
        Ok(Self {
            store: Store::open(&data.join("settings.json"))?,
            key_dir,
            cached: Mutex::new(None),
        })
    }

    pub(super) async fn reply(&self) -> Response<Body> {
        let mut cached = self.cached.lock().await;
        if let Some((checked, body)) = &*cached
            && checked.elapsed() <= Duration::from_secs(30)
        {
            return snapshot(body.clone());
        }

        let mut settings = self.store.snapshot();
        let providers = self.store.providers();
        let keys = Keychain::new(self.key_dir.clone());
        // Settings polling should not block an HTTP executor thread on the keychain.
        let payload = tokio::task::spawn_blocking(move || {
            let found = ["gemini", "openai"]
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
                .collect();
            settings.speech_keys = GoList(Some(found));
            to_json(&settings).map(|json| format!("{json}\n"))
        })
        .await;
        let Ok(Some(body)) = payload else {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server",
                "The server could not complete this request.",
            );
        };
        *cached = Some((Instant::now(), body.clone()));
        snapshot(body)
    }
}

fn snapshot(body: String) -> Response<Body> {
    let mut reply = response(StatusCode::OK, "application/json", full(body));
    reply.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    reply
}
