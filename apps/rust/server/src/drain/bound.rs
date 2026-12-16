use super::{REQUEST_TIMEOUT, Result};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, StatusCode, Uri, body::Bytes, client::conn::http1, header};
use hyper_util::rt::TokioIo;
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;
use std::net::SocketAddr;
use tokio::{net::TcpStream, process::Command, task::JoinSet, time::timeout};
use zeroize::Zeroizing;

pub(crate) struct BoundConnection {
    peer: SocketAddr,
    local: SocketAddr,
    pid: u32,
    bearer: header::HeaderValue,
    sender: http1::SendRequest<Full<Bytes>>,
    _task: JoinSet<std::result::Result<(), hyper::Error>>,
}

impl BoundConnection {
    pub(crate) async fn connect(peer: SocketAddr, pid: u32, token: &str) -> Result<Self> {
        if !peer.ip().is_loopback() || peer.port() == 0 {
            return Err("fixture HTTP requires a literal loopback address and port".into());
        }
        if pid == 0 || pid > libc::pid_t::MAX as u32 {
            return Err("fixture HTTP requires a valid launchd PID".into());
        }
        if token.is_empty() {
            return Err("invalid fixture owner token".into());
        }

        timeout(REQUEST_TIMEOUT, async {
            let stream = TcpStream::connect(peer).await?;
            let local = stream.local_addr()?;
            if stream.peer_addr()? != peer || !local.ip().is_loopback() {
                return Err("fixture HTTP socket does not match the loopback address".into());
            }
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
            let mut task = JoinSet::new();
            task.spawn(connection);

            prove(&mut sender, peer, token).await?;
            confirm_owner(peer, local, pid).await?;

            let bearer = Zeroizing::new(format!("Bearer {token}"));
            let mut bearer = header::HeaderValue::from_str(&bearer)
                .map_err(|_| "invalid fixture owner token")?;
            bearer.set_sensitive(true);
            Ok(Self {
                peer,
                local,
                pid,
                bearer,
                sender,
                _task: task,
            })
        })
        .await?
    }

    pub(crate) async fn request(
        &mut self,
        method: Method,
        path: &str,
        body: Bytes,
    ) -> Result<(StatusCode, Bytes)> {
        let uri: Uri = path.parse()?;
        if uri.scheme().is_some() || uri.authority().is_some() || !uri.path().starts_with('/') {
            return Err("fixture HTTP requires an origin-form request path".into());
        }
        timeout(REQUEST_TIMEOUT, async {
            // A caller may hold the connection between requests. Recheck before sending.
            confirm_owner(self.peer, self.local, self.pid).await?;
            let request = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, self.peer.to_string())
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, self.bearer.clone())
                .body(Full::new(body))?;
            exchange(&mut self.sender, request).await
        })
        .await?
    }
}

async fn prove(
    sender: &mut http1::SendRequest<Full<Bytes>>,
    peer: SocketAddr,
    token: &str,
) -> Result<()> {
    #[derive(Deserialize)]
    struct Proof {
        proof: String,
    }

    let mut random = [0u8; 16];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| "could not generate local proof nonce")?;
    let nonce: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let request = Request::post("/local/proof")
        .header(header::HOST, peer.to_string())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(format!(r#"{{"nonce":"{nonce}"}}"#))))?;
    let (status, body) = exchange(sender, request).await?;
    if status != StatusCode::OK {
        return Err("fixture HTTP local proof failed".into());
    }
    let proof: Proof = serde_json::from_slice(&body).map_err(|_| "invalid fixture HTTP proof")?;
    let mut tag = [0; 32];
    if !proof.proof.is_ascii() || proof.proof.len() != tag.len() * 2 {
        return Err("invalid fixture HTTP proof".into());
    }
    for (index, byte) in tag.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&proof.proof[index * 2..index * 2 + 2], 16)
            .map_err(|_| "invalid fixture HTTP proof")?;
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes());
    let message = format!("polymux-local-proof:{}:{nonce}", peer.port());
    hmac::verify(&key, message.as_bytes(), &tag).map_err(|_| "invalid fixture HTTP proof".into())
}

async fn exchange(
    sender: &mut http1::SendRequest<Full<Bytes>>,
    request: Request<Full<Bytes>>,
) -> Result<(StatusCode, Bytes)> {
    let response = sender.send_request(request).await?;
    let status = response.status();
    let body = Limited::new(response.into_body(), 4096)
        .collect()
        .await?
        .to_bytes();
    Ok((status, body))
}

async fn confirm_owner(peer: SocketAddr, local: SocketAddr, pid: u32) -> Result<()> {
    let pid = pid.to_string();
    let output = Command::new("/usr/sbin/lsof")
        .args([
            "-nP",
            "-a",
            "-p",
            &pid,
            "-iTCP",
            "-sTCP:ESTABLISHED",
            "-Fpn",
        ])
        .kill_on_drop(true)
        .output()
        .await?;
    let process = format!("p{pid}");
    let accepted = format!("n{peer}->{local}");
    let mut expected = false;
    if output.status.success() {
        for line in output.stdout.split(|byte| *byte == b'\n') {
            if line.starts_with(b"p") {
                expected = line == process.as_bytes();
            } else if expected && line == accepted.as_bytes() {
                return Ok(());
            }
        }
    }
    Err("fixture HTTP accepted socket does not belong to the expected launchd PID".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::{Response, body::Incoming, server::conn::http1::Builder, service::service_fn};
    use std::{convert::Infallible, sync::Mutex};
    use tokio::net::TcpListener;

    const TOKEN: &str = "disposable-fixture-owner";

    #[tokio::test]
    async fn valid_proof_and_pid_keep_authentication_on_the_accepted_socket() {
        exercise(std::process::id(), TOKEN, None).await;
    }

    #[tokio::test]
    async fn valid_proof_with_wrong_pid_never_sends_authorization() {
        exercise(1, TOKEN, Some("expected launchd PID")).await;
    }

    #[tokio::test]
    async fn correct_pid_with_wrong_proof_never_sends_authorization() {
        exercise(
            std::process::id(),
            "different-fixture-key",
            Some("invalid fixture HTTP proof"),
        )
        .await;
    }

    async fn exercise(pid: u32, proof_key: &str, failure: Option<&str>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        let calls = Mutex::new(Vec::new());
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            drop(listener);
            Builder::new()
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(|request: Request<Incoming>| {
                        let calls = &calls;
                        async move {
                            let body = match request.uri().path() {
                                "/local/proof" => {
                                    assert_eq!(request.method(), Method::POST);
                                    assert!(!request.headers().contains_key(header::AUTHORIZATION));
                                    calls.lock().unwrap().push("proof");
                                    let bytes =
                                        request.into_body().collect().await.unwrap().to_bytes();
                                    let input: serde_json::Value =
                                        serde_json::from_slice(&bytes).unwrap();
                                    let nonce = input["nonce"].as_str().unwrap();
                                    let key =
                                        hmac::Key::new(hmac::HMAC_SHA256, proof_key.as_bytes());
                                    let message =
                                        format!("polymux-local-proof:{}:{nonce}", peer.port());
                                    let signed = hmac::sign(&key, message.as_bytes());
                                    let proof: String = signed
                                        .as_ref()
                                        .iter()
                                        .map(|byte| format!("{byte:02x}"))
                                        .collect();
                                    format!(r#"{{"proof":"{proof}"}}"#)
                                }
                                "/health" => {
                                    assert!(failure.is_none(), "unexpected authenticated request");
                                    assert!(
                                        request
                                            .headers()
                                            .get(header::AUTHORIZATION)
                                            .is_some_and(|value| value.as_bytes()
                                                == [b"Bearer ", TOKEN.as_bytes()].concat())
                                    );
                                    calls.lock().unwrap().push("health");
                                    r#"{"status":"ok"}"#.into()
                                }
                                _ => panic!("unexpected fixture path"),
                            };
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(body))))
                        }
                    }),
                )
                .await
                .unwrap();
        };
        let client = async {
            match (BoundConnection::connect(peer, pid, TOKEN).await, failure) {
                (Err(err), Some(expected)) => assert!(err.to_string().contains(expected), "{err}"),
                (Ok(mut connection), None) => {
                    for _ in 0..2 {
                        let (status, body) = connection
                            .request(Method::GET, "/health", Bytes::new())
                            .await
                            .unwrap();
                        assert_eq!(status, StatusCode::OK);
                        assert_eq!(body, r#"{"status":"ok"}"#);
                    }
                }
                (Err(err), None) => panic!("could not bind fixture HTTP: {err}"),
                (Ok(_), Some(_)) => panic!("unexpectedly bound fixture HTTP"),
            }
        };
        timeout(REQUEST_TIMEOUT * 2, async { tokio::join!(server, client) })
            .await
            .unwrap();
        let expected: &[_] = if failure.is_some() {
            &["proof"]
        } else {
            &["proof", "health", "health"]
        };
        assert_eq!(calls.into_inner().unwrap(), expected);
    }
}
