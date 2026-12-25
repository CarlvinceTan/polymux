//! What every tool call reads on its way to the gates: the plugin rows, cached by the store's plugin revision, and one
//! HTTP client for plugin services. Kept free of server types so the benches can include it.

use polymux_store::Store;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// One plugin row, with its record parsed once. `info` is `None` when the record didn't parse.
pub(crate) struct Row<T> {
    pub(crate) name: String,
    pub(crate) chats: Vec<String>,
    pub(crate) info: Option<T>,
}

/// The plugin rows as of one revision. Readers hold the store's lock, so rows and revision agree.
pub(crate) struct Rows<T> {
    slot: Mutex<Option<(u64, Arc<Vec<Row<T>>>)>>,
}

impl<T> Rows<T> {
    pub(crate) const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }

    /// The rows at the store's current revision, and that revision. A store without one is read every time.
    pub(crate) fn read(
        &self,
        store: &Store,
        parse: impl Fn(&str) -> Option<T>,
    ) -> rusqlite::Result<(Option<u64>, Arc<Vec<Row<T>>>)> {
        let Ok(rev) = store.plugin_rev() else {
            return Ok((None, Arc::new(load(store, &parse)?)));
        };
        let mut slot = self.slot.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some((cached, rows)) = slot.as_ref()
            && *cached == rev
        {
            return Ok((Some(rev), rows.clone()));
        }
        let rows = Arc::new(load(store, &parse)?);
        *slot = Some((rev, rows.clone()));
        Ok((Some(rev), rows))
    }
}

pub(crate) fn load<T>(
    store: &Store,
    parse: &impl Fn(&str) -> Option<T>,
) -> rusqlite::Result<Vec<Row<T>>> {
    Ok(store
        .plugins()?
        .into_iter()
        .map(|saved| Row {
            info: parse(&saved.data),
            name: saved.name,
            chats: saved.chats,
        })
        .collect())
}

/// The client every plugin request shares, so loopback connections are reused. Each request sets its own timeout.
pub(crate) fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("plugin client")
    })
}

/// POSTs `body` to a plugin service and returns at most `limit` bytes of a 200 answer, or nothing.
pub(crate) async fn post(
    address: &str,
    token: &str,
    path: &str,
    body: String,
    wait: Duration,
    limit: usize,
) -> Option<bytes::Bytes> {
    let response = client()
        .post(format!("http://{address}{path}"))
        .timeout(wait)
        .header("Authorization", format!("Bearer {token}"))
        .body(body)
        .send()
        .await
        .ok()?;
    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    Some(bytes.slice(..bytes.len().min(limit)))
}
