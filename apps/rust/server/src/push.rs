//! Go's `internal/push`: ES256 provider tokens and one APNs delivery attempt.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use polymux_store::{Push, PushResult, PushState};
use ring::{
    digest,
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, ECDSA_P384_SHA384_FIXED_SIGNING, EcdsaKeyPair},
};
use serde::Deserialize;
use std::{
    env, fs,
    io::{BufReader, Cursor},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Apple's production host.
const PRODUCTION: &str = "https://api.push.apple.com";
/// The host a sandbox installation reaches.
const SANDBOX: &str = "https://api.sandbox.push.apple.com";
/// The app these alerts reach; Go fixes it where the sender is opened.
const TOPIC: &str = "com.flarehq.polymux.app";
/// Apple rejects provider tokens older than an hour, so mint one well inside.
const TOKEN_AGE: Duration = Duration::from_secs(40 * 60);
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PAYLOAD: usize = 4096;

#[derive(Clone)]
pub(crate) struct Config {
    path: PathBuf,
    key_id: String,
    team_id: String,
    topic: String,
    /// Replaces the Apple host; production leaves it empty.
    endpoint: String,
}

pub(crate) struct Sender {
    config: Config,
    key: EcdsaKeyPair,
    random: SystemRandom,
    client: reqwest::Client,
    token: Mutex<Option<(String, Instant)>>,
}

/// Opens the sender a serve process was configured for, reading the environment
/// Go's `serve.go` reads.
pub(crate) fn from_env() -> Result<Option<Arc<Sender>>, String> {
    let path = env::var("POLYMUX_APNS_KEY_FILE").unwrap_or_default();
    if path.is_empty() {
        return Ok(None);
    }
    Ok(Some(Arc::new(open(Config {
        path: PathBuf::from(path),
        key_id: env::var("POLYMUX_APNS_KEY_ID").unwrap_or_default(),
        team_id: env::var("POLYMUX_APNS_TEAM_ID").unwrap_or_default(),
        topic: TOPIC.to_owned(),
        // Go's `push.Config.Endpoint` exists only for tests; this is its door.
        endpoint: env::var("POLYMUX_APNS_ENDPOINT").unwrap_or_default(),
    })?)))
}

pub(crate) fn open(config: Config) -> Result<Sender, String> {
    if config.path.as_os_str().is_empty()
        || config.key_id.len() != 10
        || config.team_id.len() != 10
        || config.topic.is_empty()
        || config.topic.contains(['\r', '\n'])
    {
        return Err("incomplete APNs configuration".into());
    }
    let info = fs::metadata(&config.path).map_err(|_| "APNs key file unavailable")?;
    if !info.is_file() || crate::sys::mode(&info) & 0o077 != 0 || info.len() > 16384 {
        return Err("APNs key requires an owner-only regular file".into());
    }
    let data = fs::read(&config.path).map_err(|_| "APNs key file unavailable")?;
    let mut reader = BufReader::new(Cursor::new(data));
    let key = match rustls_pemfile::read_one(&mut reader) {
        Ok(Some(rustls_pemfile::Item::Pkcs8Key(key))) => key.secret_pkcs8_der().to_vec(),
        _ => return Err("invalid APNs signing key".into()),
    };
    let random = SystemRandom::new();
    let key = match EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &key, &random) {
        Ok(key) => key,
        Err(_) => {
            // Go tells a key that is merely not ES256 apart from one it cannot parse.
            let other =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, &key, &random).is_ok();
            return Err(if other {
                "APNs requires an ES256 key"
            } else {
                "invalid APNs signing key"
            }
            .into());
        }
    };
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|_| "invalid APNs configuration".to_owned())?;
    Ok(Sender {
        config,
        key,
        random,
        client,
        token: Mutex::new(None),
    })
}

impl Sender {
    /// Returns the cached provider token, minting one ES256 JWT when it aged out.
    fn token(&self) -> Result<String, ring::error::Unspecified> {
        let mut cached = self.token.lock().unwrap();
        if let Some((token, issued)) = cached.as_ref()
            && issued.elapsed() < TOKEN_AGE
        {
            return Ok(token.clone());
        }
        let issued = Instant::now();
        let header = serde_json::json!({"alg": "ES256", "kid": self.config.key_id});
        let claims = serde_json::json!({"iss": self.config.team_id, "iat": seconds()});
        let payload = format!(
            "{}.{}",
            encode(header.to_string().as_bytes()),
            encode(claims.to_string().as_bytes())
        );
        // Ring hashes the signing input itself, so this is ES256 over the JWT.
        let signature = self.key.sign(&self.random, payload.as_bytes())?;
        let token = format!("{payload}.{}", encode(signature.as_ref()));
        *cached = Some((token.clone(), issued));
        Ok(token)
    }

    /// One delivery attempt. A dropped connection stays unknown, never retried.
    pub(crate) async fn send(&self, push: &Push, deadline: Option<Instant>) -> PushResult {
        let failed = PushResult {
            state: PushState::Failed,
            after: None,
        };
        let Ok(token) = self.token() else {
            return failed;
        };
        let data = serde_json::json!({
            "aps": {
                "alert": {"title": push.notice.title, "body": push.notice.body},
                "sound": "default",
                "thread-id": push.notice.conversation_id,
            },
            "server": push.device.server,
            "conversationID": push.notice.conversation_id,
            "messageID": push.notice.message_id,
        })
        .to_string();
        if data.len() > MAX_PAYLOAD {
            return failed;
        }
        let collapse = encode(
            digest::digest(&digest::SHA256, push.notice.seq.to_string().as_bytes()).as_ref(),
        );
        let reply = self
            .client
            .post(format!(
                "{}/3/device/{}",
                self.endpoint(push),
                push.device.token
            ))
            .header("authorization", format!("bearer {token}"))
            .header("apns-topic", self.config.topic.clone())
            .header("apns-push-type", "alert")
            .header("apns-priority", "10")
            .header("apns-expiration", (seconds() + 3600).to_string())
            .header("apns-collapse-id", collapse)
            .body(data)
            .send()
            .await;
        let Ok(reply) = reply else {
            return PushResult {
                state: PushState::Unknown,
                after: None,
            };
        };
        let status = reply.status();
        let retry = reply
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = reply.bytes().await.unwrap_or_default();
        classify(
            status,
            &body[..body.len().min(MAX_PAYLOAD)],
            retry.as_deref(),
            deadline,
        )
    }

    /// Apple's host for this installation, or the endpoint a test installed.
    fn endpoint(&self, push: &Push) -> String {
        if !self.config.endpoint.is_empty() {
            return self.config.endpoint.trim_end_matches('/').to_owned();
        }
        if push.device.environment == "sandbox" {
            return SANDBOX.to_owned();
        }
        PRODUCTION.to_owned()
    }
}

/// Retries only 429 and 5xx. 400 and 403 are terminal.
fn classify(
    status: reqwest::StatusCode,
    body: &[u8],
    retry: Option<&str>,
    deadline: Option<Instant>,
) -> PushResult {
    if status == reqwest::StatusCode::OK {
        return PushResult {
            state: PushState::Sent,
            after: None,
        };
    }
    let reason = serde_json::from_slice::<Failure>(body)
        .map(|failure| failure.reason)
        .unwrap_or_default();
    if status == reqwest::StatusCode::GONE
        || reason == "BadDeviceToken"
        || reason == "DeviceTokenNotForTopic"
    {
        return PushResult {
            state: PushState::Invalid,
            after: None,
        };
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return PushResult {
            state: PushState::Failed,
            after: retry_after(retry.unwrap_or_default(), deadline),
        };
    }
    PushResult {
        state: PushState::Rejected,
        after: None,
    }
}

#[derive(Deserialize)]
struct Failure {
    #[serde(default)]
    reason: String,
}

/// Parses Retry-After as seconds or an HTTP date, capped by the caller deadline.
fn retry_after(header: &str, deadline: Option<Instant>) -> Option<Duration> {
    let header = header.trim();
    if header.is_empty() {
        return None;
    }
    let mut delay = match header.parse::<u64>() {
        Ok(seconds) => Duration::from_secs(seconds),
        Err(_) => {
            let when = httpdate::parse_http_date(header).ok()?;
            when.duration_since(SystemTime::now()).unwrap_or_default()
        }
    };
    if let Some(deadline) = deadline {
        delay = delay.min(deadline.saturating_duration_since(Instant::now()));
    }
    Some(delay)
}

fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use http_body_util::{BodyExt, Full};
    use hyper::{Request, Response, body::Bytes};
    use hyper_util::rt::TokioIo;
    use polymux_store::{Notice, PushDevice};
    use ring::signature::{KeyPair, UnparsedPublicKey};
    use std::{
        convert::Infallible,
        path::Path,
        sync::atomic::{AtomicUsize, Ordering},
    };

    /// One canned reply the stub hands out in order.
    struct Reply {
        status: u16,
        body: &'static str,
        retry: Option<&'static str>,
    }
    struct Seen {
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    struct Stub {
        url: String,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    /// Serves `replies` in order on a loopback port and records each request.
    async fn stub(replies: &[(u16, &'static str, Option<&'static str>)]) -> Stub {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let replies: Vec<Reply> = replies
            .iter()
            .map(|(status, body, retry)| Reply {
                status: *status,
                body,
                retry: *retry,
            })
            .collect();
        let replies = Arc::new(Mutex::new(replies));
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let replies = replies.clone();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(
                        move |request: Request<hyper::body::Incoming>| {
                            let replies = replies.clone();
                            let recorded = recorded.clone();
                            async move {
                                let path = request.uri().path().to_owned();
                                let headers = request
                                    .headers()
                                    .iter()
                                    .map(|(name, value)| {
                                        (
                                            name.as_str().to_owned(),
                                            String::from_utf8_lossy(value.as_bytes()).into_owned(),
                                        )
                                    })
                                    .collect();
                                let body = request
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|body| body.to_bytes().to_vec())
                                    .unwrap_or_default();
                                recorded.lock().unwrap().push(Seen {
                                    path,
                                    headers,
                                    body,
                                });
                                let reply = {
                                    let mut replies = replies.lock().unwrap();
                                    if replies.is_empty() {
                                        Reply {
                                            status: 500,
                                            body: "",
                                            retry: None,
                                        }
                                    } else {
                                        replies.remove(0)
                                    }
                                };
                                let mut response = Response::builder().status(reply.status);
                                if let Some(retry) = reply.retry {
                                    response = response.header("retry-after", retry);
                                }
                                Ok::<_, Infallible>(
                                    response.body(Full::new(Bytes::from(reply.body))).unwrap(),
                                )
                            }
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(socket), service)
                        .await;
                });
            }
        });
        Stub {
            url: format!("http://{address}"),
            seen,
        }
    }

    /// A private directory for one test's key material.
    fn scratch(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pmx-push-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn pem(document: &[u8]) -> String {
        let encoded = STANDARD.encode(document);
        let mut text = String::from("-----BEGIN PRIVATE KEY-----\n");
        for line in encoded.as_bytes().chunks(64) {
            text.push_str(std::str::from_utf8(line).unwrap());
            text.push('\n');
        }
        text.push_str("-----END PRIVATE KEY-----\n");
        text
    }

    fn write_key(dir: &Path, document: &[u8]) -> PathBuf {
        let path = dir.join("fixture.p8");
        fs::write(&path, pem(document)).unwrap();
        crate::sys::set_mode(&path, 0o600).unwrap();
        path
    }

    fn fixture_key() -> Vec<u8> {
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .unwrap()
            .as_ref()
            .to_vec()
    }

    fn open_at(dir: &Path, endpoint: &str) -> Sender {
        open(Config {
            path: write_key(dir, &fixture_key()),
            key_id: "TESTKEY123".into(),
            team_id: "TESTTEAM12".into(),
            topic: TOPIC.into(),
            endpoint: endpoint.into(),
        })
        .unwrap()
    }

    fn item() -> Push {
        Push {
            notice: Notice {
                body: "Tests pass".into(),
                outcome: "done".into(),
                seq: 7,
                conversation_id: "chat".into(),
                message_id: "message".into(),
                agent_id: "agent".into(),
                title: "Agent".into(),
                created_at: "2026-01-02T03:04:05Z".into(),
            },
            device: PushDevice {
                id: "fixture-installation".into(),
                token: "ab".repeat(32),
                environment: "sandbox".into(),
                server: "http://server.test:7337".into(),
                enabled: true,
                muted: None,
            },
            pairing: "owner".into(),
        }
    }

    fn header<'a>(seen: &'a Seen, name: &str) -> Option<&'a str> {
        seen.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    #[tokio::test]
    async fn signs_bounded_private_alert() {
        let dir = scratch("alert");
        let stub = stub(&[(200, "", None)]).await;
        let sender = open_at(&dir, &stub.url);
        let item = item();
        assert_eq!(sender.send(&item, None).await.state, PushState::Sent);
        let seen = stub.seen.lock().unwrap();
        let seen = seen.first().expect("one attempt");
        assert_eq!(seen.path, format!("/3/device/{}", item.device.token));
        assert_eq!(header(seen, "apns-push-type"), Some("alert"));
        assert_eq!(header(seen, "apns-topic"), Some(TOPIC));
        assert_eq!(header(seen, "apns-priority"), Some("10"));
        let collapse = header(seen, "apns-collapse-id").expect("collapse id");
        assert!(collapse.len() <= 64);
        assert_eq!(
            collapse,
            encode(digest::digest(&digest::SHA256, b"7").as_ref())
        );
        let expiration = header(seen, "apns-expiration").unwrap();
        assert!((seconds() + 3599..=seconds() + 3601).contains(&expiration.parse().unwrap()));

        // The bearer token is a three-part JWT whose ES256 signature verifies.
        let token = header(seen, "authorization").expect("authorization");
        let token = token.strip_prefix("bearer ").expect("bearer prefix");
        let parts: Vec<_> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let signature = URL_SAFE_NO_PAD.decode(parts[2]).expect("base64 signature");
        assert_eq!(signature.len(), 64);
        UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            sender.key.public_key().as_ref(),
        )
        .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
        .expect("JWT signature");
        let claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).expect("base64 claims"))
                .unwrap();
        assert_eq!(claims["iss"], "TESTTEAM12");
        let head: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).expect("base64 header"))
                .unwrap();
        assert_eq!(
            (head["alg"].as_str(), head["kid"].as_str()),
            (Some("ES256"), Some("TESTKEY123"))
        );

        assert!(seen.body.len() <= 4096);
        let payload: serde_json::Value = serde_json::from_slice(&seen.body).expect("payload");
        assert_eq!(payload["server"], "http://server.test:7337");
        assert_eq!(payload["conversationID"], "chat");
        assert_eq!(payload["messageID"], "message");
        assert_eq!(payload["aps"]["alert"]["body"], "Tests pass");
        assert_eq!(payload["aps"]["thread-id"], "chat");
        drop(seen);

        // The provider token is reused rather than minted per delivery.
        let first = sender.token().unwrap();
        let second = sender.token().unwrap();
        assert_eq!(first, second);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn status_decides_retry() {
        let cases = [
            (
                400,
                r#"{"reason":"BadMessageId"}"#,
                Some("30"),
                PushState::Rejected,
                None,
            ),
            (
                403,
                r#"{"reason":"InvalidProviderToken"}"#,
                None,
                PushState::Rejected,
                None,
            ),
            (
                410,
                r#"{"reason":"Unregistered"}"#,
                None,
                PushState::Invalid,
                None,
            ),
            (
                400,
                r#"{"reason":"BadDeviceToken"}"#,
                None,
                PushState::Invalid,
                None,
            ),
            (
                400,
                r#"{"reason":"DeviceTokenNotForTopic"}"#,
                None,
                PushState::Invalid,
                None,
            ),
            (
                429,
                r#"{"reason":"TooManyRequests"}"#,
                Some("5"),
                PushState::Failed,
                Some(5),
            ),
            (
                500,
                r#"{"reason":"InternalServerError"}"#,
                Some("5"),
                PushState::Failed,
                Some(5),
            ),
            (
                503,
                r#"{"reason":"ServiceUnavailable"}"#,
                None,
                PushState::Failed,
                None,
            ),
        ];
        let dir = scratch("status");
        let replies: Vec<_> = cases.iter().map(|case| (case.0, case.1, case.2)).collect();
        let stub = stub(&replies).await;
        let sender = open_at(&dir, &stub.url);
        for (attempt, (status, body, _retry, want, after)) in cases.into_iter().enumerate() {
            let result = sender.send(&item(), None).await;
            assert_eq!(result.state, want, "status {status} body {body}");
            match after {
                Some(wanted) => {
                    let delay = result.after.expect("retry delay");
                    assert!(
                        delay.as_secs().abs_diff(wanted) <= 1,
                        "status {status}: retry {delay:?}"
                    );
                }
                None => assert!(result.after.is_none(), "status {status}: no retry"),
            }
            assert_eq!(stub.seen.lock().unwrap().len(), attempt + 1);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn retry_after_capped_by_deadline() {
        assert_eq!(retry_after("", None), None);
        assert_eq!(retry_after("5", None), Some(Duration::from_secs(5)));
        let when = SystemTime::now() + Duration::from_secs(8);
        let delay = retry_after(&httpdate::fmt_http_date(when), None).expect("http date");
        assert!((6..=8).contains(&delay.as_secs()), "http date {delay:?}");
        assert_eq!(retry_after("not a date", None), None);

        let capped =
            retry_after("30", Some(Instant::now() + Duration::from_secs(2))).expect("capped delay");
        assert!(capped <= Duration::from_secs(2), "{capped:?}");
        assert!(capped > Duration::from_secs(1), "{capped:?}");
        assert_eq!(
            retry_after("5", Some(Instant::now() - Duration::from_secs(1))),
            Some(Duration::ZERO)
        );

        let stub = stub(&[(429, r#"{"reason":"TooManyRequests"}"#, Some("30"))]).await;
        let dir = scratch("cap");
        let sender = open_at(&dir, &stub.url);
        let deadline = Some(Instant::now() + Duration::from_secs(2));
        let result = sender.send(&item(), deadline).await;
        assert_eq!(result.state, PushState::Failed);
        assert!(result.after.expect("retry delay") <= Duration::from_secs(2));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn endpoint_follows_environment() {
        let dir = scratch("env");
        let sender = open_at(&dir, "");
        let mut item = item();
        assert_eq!(sender.endpoint(&item), SANDBOX);
        item.device.environment = "production".into();
        assert_eq!(sender.endpoint(&item), PRODUCTION);
        let sender = open_at(&dir, "http://127.0.0.1:9/");
        assert_eq!(sender.endpoint(&item), "http://127.0.0.1:9");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_rejects_bad_configuration() {
        let dir = scratch("open");
        let path = write_key(&dir, &fixture_key());
        let config = |path: PathBuf| Config {
            path,
            key_id: "TESTKEY123".into(),
            team_id: "TESTTEAM12".into(),
            topic: TOPIC.into(),
            endpoint: String::new(),
        };
        assert!(open(config(path.clone())).is_ok());

        for broken in [
            Config {
                key_id: "short".into(),
                ..config(path.clone())
            },
            Config {
                team_id: "short".into(),
                ..config(path.clone())
            },
            Config {
                topic: String::new(),
                ..config(path.clone())
            },
            Config {
                topic: "com.example\r\n".into(),
                ..config(path.clone())
            },
            config(PathBuf::new()),
        ] {
            assert_eq!(
                open(broken).err().as_deref(),
                Some("incomplete APNs configuration")
            );
        }
        assert_eq!(
            open(config(dir.join("absent.p8"))).err().as_deref(),
            Some("APNs key file unavailable")
        );

        // Windows has no group or other bits to widen.
        #[cfg(unix)]
        {
            crate::sys::set_mode(&path, 0o644).unwrap();
            assert_eq!(
                open(config(path.clone())).err().as_deref(),
                Some("APNs key requires an owner-only regular file")
            );
            crate::sys::set_mode(&path, 0o600).unwrap();
        }

        fs::write(&path, "not a key\n").unwrap();
        assert_eq!(
            open(config(path.clone())).err().as_deref(),
            Some("invalid APNs signing key")
        );

        // A readable P-384 key is rejected for its curve, not its encoding.
        let p384 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, &SystemRandom::new())
                .unwrap();
        fs::write(&path, pem(p384.as_ref())).unwrap();
        assert_eq!(
            open(config(path.clone())).err().as_deref(),
            Some("APNs requires an ES256 key")
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Apple only answers HTTP/2, so the client must offer `h2` over TLS. This
    /// asserts the negotiation a real gateway would make, using the same builder
    /// the sender uses; only certificate verification is relaxed here.
    #[tokio::test]
    async fn client_offers_http2() {
        use rcgen::{CertificateParams, KeyPair as RcgenKey};
        use tokio::io::AsyncReadExt;

        let key = RcgenKey::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let params = CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
        let certificate = params.self_signed(&key).unwrap();
        let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::from(
            tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()),
        );
        let mut config =
            tokio_rustls::rustls::ServerConfig::builder_with_provider(crate::tls::provider())
                .with_protocol_versions(&[&tokio_rustls::rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![certificate.der().clone()], key)
                .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let chosen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&chosen);
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(socket).await.unwrap();
            let protocol = stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
            *recorded.lock().unwrap() = protocol.unwrap_or_default();
            // The client then speaks HTTP/2; nothing needs to read it.
            let mut discard = [0u8; 1024];
            let _ = stream.read(&mut discard).await;
        });

        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        let _ = client
            .post(format!(
                "https://127.0.0.1:{}/3/device/token",
                address.port()
            ))
            .body("x")
            .send()
            .await;
        for _ in 0..50 {
            if !chosen.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(chosen.lock().unwrap().as_slice(), b"h2");
    }
}
