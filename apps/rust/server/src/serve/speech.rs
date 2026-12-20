//! Live speech WebSocket relay (`GET /speech/live`), matching Go's `speech.go`.

use crate::{Body, fail, full};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use hyper::{HeaderMap, Request, Response, StatusCode, body::Incoming, header};
use hyper_util::rt::TokioIo;
use polymux_providers::Keychain;
use polymux_settings::Settings as Snapshot;
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{Map, Value, json};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, pki_types::ServerName},
};

const GEMINI_HOST: &str = "generativelanguage.googleapis.com";
const OPENAI_HOST: &str = "api.openai.com";
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const CLIENT_LIMIT: usize = 1 << 20;
const UPSTREAM_LIMIT: usize = 8 << 20;
const HANDSHAKE_WAIT: Duration = Duration::from_secs(20);
const IO_WAIT: Duration = Duration::from_secs(20);
const SESSION_LIMIT: Duration = Duration::from_secs(30 * 60);

pub(super) async fn handle(
    request: Request<Incoming>,
    settings: &polymux_settings::Store,
    key_dir: &Path,
    stop: watch::Receiver<bool>,
) -> Response<Body> {
    let headers = request.headers();
    if headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site") {
        return fail(
            StatusCode::FORBIDDEN,
            "native_only",
            "Use the Polymux app to manage settings and speech.",
        );
    }
    let snapshot = settings.snapshot();
    let key = speech_key(
        settings,
        &Keychain::new(key_dir.to_path_buf()),
        &snapshot.live_provider,
    );
    if key.is_empty() {
        return fail(
            StatusCode::CONFLICT,
            "missing_key",
            "Add an API key for this voice provider in Providers.",
        );
    }
    let Some(ws_key) = websocket_key(headers) else {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Open a speech WebSocket.",
        );
    };
    let model = snapshot
        .live_model
        .strip_prefix("models/")
        .unwrap_or(&snapshot.live_model)
        .to_owned();
    let Ok(upstream) = dial_speech(&snapshot.live_provider, &model, &key).await else {
        return fail(
            StatusCode::BAD_GATEWAY,
            "speech",
            "Speech provider unavailable.",
        );
    };
    let accept = accept_key(&ws_key);
    let upgrade = hyper::upgrade::on(request);
    tokio::spawn(async move {
        if let Ok(upgraded) = upgrade.await {
            relay_session(TokioIo::new(upgraded), upstream, snapshot, stop).await;
        }
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "Upgrade")
        .header("Sec-WebSocket-Accept", accept)
        .body(full(""))
        .unwrap()
}

fn websocket_key(headers: &HeaderMap) -> Option<String> {
    let upgrade = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let connection = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        });
    let version = headers
        .get("sec-websocket-version")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "13");
    let key = headers
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())?;
    (upgrade && connection && version).then(|| key.to_owned())
}

fn accept_key(client_key: &str) -> String {
    let mut ctx = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(client_key.as_bytes());
    ctx.update(WS_GUID.as_bytes());
    BASE64.encode(ctx.finish().as_ref())
}

fn speech_key(settings: &polymux_settings::Store, keys: &Keychain, provider: &str) -> String {
    for setting in settings.providers() {
        if setting.kind != provider {
            continue;
        }
        for connection in polymux_providers::active(&setting).into_iter().flatten() {
            if let Ok(found) = keys.get_scoped(&connection.id)
                && !found.is_empty()
            {
                return String::from_utf8_lossy(&found).into_owned();
            }
        }
    }
    String::new()
}

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

async fn dial_speech(provider: &str, model: &str, key: &str) -> Result<Box<dyn AsyncStream>, ()> {
    let (host, path, auth) = if provider == "openai" {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("model", model)
            .finish();
        (
            OPENAI_HOST,
            format!("/v1/realtime?{query}"),
            Some(format!("Bearer {key}")),
        )
    } else {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("key", key)
            .finish();
        (
            GEMINI_HOST,
            format!(
                "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?{query}"
            ),
            None,
        )
    };
    let roots = load_system_roots().ok_or(())?;
    let tls_cfg = ClientConfig::builder_with_provider(crate::tls::provider())
        .with_safe_default_protocol_versions()
        .map_err(|_| ())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let server_name = ServerName::try_from(host.to_owned()).map_err(|_| ())?;
    let tcp = tokio::time::timeout(HANDSHAKE_WAIT, TcpStream::connect((host, 443)))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    let mut tls = tokio::time::timeout(HANDSHAKE_WAIT, connector.connect(server_name, tcp))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    ws_client_handshake(&mut tls, host, &path, auth.as_deref()).await?;
    Ok(Box::new(tls))
}

async fn ws_client_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    host: &str,
    path: &str,
    auth: Option<&str>,
) -> Result<(), ()> {
    let mut nonce = [0u8; 16];
    SystemRandom::new().fill(&mut nonce).map_err(|_| ())?;
    let key = BASE64.encode(nonce);
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
    );
    if let Some(auth) = auth {
        req.push_str(&format!("Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");
    tokio::time::timeout(HANDSHAKE_WAIT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    let mut buf = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= 16_384 {
            return Err(());
        }
        let n = tokio::time::timeout(HANDSHAKE_WAIT, stream.read(&mut byte))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf);
    let mut lines = head.lines();
    let status = lines.next().ok_or(())?;
    if !status.starts_with("HTTP/1.1 101") {
        return Err(());
    }
    let expected = accept_key(&key);
    let accepted = lines.any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("sec-websocket-accept") && v.trim() == expected
        })
    });
    accepted.then_some(()).ok_or(())
}

fn load_system_roots() -> Option<RootCertStore> {
    let mut store = RootCertStore::empty();
    for path in [
        "/etc/ssl/cert.pem",
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
    ] {
        let Ok(raw) = std::fs::read(path) else {
            continue;
        };
        let mut slice = raw.as_slice();
        let certs: Vec<_> = rustls_pemfile::certs(&mut slice)
            .filter_map(Result::ok)
            .collect();
        if !certs.is_empty() {
            let (added, _) = store.add_parsable_certificates(certs);
            if added > 0 {
                return Some(store);
            }
        }
    }
    None
}

async fn relay_session<C, U>(
    mut client: C,
    mut upstream: U,
    snapshot: Snapshot,
    mut stop: watch::Receiver<bool>,
) where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    let Ok(Ok((opcode, data))) =
        tokio::time::timeout(IO_WAIT, read_message(&mut client, CLIENT_LIMIT, true)).await
    else {
        return;
    };
    if opcode != 1 && opcode != 2 {
        return;
    }
    let Ok(mut message) = serde_json::from_slice::<Map<String, Value>>(&data) else {
        return;
    };
    if !configure_speech(&mut message, &snapshot) {
        return;
    }
    let Ok(encoded) = serde_json::to_vec(&message) else {
        return;
    };
    if tokio::time::timeout(IO_WAIT, write_frame(&mut upstream, 1, &encoded, true))
        .await
        .is_err_and(|_| true)
    {
        return;
    }
    let (mut c_read, mut c_write) = tokio::io::split(client);
    let (mut u_read, mut u_write) = tokio::io::split(upstream);
    let deadline = tokio::time::Instant::now() + SESSION_LIMIT;
    let c2u = async {
        loop {
            match read_message(&mut c_read, CLIENT_LIMIT, true).await {
                Ok((8, payload)) => return close_reason(&payload),
                Ok((9, payload)) => {
                    let _ =
                        tokio::time::timeout(IO_WAIT, write_frame(&mut u_write, 9, &payload, true))
                            .await;
                }
                Ok((10, payload)) => {
                    let _ = tokio::time::timeout(
                        IO_WAIT,
                        write_frame(&mut u_write, 10, &payload, true),
                    )
                    .await;
                }
                Ok((op, payload)) => {
                    if tokio::time::timeout(IO_WAIT, write_frame(&mut u_write, op, &payload, true))
                        .await
                        .is_err()
                    {
                        return String::new();
                    }
                }
                Err(reason) => return reason,
            }
        }
    };
    let u2c = async {
        loop {
            match read_message(&mut u_read, UPSTREAM_LIMIT, false).await {
                Ok((8, payload)) => return close_reason(&payload),
                Ok((9, payload)) => {
                    let _ = tokio::time::timeout(
                        IO_WAIT,
                        write_frame(&mut c_write, 9, &payload, false),
                    )
                    .await;
                }
                Ok((10, payload)) => {
                    let _ = tokio::time::timeout(
                        IO_WAIT,
                        write_frame(&mut c_write, 10, &payload, false),
                    )
                    .await;
                }
                Ok((op, payload)) => {
                    if tokio::time::timeout(IO_WAIT, write_frame(&mut c_write, op, &payload, false))
                        .await
                        .is_err()
                    {
                        return String::new();
                    }
                }
                Err(reason) => return reason,
            }
        }
    };
    let reason = tokio::select! {
        r = c2u => r,
        r = u2c => r,
        _ = tokio::time::sleep_until(deadline) => String::new(),
        _ = stop.wait_for(|s| *s) => String::new(),
    };
    let text = if depleted(&reason) {
        "Provider credits depleted."
    } else {
        "Speech provider disconnected."
    };
    let mut close_body = Vec::with_capacity(2 + text.len());
    close_body.extend_from_slice(&1001u16.to_be_bytes());
    close_body.extend_from_slice(text.as_bytes());
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        write_frame(&mut c_write, 8, &close_body, false),
    )
    .await;
}

fn close_reason(payload: &[u8]) -> String {
    if payload.len() >= 2 {
        String::from_utf8_lossy(&payload[2..]).into_owned()
    } else {
        String::new()
    }
}

async fn read_message<R: AsyncRead + Unpin>(
    reader: &mut R,
    limit: usize,
    expect_masked: bool,
) -> Result<(u8, Vec<u8>), String> {
    let mut message = Vec::new();
    let mut first_op = 0u8;
    loop {
        let mut hdr = [0u8; 2];
        reader
            .read_exact(&mut hdr)
            .await
            .map_err(|_| String::new())?;
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        if expect_masked && !masked {
            return Err(String::new());
        }
        let len7 = (hdr[1] & 0x7f) as usize;
        let len = if len7 == 126 {
            let mut ext = [0u8; 2];
            reader
                .read_exact(&mut ext)
                .await
                .map_err(|_| String::new())?;
            u16::from_be_bytes(ext) as usize
        } else if len7 == 127 {
            let mut ext = [0u8; 8];
            reader
                .read_exact(&mut ext)
                .await
                .map_err(|_| String::new())?;
            usize::try_from(u64::from_be_bytes(ext)).map_err(|_| String::new())?
        } else {
            len7
        };
        if message.len().saturating_add(len) > limit {
            return Err(String::new());
        }
        let mask = if masked {
            let mut m = [0u8; 4];
            reader.read_exact(&mut m).await.map_err(|_| String::new())?;
            Some(m)
        } else {
            None
        };
        let mut chunk = vec![0u8; len];
        if len > 0 {
            reader
                .read_exact(&mut chunk)
                .await
                .map_err(|_| String::new())?;
            if let Some(m) = mask {
                for (i, b) in chunk.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
        }
        // Control frames (close=8, ping=9, pong=10) are returned immediately.
        if opcode >= 8 {
            return Ok((opcode, chunk));
        }
        if opcode != 0 {
            first_op = opcode;
        }
        message.extend_from_slice(&chunk);
        if fin {
            return Ok((first_op, message));
        }
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
    mask: bool,
) -> std::io::Result<()> {
    let mut header = Vec::with_capacity(14);
    header.push(0x80 | (opcode & 0x0f));
    let mask_bit = if mask { 0x80 } else { 0 };
    if payload.len() < 126 {
        header.push(mask_bit | (payload.len() as u8));
    } else if payload.len() <= u16::MAX as usize {
        header.push(mask_bit | 126);
        header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        header.push(mask_bit | 127);
        header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    if mask {
        let mut m = [0u8; 4];
        let _ = SystemRandom::new().fill(&mut m);
        header.extend_from_slice(&m);
        writer.write_all(&header).await?;
        let mut masked = payload.to_vec();
        for (i, b) in masked.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
        writer.write_all(&masked).await?;
    } else {
        writer.write_all(&header).await?;
        writer.write_all(payload).await?;
    }
    writer.flush().await
}

fn depleted(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("credits") && lower.contains("depleted")
}

// configure_speech mirrors Go's configureSpeech: server model and voice settings win.
fn configure_speech(message: &mut Map<String, Value>, snapshot: &Snapshot) -> bool {
    if snapshot.live_provider == "openai" {
        if message.get("type").and_then(Value::as_str) != Some("session.update") {
            return false;
        }
        let Some(session) = message.get_mut("session").and_then(Value::as_object_mut) else {
            return false;
        };
        if !session.get("audio").is_some_and(Value::is_object) {
            session.insert("audio".into(), json!({}));
        }
        let audio = session.get_mut("audio").unwrap().as_object_mut().unwrap();
        if !audio.get("output").is_some_and(Value::is_object) {
            audio.insert("output".into(), json!({}));
        }
        let output = audio.get_mut("output").unwrap().as_object_mut().unwrap();
        output.insert("voice".into(), json!(snapshot.live_voice));
        return true;
    }
    let Some(setup) = message.get_mut("setup").and_then(Value::as_object_mut) else {
        return false;
    };
    let model = snapshot
        .live_model
        .strip_prefix("models/")
        .unwrap_or(&snapshot.live_model);
    setup.insert("model".into(), json!(format!("models/{model}")));
    if !setup.get("generationConfig").is_some_and(Value::is_object) {
        setup.insert("generationConfig".into(), json!({}));
    }
    let generation = setup
        .get_mut("generationConfig")
        .unwrap()
        .as_object_mut()
        .unwrap();
    generation.insert(
        "speechConfig".into(),
        json!({"voiceConfig": {"prebuiltVoiceConfig": {"voiceName": snapshot.live_voice}}}),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configure_speech_enforces_server_voice_and_model() {
        let mut snap = Snapshot::default();
        snap.live_provider = "openai".into();
        snap.live_voice = "marin".into();
        let mut msg: Map<String, Value> =
            serde_json::from_str(r#"{"type":"session.update","session":{}}"#).unwrap();
        assert!(configure_speech(&mut msg, &snap));
        assert_eq!(msg["session"]["audio"]["output"]["voice"], "marin");

        snap.live_provider = "gemini".into();
        snap.live_model = "gemini-live".into();
        snap.live_voice = "Aoede".into();
        let mut gem: Map<String, Value> = serde_json::from_str(r#"{"setup":{}}"#).unwrap();
        assert!(configure_speech(&mut gem, &snap));
        assert_eq!(gem["setup"]["model"], "models/gemini-live");
        assert_eq!(
            gem["setup"]["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]
                ["voiceName"],
            "Aoede"
        );
        assert!(depleted("Your credits are depleted."));
        assert!(!depleted("normal close"));
    }

    #[tokio::test]
    async fn relay_rewrites_opening_and_forwards_frames() {
        let (mut client_end, server_client) = tokio::io::duplex(4096);
        let (server_upstream, mut upstream_end) = tokio::io::duplex(4096);
        let mut snap = Snapshot::default();
        snap.live_provider = "openai".into();
        snap.live_voice = "alloy".into();
        let (_tx, rx) = watch::channel(false);
        let task = tokio::spawn(relay_session(server_client, server_upstream, snap, rx));

        write_frame(
            &mut client_end,
            1,
            br#"{"type":"session.update","session":{}}"#,
            true,
        )
        .await
        .unwrap();
        let (op, opening) = read_message(&mut upstream_end, UPSTREAM_LIMIT, true)
            .await
            .unwrap();
        assert_eq!(op, 1);
        let doc: Value = serde_json::from_slice(&opening).unwrap();
        assert_eq!(doc["session"]["audio"]["output"]["voice"], "alloy");

        write_frame(&mut upstream_end, 1, b"hello-from-upstream", false)
            .await
            .unwrap();
        let (op, echoed) = read_message(&mut client_end, CLIENT_LIMIT, false)
            .await
            .unwrap();
        assert_eq!(op, 1);
        assert_eq!(echoed, b"hello-from-upstream");

        let mut close_payload = 1000u16.to_be_bytes().to_vec();
        close_payload.extend_from_slice(b"credits depleted");
        write_frame(&mut upstream_end, 8, &close_payload, false)
            .await
            .unwrap();
        let (op, close_back) = read_message(&mut client_end, CLIENT_LIMIT, false)
            .await
            .unwrap();
        assert_eq!(op, 8);
        assert_eq!(close_reason(&close_back), "Provider credits depleted.");
        let _ = task.await;
    }
}
