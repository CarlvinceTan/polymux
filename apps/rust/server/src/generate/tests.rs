use super::*;
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{convert::Infallible, fs};

const MP4: &[u8] = b"\0\0\0\x10ftypmp42\0\0\0\0";

fn interaction() -> Value {
    json!({"status":"completed","steps":[
        {"type":"user_input","content":[{"type":"video","data":"ignore"}]},
        {"type":"thought"},
        {"type":"model_output","content":[{"type":"text","text":"ok"},
            {"type":"video","mime_type":"video/mp4","data":STANDARD.encode(MP4)}]}
    ]})
}

#[test]
fn only_completed_inline_mp4_within_limit() {
    let parse = |body: Value| inline_video(&body.to_string().into_bytes(), 16);
    assert_eq!(parse(interaction()).unwrap(), MP4);
    assert!(inline_video(b"{", 16).is_err());
    for (pointer, value) in [
        ("/status", json!("in_progress")),
        ("/steps/2/type", json!("user_input")),
        (
            "/steps/2/content/1",
            json!({"type":"video","uri":"https://unused.invalid"}),
        ),
        (
            "/steps/2/content/0",
            interaction()["steps"][2]["content"][1].clone(),
        ),
        ("/steps/2/content/1/mime_type", json!("video/webm")),
        ("/steps/2/content/1/data", json!("not base64")),
        (
            "/steps/2/content/1/data",
            json!(STANDARD.encode(b"not mp4")),
        ),
        // 17 bytes occupies the same number of base64 characters as 16.
        (
            "/steps/2/content/1/data",
            json!(STANDARD.encode([MP4, b"x"].concat())),
        ),
        (
            "/steps/2/content/1/data",
            json!(STANDARD.encode([MP4, b"xxx"].concat())),
        ),
    ] {
        let mut body = interaction();
        *body.pointer_mut(pointer).unwrap() = value;
        assert!(parse(body).is_err(), "{pointer}");
    }
}

#[derive(Default)]
struct Delivery(Vec<(Attachment, String)>);

impl Sink for Delivery {
    fn find(&mut self, id: &str) -> Option<(Attachment, String)> {
        self.0.iter().find(|(file, _)| file.id == id).cloned()
    }

    fn publish(&mut self, file: Attachment, path: &str) -> Result<()> {
        self.0.push((file, path.into()));
        Ok(())
    }
}

struct Fixture {
    env: Env,
    server: tokio::task::JoinHandle<()>,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        let _ = fs::remove_dir_all(&self.env.data);
    }
}

impl Fixture {
    async fn new(model: &str, response: Value) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1beta", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let server = tokio::spawn(async move {
            let service = service_fn(move |request: Request<Incoming>| {
                let log = log.clone();
                let response = response.clone();
                async move {
                    assert_eq!(request.headers()["x-goog-api-key"], "synthetic");
                    let route = format!("{} {}", request.method(), request.uri());
                    let bytes = request.into_body().collect().await.unwrap().to_bytes();
                    let body = if bytes.is_empty() {
                        Value::Null
                    } else {
                        serde_json::from_slice(&bytes).unwrap()
                    };
                    log.lock().unwrap().push((route, body));
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(response.to_string()))))
                }
            });
            while let Ok((socket, _)) = listener.accept().await {
                let _ = http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(socket), service.clone())
                    .await;
            }
        });
        let mut suffix = [0; 12];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut suffix).unwrap();
        let data = std::env::temp_dir().join(format!("polymux-omni-{}", hex(&suffix)));
        fs::create_dir(&data).unwrap();
        let settings = polymux_settings::Store::open(&data.join("settings.json")).unwrap();
        settings
            .set_providers(&[serde_json::from_value(json!({
                "id":"mock","type":"gemini","enabled":true,"baseURL":base,
                "headers":{"x-goog-api-key":"synthetic"},
                "models":[{"id":model,"enabled":true,"tags":["video-gen"]}]
            }))
            .unwrap()])
            .unwrap();
        let state = Arc::new(Mutex::new(
            polymux_store::Store::open(&data.join("polymux.db")).unwrap(),
        ));
        Self {
            env: Env {
                data,
                state,
                secrets: None,
            },
            server,
            calls,
        }
    }

    async fn run(&self, sink: &mut Delivery, args: Value) -> Result<String> {
        execute(
            &self.env,
            sink,
            "video",
            "owner",
            "chat",
            "message",
            "call",
            &args.to_string(),
        )
        .await
    }

    fn job(&self) -> Job {
        let path = fs::read_dir(self.env.jobs_dir())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().unwrap() == "json")
            .unwrap();
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }
}

#[tokio::test]
async fn oversized_envelope_stops_before_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut lines = BufReader::new(&mut socket).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.is_empty() {
                break;
            }
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 200000000\r\n\r\n")
            .await
            .unwrap();
        std::future::pending::<()>().await;
    });
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        omni(
            &Job {
                base_url: base,
                ..Default::default()
            },
            &Headers::default(),
        ),
    )
    .await;
    server.abort();
    assert!(
        result
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("output limit")
    );
}

#[tokio::test]
async fn interaction_is_submitted_and_delivered_once() {
    let fixture = Fixture::new("models/gemini-omni-1.2-flash", interaction()).await;
    let mut sink = Delivery::default();
    let prompt = json!({"prompt":"marble"});
    fixture.run(&mut sink, prompt.clone()).await.unwrap();
    let job = fixture.job();
    assert!(job.delivered && job.status == "ready" && job.operation.is_empty());
    fixture.run(&mut sink, prompt).await.unwrap();
    fixture
        .run(&mut sink, json!({"job_id":job.id}))
        .await
        .unwrap();
    assert_eq!(sink.0.len(), 1);
    assert_eq!(sink.0[0].0.mime_type, "video/mp4");
    assert_eq!(fs::read(&sink.0[0].1).unwrap(), MP4);
    assert_eq!(
        *fixture.calls.lock().unwrap(),
        vec![(
            "POST /v1beta/interactions".into(),
            json!({"model":"gemini-omni-1.2-flash","input":"marble","store":false})
        )]
    );
}

#[tokio::test]
async fn malformed_interaction_stays_uncertain() {
    let fixture = Fixture::new(OMNI, json!({"status":"completed","steps":[]})).await;
    let mut sink = Delivery::default();
    for _ in 0..2 {
        assert!(
            fixture
                .run(&mut sink, json!({"prompt":"marble"}))
                .await
                .unwrap_err()
                .to_string()
                .contains("do not resubmit")
        );
    }
    assert_eq!(fixture.job().status, "uncertain");
    assert_eq!(fixture.calls.lock().unwrap().len(), 1);
    assert!(sink.0.is_empty());
}

#[tokio::test]
async fn pinned_video_keeps_saved_operation() {
    let fixture = Fixture::new(
        "veo-3.1-generate-preview",
        json!({"name":"operations/legacy"}),
    )
    .await;
    let mut sink = Delivery::default();
    fixture
        .run(&mut sink, json!({"prompt":"marble"}))
        .await
        .unwrap();
    let job = fixture.job();
    assert_eq!(job.status, "pending");
    fixture
        .run(&mut sink, json!({"job_id":job.id}))
        .await
        .unwrap();
    assert_eq!(
        *fixture.calls.lock().unwrap(),
        vec![
            (
                "POST /v1beta/models/veo-3.1-generate-preview:predictLongRunning".into(),
                json!({"instances":[{"prompt":"marble"}]})
            ),
            ("GET /v1beta/operations/legacy".into(), Value::Null)
        ]
    );
}
