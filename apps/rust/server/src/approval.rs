use crate::{Body, State, full, response};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode, Uri,
    body::{Bytes, Incoming},
    client::conn::http1,
};
use hyper_util::rt::TokioIo;
use polymux_store::{Approval, ApprovalOption, Message, MessageEvent, Part, Run};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{
    error::Error,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpStream, sync::oneshot, time::timeout};

pub(crate) const TOOL: &str = "generate_image";
const WAITING: &str = "Waiting for your approval";
const DENIED: &str = "The person declined this call.";
type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
type Waiting = Arc<Mutex<Option<(String, oneshot::Sender<String>)>>>;

#[derive(Clone)]
pub(crate) struct GateClient {
    port: u16,
    waiting: Waiting,
}

#[derive(Deserialize)]
struct Gate {
    allow: bool,
    #[serde(default)]
    reason: String,
    ask: Option<Ask>,
}

#[derive(Deserialize)]
struct Ask {
    title: String,
    detail: Option<String>,
    options: Vec<ApprovalOption>,
}

impl GateClient {
    pub(crate) fn new(origin: &str) -> Result<Self> {
        let uri: Uri = origin.parse()?;
        let port = uri
            .port_u16()
            .filter(|port| *port != 0)
            .ok_or("missing image fixture port")?;
        if origin != format!("http://127.0.0.1:{port}") {
            return Err("image fixture requires a bare literal loopback HTTP origin".into());
        }
        Ok(Self {
            port,
            waiting: Arc::default(),
        })
    }

    pub(crate) fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub(crate) async fn approve(
        &self,
        state: &State,
        run: &mut Run,
        call: &str,
        args: &RawValue,
    ) -> Result<()> {
        let (chat, agent) = (run.conversation_id.clone(), run.agent_id.clone());
        let gate = |answer: Option<&str>| {
            let mut body = json!({"chat":chat,"agent":agent,"dir":"","tool":TOOL,"args":args});
            if let Some(answer) = answer {
                body["answer"] = json!(answer);
            }
            body
        };
        let decision: Gate = self.post("/gate", gate(None)).await?;
        let ask = decision
            .ask
            .ok_or("image fixture requires an approval before dispatch")?;
        if decision.allow
            || ask.title.trim().is_empty()
            || ask.title.len() > 256
            || ask
                .detail
                .as_ref()
                .is_some_and(|detail| detail.len() > 4096)
            || !matches!(ask.options.as_slice(), [allow, deny]
                if allow.id == "allow_once" && allow.outcome == "allow"
                    && deny.id == "deny" && deny.outcome == "deny"
                    && !allow.label.is_empty() && allow.label.len() <= 128
                    && !deny.label.is_empty() && deny.label.len() <= 128)
        {
            return Err("unexpected image fixture approval".into());
        }
        let id = format!("approval:{}:{call}", run.id);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.waiting.lock().unwrap();
            if pending.is_some() {
                return Err("another fixture approval is waiting".into());
            }
            *pending = Some((id.clone(), tx));
        }
        let _guard = WaitGuard(Arc::clone(&self.waiting));
        let mut card = {
            let mut store = state.lock().unwrap();
            if store.saved_message(&run.conversation_id, &id)?.is_some() {
                return Err("image fixture will not repeat an existing approval".into());
            }
            let card = Message {
                id,
                thread_id: run.conversation_id.clone(),
                role: "assistant".into(),
                parts: Some(vec![Part {
                    kind: "approval".into(),
                    approval: Some(Approval {
                        title: ask.title,
                        detail: ask.detail,
                        status: "pending".into(),
                        options: Some(ask.options),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                status: "done".into(),
                created_at: store.timestamp()?,
                agent_id: Some(run.agent_id.clone()),
                run_id: Some(run.id.clone()),
                ..Default::default()
            };
            let card = store.append_message(card_event(&card, "message.start", true), card)?;
            run.status_text = Some(WAITING.into());
            run.summary = WAITING.into();
            store.run_event(run, "run.update")?;
            card
        };
        let answer = timeout(Duration::from_secs(600), rx)
            .await
            .ok()
            .and_then(|result| result.ok());
        let decision = match answer.as_deref() {
            Some(answer) => self.post::<Gate>("/gate", gate(Some(answer))).await.ok(),
            None => None,
        };
        let allowed = answer.as_deref() == Some("allow_once")
            && decision
                .as_ref()
                .is_some_and(|d| d.allow && d.ask.is_none());
        let approval = card.parts.as_mut().unwrap()[0].approval.as_mut().unwrap();
        approval.status = if allowed {
            "allowed"
        } else if answer.is_some() {
            "denied"
        } else {
            "expired"
        }
        .into();
        approval.answer_id = answer;
        state
            .lock()
            .unwrap()
            .append_message(card_event(&card, "message.done", false), card)?;
        if !allowed {
            return Err(decision
                .filter(|d| !d.reason.is_empty())
                .map_or_else(|| DENIED.into(), |d| d.reason.into()));
        }
        Ok(())
    }

    pub(crate) async fn post<T: serde::de::DeserializeOwned>(
        &self,
        path: &'static str,
        body: Value,
    ) -> Result<T> {
        let (limit, wait) = if path == "/v1/images/generations" {
            (1 << 20, 15)
        } else {
            (64 << 10, 3)
        };
        timeout(Duration::from_secs(wait), async {
            let socket = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, self.port)).await?;
            let (mut send, connection) = http1::handshake(TokioIo::new(socket)).await?;
            let connection = tokio::spawn(connection);
            let _guard = AbortOnDrop(connection);
            let mut request = Request::builder()
                .method(Method::POST)
                .uri(path)
                .header("host", format!("127.0.0.1:{}", self.port))
                .header("content-type", "application/json");
            if path == "/v1/images/generations" {
                request = request.header("authorization", "Bearer media-test-key");
            }
            let request = request.body(Full::new(Bytes::from(serde_json::to_vec(&body)?)))?;
            let reply = send.send_request(request).await?;
            if !reply.status().is_success() {
                return Err("image fixture service refused request".into());
            }
            let data = Limited::new(reply.into_body(), limit)
                .collect()
                .await?
                .to_bytes();
            Ok(serde_json::from_slice(&data)?)
        })
        .await?
    }

    pub(crate) async fn answer(
        &self,
        state: State,
        thread: &str,
        id: &str,
        req: Request<Incoming>,
    ) -> Response<Body> {
        #[derive(Deserialize)]
        struct Answer {
            #[serde(rename = "optionID")]
            option: String,
        }
        if req.headers().contains_key("origin") {
            return fail(
                StatusCode::FORBIDDEN,
                "This approval requires the native client.",
            );
        }
        let Ok(body) = Limited::new(req.into_body(), 4096).collect().await else {
            return fail(StatusCode::BAD_REQUEST, "Invalid approval answer.");
        };
        let Ok(input) = serde_json::from_slice::<Answer>(&body.to_bytes()) else {
            return fail(StatusCode::BAD_REQUEST, "Invalid approval answer.");
        };
        let card = state.lock().unwrap().saved_message(thread, id);
        let Ok(Some(card)) = card else {
            return fail(
                StatusCode::CONFLICT,
                "This approval is unavailable or has already been answered.",
            );
        };
        let Some(approval) = card
            .parts
            .as_ref()
            .and_then(|parts| parts.first())
            .and_then(|part| part.approval.as_ref())
        else {
            return fail(
                StatusCode::CONFLICT,
                "This approval is unavailable or has already been answered.",
            );
        };
        if approval.status == "pending" {
            if !matches!(input.option.as_str(), "allow_once" | "deny") {
                return fail(StatusCode::BAD_REQUEST, "Pick one of the offered answers.");
            }
            let mut pending = self.waiting.lock().unwrap();
            if pending.as_ref().is_none_or(|(waiting, _)| waiting != id) {
                return fail(StatusCode::CONFLICT, "This approval is no longer waiting.");
            }
            let (_, send) = pending.take().unwrap();
            if send.send(input.option).is_err() {
                return fail(StatusCode::CONFLICT, "This approval is no longer waiting.");
            }
        }
        response(
            StatusCode::OK,
            "application/json",
            full(serde_json::to_vec(&card).unwrap()),
        )
    }
}

fn card_event(card: &Message, kind: &str, started: bool) -> MessageEvent {
    MessageEvent {
        conversation_id: card.thread_id.clone(),
        kind: kind.into(),
        agent_id: card.agent_id.clone(),
        run_id: if started { card.run_id.clone() } else { None },
        ..Default::default()
    }
}

pub(crate) fn approval_id(req: &Request<Incoming>, thread: &str) -> Option<String> {
    if req.method() != Method::POST {
        return None;
    }
    let id = req
        .uri()
        .path()
        .strip_prefix(&format!("/threads/{thread}/messages/"))?
        .strip_suffix("/approval")?;
    let id = percent_encoding::percent_decode_str(id)
        .decode_utf8()
        .ok()?;
    if !id.starts_with("approval:") || id.contains('/') {
        return None;
    }
    Some(id.into_owned())
}

fn fail(status: StatusCode, message: &str) -> Response<Body> {
    response(
        status,
        "application/json",
        full(json!({"code":"approval","message":message}).to_string()),
    )
}

struct WaitGuard(Waiting);
impl Drop for WaitGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap().take();
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<std::result::Result<(), hyper::Error>>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
