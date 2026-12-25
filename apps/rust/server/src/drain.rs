use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, StatusCode, Uri, body::Bytes, client::conn::http1, header};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::{
    env,
    error::Error,
    ffi::OsString,
    fs::OpenOptions,
    io::Read,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    net::TcpStream,
    task::JoinSet,
    time::{sleep, timeout},
};
use zeroize::Zeroizing;

#[cfg(target_os = "macos")]
pub(crate) mod bound;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const USAGE: &str = "usage: polymux drain [--url URL] [--token-file PATH] (--status [--build BUILD] [--ready] | --id ID [--cancel])";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Options {
    url: String,
    token_file: PathBuf,
    id: String,
    build: Option<String>,
    status: bool,
    ready: Option<bool>,
    cancel: bool,
}

impl Options {
    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Option<Self>> {
        let mut options = Self::default();
        while let Some(arg) = args.next() {
            let arg = arg.to_str().ok_or(USAGE)?;
            if matches!(arg, "-h" | "--help" | "-help") {
                println!("{USAGE}");
                return Ok(None);
            }
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(f, v)| (f, Some(v)));
            let flag = flag
                .strip_prefix("--")
                .or_else(|| flag.strip_prefix('-'))
                .ok_or(USAGE)?;
            let text = |value: OsString| value.into_string().map_err(|_| USAGE);
            match flag {
                "url" | "id" | "build" | "token-file" => {
                    let value = inline
                        .map(OsString::from)
                        .or_else(|| args.next())
                        .ok_or(USAGE)?;
                    match flag {
                        "url" => options.url = text(value)?,
                        "id" => options.id = text(value)?,
                        "build" => options.build = Some(text(value)?),
                        _ => options.token_file = value.into(),
                    }
                }
                "status" | "ready" | "cancel" => {
                    let enabled = match inline {
                        None | Some("true" | "1") => true,
                        Some("false" | "0") => false,
                        _ => return Err(USAGE.into()),
                    };
                    match flag {
                        "status" => options.status = enabled,
                        "ready" => options.ready = Some(enabled),
                        _ => options.cancel = enabled,
                    }
                }
                _ => return Err(USAGE.into()),
            }
        }
        if options.cancel && (options.build.is_some() || options.ready.is_some()) {
            return Err("--cancel cannot be used with --build or --ready".into());
        }
        if options.status && options.cancel
            || !options.status && !(16..=128).contains(&options.id.len())
        {
            return Err(USAGE.into());
        }
        Ok(Some(options))
    }

    fn check(&self, status: &Status) -> Result<()> {
        if self.cancel && status.state != State::Running {
            return Err("server did not resume admission".into());
        }
        if self
            .build
            .as_ref()
            .is_some_and(|build| !build.is_empty() && *build != status.build)
        {
            return Err("server build differs from the candidate".into());
        }
        if self.ready == Some(true)
            && (status.state != State::Ready || status.active != 0 || status.blocked != 0)
        {
            return Err("candidate admission is not sealed".into());
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct Status {
    #[serde(rename = "buildSHA")]
    build: String,
    instance: String,
    state: State,
    active: u64,
    blocked: u64,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum State {
    Running,
    Draining,
    Ready,
}

struct Client {
    address: SocketAddr,
    token: header::HeaderValue,
}

struct Connection<'a> {
    client: &'a Client,
    sender: http1::SendRequest<Full<Bytes>>,
    _task: JoinSet<std::result::Result<(), hyper::Error>>,
}

impl Client {
    fn open(url: &str, file: &Path) -> Result<Self> {
        let address = address(url)?;
        let fallback;
        let file = if file.as_os_str().is_empty() {
            fallback = match env::var_os("POLYMUX_TOKEN_FILE").filter(|value| !value.is_empty()) {
                Some(file) => PathBuf::from(file),
                #[cfg(unix)]
                None => env::home_dir()
                    .ok_or("cannot locate owner token; pass --token-file")?
                    .join(".polymux/data/devices/local-token"),
                #[cfg(windows)]
                None => crate::sys::polymux_dir()
                    .map_err(|_| "cannot locate owner token; pass --token-file")?
                    .join("data")
                    .join("devices")
                    .join("local-token"),
            };
            fallback.as_path()
        } else {
            file
        };
        let mut token = Zeroizing::new(String::new());
        let file = crate::sys::open(OpenOptions::new().read(true), file, crate::sys::O_NONBLOCK)?;
        if !file.metadata()?.is_file() {
            return Err("owner token must be a regular file".into());
        }
        file.take(4097).read_to_string(&mut token)?;
        let value = token.trim();
        if token.len() > 4096 || value.is_empty() {
            return Err("invalid owner token".into());
        }
        let bearer = Zeroizing::new(format!("Bearer {value}"));
        let mut token =
            header::HeaderValue::from_str(&bearer).map_err(|_| "invalid owner token")?;
        token.set_sensitive(true);
        Ok(Self { address, token })
    }

    async fn connect(&self) -> Result<Connection<'_>> {
        timeout(REQUEST_TIMEOUT, async {
            let stream = TcpStream::connect(self.address).await?;
            let (sender, conn) = http1::handshake(TokioIo::new(stream)).await?;
            let mut task = JoinSet::new();
            task.spawn(conn);
            Ok(Connection {
                client: self,
                sender,
                _task: task,
            })
        })
        .await?
    }
}

impl Connection<'_> {
    async fn request(&mut self, action: &str, id: &str) -> Result<Status> {
        timeout(REQUEST_TIMEOUT, async {
            let body = if action.is_empty() {
                Bytes::new()
            } else {
                serde_json::to_vec(&serde_json::json!({"id": id, "action": action}))?.into()
            };
            let request = Request::builder()
                .method(if action.is_empty() {
                    Method::GET
                } else {
                    Method::POST
                })
                .uri("/maintenance")
                .header(header::HOST, self.client.address.to_string())
                .header(header::AUTHORIZATION, self.client.token.clone())
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(body))?;
            let reply = self.sender.send_request(request).await?;
            if reply.status() != StatusCode::OK {
                return Err(format!(
                    "maintenance API returned HTTP {}; refusing an unsafe restart",
                    reply.status().as_u16()
                )
                .into());
            }
            let body = Limited::new(reply.into_body(), 4096)
                .collect()
                .await?
                .to_bytes();
            let status: Status = serde_json::from_slice(&body)?;
            if status.instance.is_empty() {
                return Err("invalid maintenance instance; refusing an unsafe restart".into());
            }
            Ok(status)
        })
        .await?
    }
}

fn address(url: &str) -> Result<SocketAddr> {
    let url = if url.is_empty() {
        "http://127.0.0.1:7337"
    } else {
        url
    };
    let uri: Uri = url.trim_end_matches('/').parse()?;
    let ip = uri
        .host()
        .ok_or("missing maintenance address")?
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()?;
    if uri.scheme_str() != Some("http")
        || !ip.is_loopback()
        || uri.path() != "/"
        || uri.query().is_some()
        || uri
            .authority()
            .is_some_and(|value| value.as_str().contains('@'))
        || url.contains('#')
    {
        return Err("drain requires a literal loopback HTTP origin".into());
    }
    let port = uri
        .port_u16()
        .filter(|value| *value != 0)
        .ok_or("missing maintenance port")?;
    Ok(SocketAddr::new(ip, port))
}

pub(crate) async fn run(args: impl Iterator<Item = OsString>) -> Result<()> {
    let Some(options) = Options::parse(args)? else {
        return Ok(());
    };
    let client = Client::open(&options.url, &options.token_file)?;
    let status = if options.status || options.cancel {
        let action = if options.cancel { "cancel" } else { "" };
        let status = client.connect().await?.request(action, &options.id).await?;
        options.check(&status)?;
        status
    } else {
        drain(&client, &options.id).await?
    };
    println!("{}", serde_json::to_string(&status)?);
    Ok(())
}

async fn drain(client: &Client, id: &str) -> Result<Status> {
    let stop = crate::sys::stop_requests()?;
    let mut conn = client.connect().await?;
    let initial = conn.request("begin", id).await?;
    eprintln!("Update staged; waiting for active work. New messages will be queued.");
    let mut replaced = false;
    let seal = async {
        loop {
            let status = conn.request("seal", id).await?;
            if status.instance != initial.instance {
                replaced = true;
                return Err("server process changed while draining; refusing restart".into());
            }
            if status.state == State::Ready {
                if status.active != 0 || status.blocked != 0 {
                    return Err("ready server still reports active work".into());
                }
                return Ok(status);
            }
            sleep(Duration::from_secs(1)).await;
        }
    };
    let result = tokio::select! {
        biased;
        _ = stop => Err("drain interrupted".into()),
        result = seal => result,
    };
    if result.is_err() {
        // Do not reopen admission on a replacement process that inherited the marker.
        let cancelled = !replaced
            && match conn.request("", id).await {
                Ok(status) if status.instance == initial.instance => conn
                    .request("cancel", id)
                    .await
                    .is_ok_and(|status| status.state == State::Running),
                _ => false,
            };
        if !cancelled {
            eprintln!(
                "Could not resume admission; inspect polymux drain --status before retrying."
            );
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_cancel_flags_fail_before_opening_the_client() {
        for option in [
            &["--build", "wrong-build"][..],
            &["--ready"],
            &["--build="],
            &["--ready=false"],
        ] {
            let args = [
                "--url",
                "https://not-loopback.invalid",
                "--id",
                "disposable-test-update",
                "--cancel",
            ]
            .into_iter()
            .chain(option.iter().copied())
            .map(OsString::from);
            let err = run(args).await.unwrap_err();
            assert!(
                err.to_string()
                    .contains("--cancel cannot be used with --build or --ready")
            );
        }
    }

    #[test]
    fn cancel_requires_running_even_with_no_active_work() {
        let options = Options {
            cancel: true,
            ..Default::default()
        };
        for state in [State::Running, State::Draining, State::Ready] {
            let status = Status {
                build: "test".into(),
                instance: "test".into(),
                state,
                active: 0,
                blocked: 0,
            };
            assert_eq!(options.check(&status).is_ok(), state == State::Running);
        }
    }

    #[test]
    fn origin_is_literal_loopback_without_a_path() {
        for url in ["", "http://127.0.0.1:7337/", "http://[::1]:7337"] {
            assert!(address(url).is_ok(), "{url}");
        }
        for url in [
            "https://127.0.0.1:7337",
            "http://localhost:7337",
            "http://192.0.2.1:7337",
            "http://user@127.0.0.1:7337",
            "http://127.0.0.1:7337/a",
            "http://127.0.0.1:7337/?q=1",
            "http://127.0.0.1:7337/#fragment",
        ] {
            assert!(address(url).is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn failed_drain_never_cancels_a_replacement() {
        use hyper::{Response, server::conn::http1::Builder, service::service_fn};
        use std::{
            convert::Infallible,
            sync::{Arc, Mutex},
        };
        use tokio::net::TcpListener;

        for replaced in [false, true] {
            let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = Client {
                address: socket.local_addr().unwrap(),
                token: header::HeaderValue::from_static("Bearer test-owner"),
            };
            let calls = Arc::new(Mutex::new(Vec::new()));
            let seen = calls.clone();
            let server = tokio::spawn(async move {
                let (stream, _) = socket.accept().await.unwrap();
                Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |request: Request<hyper::body::Incoming>| {
                            let seen = seen.clone();
                            async move {
                                assert_eq!(
                                    request.headers()[header::AUTHORIZATION],
                                    "Bearer test-owner"
                                );
                                let action = if request.method() == Method::GET {
                                    "status".to_owned()
                                } else {
                                    let bytes =
                                        request.into_body().collect().await.unwrap().to_bytes();
                                    let input: serde_json::Value =
                                        serde_json::from_slice(&bytes).unwrap();
                                    assert_eq!(input["id"], "disposable-test-update");
                                    input["action"].as_str().unwrap().to_owned()
                                };
                                seen.lock().unwrap().push(action.clone());
                                let (code, instance, state) = match action.as_str() {
                                    "seal" if replaced => (200, "replacement", "ready"),
                                    "seal" => (503, "original", "draining"),
                                    "cancel" => (200, "original", "running"),
                                    _ => (200, "original", "draining"),
                                };
                                let body = serde_json::json!({
                                    "buildSHA": "test", "instance": instance, "state": state,
                                    "active": 0, "blocked": 0,
                                });
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(code)
                                        .body(Full::new(Bytes::from(body.to_string())))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await
                    .unwrap();
            });
            assert!(drain(&client, "disposable-test-update").await.is_err());
            timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
            let expected: &[_] = if replaced {
                &["begin", "seal"]
            } else {
                &["begin", "seal", "status", "cancel"]
            };
            assert_eq!(calls.lock().unwrap().as_slice(), expected);
        }
    }
}
