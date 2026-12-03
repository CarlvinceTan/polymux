use super::{
    Http, KeyPath, Settings, check_key_files, describe, json_reply, key_store, native_denial,
    no_store, write,
};
use crate::{Body, fail, maintenance::updating, model};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    HeaderMap, Request, Response, StatusCode, Uri,
    body::{Bytes, Incoming},
    client::conn::http1,
    header,
};
use hyper_util::rt::TokioIo;
use polymux_providers::Keychain;
use polymux_settings::{GoList, ProviderModel, to_json};
use serde::Deserialize;
use std::{collections::HashSet, env, fs, io::ErrorKind, net::SocketAddr, time::Duration};
use tokio::{
    net::TcpStream,
    task::JoinSet,
    time::{Instant, timeout_at},
};
use zeroize::Zeroizing;

pub(crate) struct Target {
    base: String,
    host: String,
    path: String,
    peer: SocketAddr,
}

pub(crate) fn provider(path: &str) -> Option<String> {
    let mut segments = path.strip_prefix('/')?.split('/');
    let mut next = || {
        percent_encoding::percent_decode_str(segments.next()?)
            .decode_utf8()
            .ok()
    };
    if next()? != "providers" {
        return None;
    }
    let id = next()?.into_owned();
    (next()? == "test" && segments.next().is_none() && !id.is_empty()).then_some(id)
}

impl Target {
    pub(crate) fn configured(first_bot: bool) -> super::super::Result<Option<Self>> {
        const ENV: &str = "POLYMUX_FIXTURE_DISCOVERY_BASE";
        let base = match env::var(ENV) {
            Err(env::VarError::NotPresent) => return Ok(None),
            result => result?,
        };
        if !first_bot {
            return Err("fixture provider discovery requires disposable first-bot mode".into());
        }
        Self::parse(&base).map(Some)
    }

    fn parse(base: &str) -> super::super::Result<Self> {
        let base = base.trim_end_matches('/').to_owned();
        let uri: Uri = base.parse().map_err(|_| "invalid discovery fixture URL")?;
        let url = url::Url::parse(&base).map_err(|_| "invalid discovery fixture URL")?;
        let port = uri.port_u16().filter(|port| *port != 0);
        if uri.scheme_str() != Some("http")
            || url.host_str() != Some("127.0.0.1")
            || uri.host() != Some("127.0.0.1")
            || uri.query().is_some()
            || base.contains(['#', '@', '\\'])
            || uri.path() != url.path()
            || port.is_none()
        {
            return Err("fixture provider discovery requires an explicit loopback HTTP URL".into());
        }
        let port = port.unwrap();
        let host = format!("127.0.0.1:{port}");
        if uri.authority().map(|authority| authority.as_str()) != Some(host.as_str()) {
            return Err(
                "fixture provider discovery requires a canonical loopback authority".into(),
            );
        }
        let peer = SocketAddr::from(([127, 0, 0, 1], port));
        let path = format!("{}/models", uri.path().trim_end_matches('/'));
        Ok(Self {
            base,
            host,
            path,
            peer,
        })
    }

    pub(crate) async fn reply(
        &self,
        http: &Http,
        request: &Request<Incoming>,
        id: &str,
        owner: bool,
    ) -> Response<Body> {
        let mut reply = self.discover(http, request, id, owner).await;
        no_store(&mut reply);
        reply
    }

    async fn discover(
        &self,
        http: &Http,
        request: &Request<Incoming>,
        id: &str,
        owner: bool,
    ) -> Response<Body> {
        if let Some(denied) = native_denial(request) {
            return denied;
        }
        if !owner {
            return fail(
                StatusCode::FORBIDDEN,
                "owner_required",
                "Only the local owner can discover models.",
            );
        }
        let connection =
            form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
                .find(|(name, _)| name == "connection")
                .map(|(_, value)| value)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| id.into());
        let scope = KeyPath {
            provider: id.to_owned(),
            connection: connection.into_owned(),
        };
        let snapshot = running(http, |settings| self.snapshot(settings, &scope));
        let (epoch, headers, key) = match snapshot {
            Ok(prepared) => prepared,
            Err(reply) => return reply,
        };
        let mut stop = http.admission.clone();
        let output = tokio::select! {
            biased;
            _ = stop.changed() => return updating(),
            output = self.fetch(headers, key.as_deref().map(String::as_str)) => output,
        };
        let models = match output {
            Ok(models) => models,
            Err(reply) => return reply,
        };
        let save =
            running(http, |settings| {
                if settings.providers_epoch() != epoch {
                    return Err(fail(
                        StatusCode::CONFLICT,
                        "provider_changed",
                        "Providers changed during discovery. Retry.",
                    ));
                }
                let mut list = settings.store.providers();
                let index = list
                    .iter()
                    .position(|provider| provider.id == id)
                    .ok_or_else(super::unknown_provider)?;
                list[index].models = GoList(Some(models));
                for (order, provider) in list.iter_mut().enumerate() {
                    provider.order = order as i64;
                }
                settings.save_providers(&list).map_err(|_| fail(
                StatusCode::BAD_REQUEST, "provider_save",
                "Could not save provider: use unique IDs and keep credentials out of headers.",
            ))?;
                let views = describe(Keychain::new(&settings.key_dir), &list[index..=index]);
                Ok(to_json(&views[0]))
            });
        match save {
            Ok(value) => json_reply(value),
            Err(reply) => reply,
        }
    }

    fn snapshot(
        &self,
        settings: &Settings,
        scope: &KeyPath,
    ) -> Result<(u64, HeaderMap, Option<Zeroizing<String>>), Response<Body>> {
        let list = settings.store.providers();
        let provider = scope.owner(&list)?;
        if provider.base_url.trim_end_matches('/') != self.base {
            return Err(invalid_url());
        }
        let mut names = HashSet::new();
        let mut headers = HeaderMap::new();
        for (name, value) in provider.headers.0.iter().flatten() {
            model::check_registry_header(name, &mut names).map_err(|_| invalid_url())?;
            let name =
                header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid_url())?;
            let value = header::HeaderValue::from_str(value).map_err(|_| invalid_url())?;
            headers.insert(name, value);
        }
        let keys = Keychain::new(&settings.key_dir);
        let id = &scope.connection;
        check_key_files(&keys, id, &format!("{id}#auth")).map_err(|_| key_store())?;
        let key = match fs::symlink_metadata(keys.file(id)) {
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(_) => return Err(key_store()),
            Ok(_) => Some(model::raw_registry_key(&settings.key_dir, id).map_err(|_| key_store())?),
        };
        Ok((settings.providers_epoch(), headers, key))
    }

    async fn fetch(
        &self,
        mut headers: HeaderMap,
        key: Option<&str>,
    ) -> Result<Vec<ProviderModel>, Response<Body>> {
        headers.insert(
            header::HOST,
            header::HeaderValue::from_str(&self.host).map_err(|_| invalid_url())?,
        );
        if let Some(key) = key {
            let secret = Zeroizing::new(format!("Bearer {key}"));
            let mut bearer = header::HeaderValue::from_str(&secret).map_err(|_| key_store())?;
            bearer.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, bearer);
        }
        let mut request = Request::get(self.path.as_str())
            .body(Full::new(Bytes::new()))
            .map_err(|_| invalid_url())?;
        *request.headers_mut() = headers;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut driver = JoinSet::new();
        let response = timeout_at(deadline, async {
            let stream = TcpStream::connect(self.peer)
                .await
                .map_err(|_| unreachable_provider())?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|_| unreachable_provider())?;
            driver.spawn(connection);
            sender
                .send_request(request)
                .await
                .map_err(|_| unreachable_provider())
        })
        .await
        .map_err(|_| unreachable_provider())??;
        if response.status() != StatusCode::OK {
            return Err(rejected());
        }
        let data = timeout_at(
            deadline,
            Limited::new(response.into_body(), 1 << 20).collect(),
        )
        .await
        .map_err(|_| rejected())?
        .map_err(|_| rejected())?
        .to_bytes();
        models(&data, key)
    }
}

fn running<T>(
    http: &Http,
    action: impl FnOnce(&Settings) -> Result<T, Response<Body>>,
) -> Result<T, Response<Body>> {
    write(http, occupied, |settings| {
        http.maintenance
            .as_ref()
            .expect("configured discovery requires first-bot admission")
            .while_running(|| action(settings))
            .unwrap_or_else(|| Err(updating()))
    })
}

#[derive(Default, Deserialize)]
struct ModelList {
    data: Option<Vec<Option<Model>>>,
}

#[derive(Default, Deserialize)]
struct Model {
    id: Option<String>,
    tags: Option<Vec<String>>,
    context_length: Option<i64>,
}

fn models(bytes: &[u8], key: Option<&str>) -> Result<Vec<ProviderModel>, Response<Body>> {
    let bytes = super::super::settings::json_text(bytes);
    let reply = serde_json::Deserializer::from_slice(&bytes)
        .into_iter::<Option<ModelList>>()
        .next()
        .ok_or_else(rejected)?
        .map_err(|_| rejected())?
        .unwrap_or_default();
    reply
        .data
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            let entry = entry.unwrap_or_default();
            let id = entry
                .id
                .filter(|id| !id.is_empty())
                .ok_or_else(|| provider_error("Provider returned a model without an ID."))?;
            let tags = entry.tags.unwrap_or_default();
            if key.is_some_and(|key| id.contains(key) || tags.iter().any(|tag| tag.contains(key))) {
                return Err(rejected());
            }
            Ok(ProviderModel {
                id,
                tags: GoList(Some(tags)),
                enabled: true,
                context_window: entry.context_length.unwrap_or_default(),
                ..ProviderModel::default()
            })
        })
        .collect()
}

fn invalid_url() -> Response<Body> {
    fail(
        StatusCode::BAD_REQUEST,
        "invalid_url",
        "Enter a valid provider URL.",
    )
}

fn provider_error(message: &str) -> Response<Body> {
    fail(StatusCode::BAD_GATEWAY, "provider_test", message)
}

fn rejected() -> Response<Body> {
    provider_error("Provider rejected model discovery. Check the key and endpoint.")
}

fn unreachable_provider() -> Response<Body> {
    provider_error("Could not reach provider. Check the endpoint and retry.")
}

fn occupied() -> Response<Body> {
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "provider_runtime_active",
        "Rust serve can only discover models before its first bot is created.",
    )
}

#[cfg(test)]
mod tests {
    use super::Target;

    #[test]
    fn discovery_pins_a_canonical_literal_loopback_target() {
        let target = Target::parse("http://127.0.0.1:3000/v1/").unwrap();
        assert_eq!(target.peer.to_string(), "127.0.0.1:3000");
        assert_eq!(target.path, "/v1/models");
        for invalid in [
            "http://localhost:3000/v1",
            "http://127.0.0.1/v1",
            "http://127.0.0.1:0/v1",
            "https://127.0.0.1:3000/v1",
            "http://127.0.0.1:3000/a/../v1",
            "http://127.0.0.1:3000/v1?key=foo",
            "http://127.0.0.1:3000/v1#models",
            "http://user@127.0.0.1:3000/v1",
            "http://192.0.2.1:3000/v1",
        ] {
            assert!(Target::parse(invalid).is_err(), "{invalid}");
        }
    }
}
