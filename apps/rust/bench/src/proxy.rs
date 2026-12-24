//! The metering proxy between every system and the model. It pins the model and reasoning level, holds the key,
//! meters each call per run and enforces the spend cap.
use crate::{
    gojson,
    http::{self, Body},
};
use http_body_util::BodyExt;
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

// USD per million tokens. Scored cost always uses these, because a provider's reported price can change between
// runs (OpenCode Go's doubled between two of ours), which would make costs incomparable.
const PRICE_INPUT: f64 = 0.15;
const PRICE_CACHED: f64 = 0.003;
const PRICE_OUTPUT: f64 = 0.60;

/// One metered model request.
#[derive(Clone, Default, Serialize)]
pub struct Call {
    pub at: String,
    /// Nanoseconds.
    pub latency: u64,
    pub prompt: i64,
    pub cached: i64,
    pub completion: i64,
    /// At the pinned prices, for scores.
    #[serde(serialize_with = "gojson::float")]
    pub cost: f64,
    /// What the provider reported, for the spend cap.
    #[serde(serialize_with = "gojson::float")]
    pub billed: f64,
    pub status: u16,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub asked: String,
}

impl Call {
    /// Reads usage from a response or final stream chunk.
    fn meter(&mut self, data: &[u8]) {
        let Ok(payload) = serde_json::from_slice::<Value>(data) else {
            return;
        };
        let usage = &payload["usage"];
        if !usage.is_object() {
            return;
        }
        let count = |value: &Value| value.as_i64().unwrap_or(0);
        self.prompt = count(&usage["prompt_tokens"]);
        self.completion = count(&usage["completion_tokens"]);
        self.cached = count(&usage["prompt_tokens_details"]["cached_tokens"])
            .max(count(&usage["prompt_cache_hit_tokens"]));
        self.cost = ((self.prompt - self.cached) as f64 * PRICE_INPUT
            + self.cached as f64 * PRICE_CACHED
            + self.completion as f64 * PRICE_OUTPUT)
            / 1e6;
        self.billed = usage["opencode"]["list_cost"].as_f64().unwrap_or(self.cost);
    }
}

#[derive(Default)]
struct Meter {
    calls: HashMap<String, Vec<Call>>,
    inflight: HashMap<String, i64>,
    recorded: HashSet<String>,
    /// The provider reported its usage limit.
    exhausted: bool,
    spent: f64,
}

type First = Box<dyn Fn(&str, &[u8]) + Send + Sync>;

pub struct Proxy {
    /// OpenAI-compatible base, such as https://opencode.ai/zen/go/v1.
    pub upstream: String,
    pub key: String,
    pub model: String,
    pub effort: String,
    /// USD for the whole suite; zero means no cap.
    pub cap: f64,
    /// Receives each run's first request, to compare what harnesses send.
    pub first: Option<First>,
    url: String,
    client: reqwest::Client,
    meter: Mutex<Meter>,
    server: Mutex<Option<JoinHandle<()>>>,
}

// Records a call when its request ends, however it ends.
struct Flight {
    proxy: Arc<Proxy>,
    run: String,
    call: Call,
    began: Instant,
}

impl Flight {
    // The client or the provider went away mid-stream.
    fn cut(mut self) {
        self.call.status = 499;
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.call.latency = self.began.elapsed().as_nanos() as u64;
        let mut meter = self.proxy.meter.lock().unwrap();
        *meter.inflight.entry(self.run.clone()).or_default() -= 1;
        meter.spent += self.call.billed;
        meter
            .calls
            .entry(self.run.clone())
            .or_default()
            .push(std::mem::take(&mut self.call));
    }
}

fn failure(status: StatusCode, message: &str) -> Response<Body> {
    http::json(status, &json!({"error": {"message": message}}))
}

// Go encodes a decoded body with its keys in order.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map
                .into_iter()
                .map(|(key, value)| (key, sorted(value)))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(Map::from_iter(entries))
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

impl Proxy {
    /// Listens on a loopback port.
    pub async fn start(
        upstream: String,
        key: String,
        model: String,
        effort: String,
        cap: f64,
        first: Option<First>,
    ) -> Result<Arc<Self>, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| format!("proxy listen: {err}"))?;
        let address = listener
            .local_addr()
            .map_err(|err| format!("proxy listen: {err}"))?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(600))
            .build()
            .map_err(|err| err.to_string())?;
        let proxy = Arc::new(Self {
            upstream,
            key,
            model,
            effort,
            cap,
            first,
            url: format!("http://{address}"),
            client,
            meter: Mutex::default(),
            server: Mutex::new(None),
        });
        let handler = proxy.clone();
        let task = http::serve(listener, move |request| {
            let proxy = handler.clone();
            async move { proxy.handle(request).await }
        });
        *proxy.server.lock().unwrap() = Some(task);
        Ok(proxy)
    }

    /// Stops the proxy.
    pub fn close(&self) {
        if let Some(task) = self.server.lock().unwrap().take() {
            task.abort();
        }
    }

    /// The model URL a run's system uses.
    pub fn base(&self, run: &str) -> String {
        format!("{}/r/{run}/v1", self.url)
    }

    /// A run's metered calls.
    pub fn calls(&self, run: &str) -> Vec<Call> {
        self.meter
            .lock()
            .unwrap()
            .calls
            .get(run)
            .cloned()
            .unwrap_or_default()
    }

    /// Reports a run's model calls in flight.
    pub fn busy(&self, run: &str) -> bool {
        self.meter
            .lock()
            .unwrap()
            .inflight
            .get(run)
            .is_some_and(|n| *n > 0)
    }

    /// Reports that the provider has refused calls for its usage limit.
    pub fn exhausted(&self) -> bool {
        self.meter.lock().unwrap().exhausted
    }

    /// Reports a run the provider spoiled: it refused a call, or failed more than a quarter of them. A few busy
    /// errors a harness retries through are part of the run, not a reason to drop it.
    pub fn broken(&self, run: &str) -> bool {
        let meter = self.meter.lock().unwrap();
        let calls = meter.calls.get(run).map_or(&[][..], Vec::as_slice);
        if calls.iter().any(|call| call.status == 429) {
            return true;
        }
        let failed = calls.iter().filter(|call| call.status >= 500).count();
        failed > 0 && failed * 4 > calls.len()
    }

    /// The suite's cost so far.
    pub fn spent(&self) -> f64 {
        self.meter.lock().unwrap().spent
    }

    async fn handle(self: Arc<Self>, request: Request<Incoming>) -> Response<Body> {
        let path = request.uri().path().to_owned();
        let Some((run, rest)) = path
            .strip_prefix("/r/")
            .unwrap_or(&path)
            .split_once('/')
            .filter(|(run, _)| !run.is_empty())
        else {
            return http::empty(StatusCode::NOT_FOUND);
        };
        if rest.ends_with("models") {
            http::json(
                StatusCode::OK,
                &json!({"data": [{"id": self.model, "object": "model"}], "object": "list"}),
            )
        } else if rest.ends_with("chat/completions") && request.method() == Method::POST {
            let run = run.to_owned();
            self.complete(request, run).await
        } else {
            http::empty(StatusCode::NOT_FOUND)
        }
    }

    async fn complete(self: Arc<Self>, request: Request<Incoming>, run: String) -> Response<Body> {
        if self.cap > 0.0 && self.spent() >= self.cap {
            return failure(StatusCode::TOO_MANY_REQUESTS, "benchmark spend cap reached");
        }
        let own = request
            .headers()
            .get("x-opencode-session")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let raw = request
            .into_body()
            .collect()
            .await
            .map(|body| body.to_bytes())
            .unwrap_or_default();
        let Ok(Value::Object(mut body)) = serde_json::from_slice::<Value>(&raw) else {
            return failure(StatusCode::BAD_REQUEST, "invalid JSON body");
        };
        let asked = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // Every system gets the same model and reasoning, whatever it asked for.
        body.insert("model".into(), json!(self.model));
        body.insert("reasoning_effort".into(), json!(self.effort));
        body.remove("reasoning");
        body.remove("thinking");
        let stream = body.get("stream") == Some(&Value::Bool(true));
        if stream {
            let mut options = body
                .get("stream_options")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            options.insert("include_usage".into(), json!(true));
            body.insert("stream_options".into(), Value::Object(options));
        }
        let tools = body.contains_key("tools");
        let encoded = gojson::encode(&sorted(Value::Object(body)));
        // A harness's first call can be a side request, such as a title, so record the first that offers tools.
        if let Some(first) = self.first.as_ref().filter(|_| tools)
            && self.meter.lock().unwrap().recorded.insert(run.clone())
        {
            first(&run, encoded.as_bytes());
        }
        let session = if own.is_empty() {
            format!("bench-{run}")
        } else {
            format!("bench-{run}-{own}")
        };
        let upstream = self
            .client
            .post(format!(
                "{}/chat/completions",
                self.upstream.trim_end_matches('/')
            ))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", self.key))
            .header("User-Agent", "polymux-bench/0.1")
            .header("x-opencode-session", session)
            .body(encoded);

        *self
            .meter
            .lock()
            .unwrap()
            .inflight
            .entry(run.clone())
            .or_default() += 1;
        let mut flight = Flight {
            proxy: self.clone(),
            run,
            call: Call {
                at: now(),
                asked,
                ..Call::default()
            },
            began: Instant::now(),
        };
        let mut response = match upstream.send().await {
            Ok(response) => response,
            Err(err) => {
                flight.call.status = 502;
                return failure(StatusCode::BAD_GATEWAY, &format!("upstream: {err}"));
            }
        };
        let status = response.status();
        flight.call.status = status.as_u16();
        let kind = response
            .headers()
            .get("Content-Type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        if !stream || status != StatusCode::OK {
            let data = response.bytes().await.unwrap_or_default();
            flight.call.meter(&data);
            // A spent allowance fails every later call, so the suite stops rather than score the provider's outage.
            if status == StatusCode::TOO_MANY_REQUESTS
                && data.windows(10).any(|window| window == b"UsageLimit")
            {
                self.meter.lock().unwrap().exhausted = true;
            }
            return http::reply(status, &kind, Body::Full(Some(data)));
        }
        let (chunks, body) = mpsc::channel::<Bytes>(64);
        tokio::spawn(async move {
            let mut line = Vec::new();
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        for byte in &chunk {
                            line.push(*byte);
                            if *byte == b'\n' {
                                if let Some(data) =
                                    line.trim_ascii().strip_prefix(b"data: ").filter(|data| {
                                        data.windows(7).any(|window| window == b"\"usage\"")
                                    })
                                {
                                    flight.call.meter(data);
                                }
                                line.clear();
                            }
                        }
                        if chunks.send(chunk).await.is_err() {
                            return flight.cut();
                        }
                    }
                    Ok(None) => return,
                    Err(_) => {
                        return flight.cut();
                    }
                }
            }
        });
        http::reply(status, &kind, Body::Stream(body))
    }
}

fn now() -> String {
    jiff::ZonedDateTime::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.f%:z")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::Task;
    use crate::score::{Row, summarize};

    // A spent usage limit stops the suite, and the runs it broke are left out of the scores.
    #[tokio::test]
    async fn provider_limit_stops_and_is_not_scored() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let server = http::serve(listener, |_| async {
            http::reply(StatusCode::TOO_MANY_REQUESTS, "application/json",
                Body::Full(Some(Bytes::from_static(br#"{"type":"error","error":{"type":"GoUsageLimitError","message":"Go usage limit exceeded"}}"#))))
        });
        let proxy = Proxy::start(
            upstream,
            "test".into(),
            "m".into(),
            "high".into(),
            0.0,
            None,
        )
        .await
        .unwrap();
        let response = reqwest::Client::new()
            .post(format!("{}/chat/completions", proxy.base("run")))
            .header("Content-Type", "application/json")
            .body(r#"{"model":"m","messages":[]}"#)
            .send()
            .await
            .unwrap();
        let _ = response.bytes().await;
        assert!(
            proxy.exhausted() && proxy.broken("run"),
            "the usage limit went unnoticed"
        );
        proxy.close();
        server.abort();
        let task = |ok| Task {
            name: "t".into(),
            ok,
            ..Task::default()
        };
        let row = |invalid, ok| Row {
            system: "a".into(),
            scenario: "s".into(),
            invalid,
            tasks: vec![task(ok)],
            ..Row::default()
        };
        let summary = summarize(&[row(true, false), row(false, true)]);
        assert!(
            summary.contains("1 of 2 runs left out") && summary.contains("1/1"),
            "invalid runs were scored:\n{summary}"
        );
    }
}
