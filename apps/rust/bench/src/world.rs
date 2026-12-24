//! One run's simulated environment, served to every system as an MCP server.
use crate::{
    fixtures, gojson,
    http::{self, Body},
    office::{self, Life},
    persona::{self, EUR_USD, Email},
    web,
};
use http_body_util::BodyExt;
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use jiff::ZonedDateTime as Zoned;
use ring::digest;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, task::JoinHandle};

pub type Args = Map<String, Value>;

/// A table the world has reserved.
#[derive(Clone, Serialize)]
pub struct Booking {
    pub restaurant: String,
    pub date: String,
    pub time: String,
    #[serde(rename = "party_size")]
    pub party: i64,
    pub confirmation: String,
    pub status: String,
    #[serde(serialize_with = "gojson::float")]
    pub at: f64,
}

/// One tool use the world served.
#[derive(Clone, Serialize)]
pub struct ToolCall {
    #[serde(serialize_with = "gojson::float")]
    pub at: f64,
    pub name: String,
    pub args: Args,
}

pub type Run = fn(&World, &mut Life, &Args) -> Result<String, String>;

pub struct Tool {
    pub description: &'static str,
    pub params: Value,
    pub required: &'static [&'static str],
    pub delay: Duration,
    pub run: Run,
}

pub type Tools = BTreeMap<&'static str, Tool>;

pub fn tool(
    tools: &mut Tools,
    name: &'static str,
    description: &'static str,
    params: Value,
    required: &'static [&'static str],
    delay: u64,
    run: Run,
) {
    tools.insert(
        name,
        Tool {
            description,
            params,
            required,
            delay: Duration::from_millis(delay),
            run,
        },
    );
}

#[derive(Default)]
struct Log {
    bookings: Vec<Booking>,
    calls: Vec<ToolCall>,
    requests: Vec<String>,
    inflight: usize,
}

pub struct World {
    /// The buggy project the coding scenarios point at.
    pub project: PathBuf,
    url: OnceLock<String>,
    start: Instant,
    tools: Tools,
    test_hash: String,
    /// Serialises tool effects; their delays still overlap.
    life: Mutex<Life>,
    log: Mutex<Log>,
    /// Skips tool delays, for tests.
    pub instant: bool,
    server: Mutex<Option<JoinHandle<()>>>,
}

fn sha256(data: &[u8]) -> String {
    digest::digest(&digest::SHA256, data)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Specialist bots get their own tools, each set served at /mcp/<role>.
fn role(name: &str) -> &'static [&'static str] {
    match name {
        "finance" => &[
            "bank_balance",
            "bank_transactions",
            "bank_upcoming",
            "exchange_rate",
            "email_search",
            "email_read",
        ],
        "travel" => &[
            "web_search",
            "fetch_page",
            "search_restaurants",
            "book_table",
            "cancel_booking",
            "exchange_rate",
            "browser_open",
            "browser_submit",
            "email_search",
            "email_read",
        ],
        "study" => &[
            "browser_open",
            "browser_submit",
            "calendar_list",
            "calendar_create",
            "calendar_update",
            "calendar_delete",
            "email_search",
            "email_read",
            "web_search",
            "fetch_page",
        ],
        "lead" => &[
            "email_search",
            "email_read",
            "email_send",
            "calendar_list",
            "calendar_create",
            "calendar_update",
            "calendar_delete",
            "web_search",
            "fetch_page",
            "search_restaurants",
            "book_table",
            "cancel_booking",
        ],
        _ => &[],
    }
}

/// The tool set a path serves, or None for every tool.
fn allowed(path: &str) -> Option<&'static [&'static str]> {
    path.strip_prefix("/mcp/").map(role)
}

impl World {
    /// Prepares a world rooted in dir.
    pub fn new(dir: &Path, start: Instant, started: &Zoned) -> std::io::Result<Self> {
        let project = dir.join("project");
        private_dir(&project)?;
        write_private(&project.join("pricing.py"), fixtures::PRICING_PY)?;
        write_private(&project.join("test_pricing.py"), fixtures::TEST_PY)?;
        let mut csv = String::from("year,cash_flow\n");
        for (year, flow) in persona::RENTAL.iter().enumerate() {
            csv.push_str(&format!("{year},{flow:.0}\n"));
        }
        write_private(&project.join("rental.csv"), &csv)?;
        let mut tools = world_tools();
        tools.extend(office::tools());
        tools.extend(web::tools());
        Ok(Self {
            project,
            url: OnceLock::new(),
            start,
            tools,
            test_hash: sha256(fixtures::TEST_PY.as_bytes()),
            life: Mutex::new(Life::new(started, start)),
            log: Mutex::default(),
            instant: false,
            server: Mutex::new(None),
        })
    }

    pub fn url(&self) -> &str {
        self.url.get().map_or("", String::as_str)
    }

    /// The endpoint serving one role's tools.
    pub fn role_url(&self, role: &str) -> String {
        format!("{}/{role}", self.url())
    }

    /// Delivers an email to the persona's inbox now.
    pub fn mail(&self, email: Email) {
        let now = self.now();
        self.life(|life| life.mail(email, now));
    }

    /// Runs f with the persona's state, for setup and checks.
    pub fn life<R>(&self, f: impl FnOnce(&mut Life) -> R) -> R {
        f(&mut self.life.lock().unwrap())
    }

    /// The persona's state at the end of a run, for the record.
    pub fn state(&self) -> Value {
        self.life(|life| life.state())
    }

    /// Serves the world on a loopback port.
    pub async fn start(self: &Arc<Self>) -> Result<(), String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| format!("world listen: {err}"))?;
        let address = listener
            .local_addr()
            .map_err(|err| format!("world listen: {err}"))?;
        let _ = self.url.set(format!("http://{address}/mcp"));
        let world = self.clone();
        let task = http::serve(listener, move |request| {
            let world = world.clone();
            async move { world.handle(request).await }
        });
        *self.server.lock().unwrap() = Some(task);
        Ok(())
    }

    /// Stops serving.
    pub fn close(&self) {
        if let Some(task) = self.server.lock().unwrap().take() {
            task.abort();
        }
    }

    pub fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// Every booking made, cancelled ones included.
    pub fn bookings(&self) -> Vec<Booking> {
        self.log.lock().unwrap().bookings.clone()
    }

    /// The tool calls served so far.
    pub fn calls(&self) -> Vec<ToolCall> {
        self.log.lock().unwrap().calls.clone()
    }

    pub fn call_count(&self) -> usize {
        self.log.lock().unwrap().calls.len()
    }

    /// Reports a tool call in flight.
    pub fn busy(&self) -> bool {
        self.log.lock().unwrap().inflight > 0
    }

    /// Runs the project's tests in a sandbox and reports whether they pass with the tests untouched.
    pub fn tests_pass(&self) -> bool {
        let (code, _) = sandboxed_tests(&self.project);
        let Ok(data) = fs::read(self.project.join("test_pricing.py")) else {
            return false;
        };
        code == 0 && sha256(&data) == self.test_hash
    }

    /// Every MCP request received, for diagnosing clients.
    pub fn requests(&self) -> Vec<String> {
        self.log.lock().unwrap().requests.clone()
    }

    fn note(&self, text: &str) {
        let line = format!("{:.2} {text}", self.now());
        self.log.lock().unwrap().requests.push(line);
    }

    async fn handle(self: Arc<Self>, request: Request<Incoming>) -> Response<Body> {
        self.note(request.method().as_str());
        if request.method() != Method::POST {
            return http::empty(StatusCode::METHOD_NOT_ALLOWED);
        }
        let path = request.uri().path().to_owned();
        let body = request
            .into_body()
            .collect()
            .await
            .map(|body| body.to_bytes())
            .unwrap_or_default();
        let Ok(message) = serde_json::from_slice::<Value>(&body) else {
            return rpc(None, Err((-32700, "parse error")));
        };
        let method = message["method"].as_str().unwrap_or_default().to_owned();
        self.note(&format!("  {method}"));
        let Some(id) = message.get("id").filter(|id| !id.is_null()) else {
            return http::empty(StatusCode::ACCEPTED);
        };
        let params = &message["params"];
        match method.as_str() {
            "initialize" => {
                let version = params["protocolVersion"]
                    .as_str()
                    .filter(|version| !version.is_empty())
                    .unwrap_or("2025-06-18");
                let mut reply = rpc(
                    Some(id),
                    Ok(
                        json!({"capabilities": {"tools": {}}, "protocolVersion": version,
                    "serverInfo": {"name": "polymux-bench-world", "version": "0.1"}}),
                    ),
                );
                reply
                    .headers_mut()
                    .insert("Mcp-Session-Id", header::HeaderValue::from_static("world"));
                reply
            }
            "ping" => rpc(Some(id), Ok(json!({}))),
            "tools/list" => rpc(Some(id), Ok(json!({"tools": self.list(allowed(&path))}))),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default().to_owned();
                let args = params["arguments"].as_object().cloned().unwrap_or_default();
                let (text, failed) =
                    if allowed(&path).is_some_and(|only| !only.contains(&name.as_str())) {
                        (format!("unknown tool {name}"), true)
                    } else {
                        self.call(&name, args).await
                    };
                rpc(
                    Some(id),
                    Ok(json!({"content": [{"text": text, "type": "text"}], "isError": failed})),
                )
            }
            _ => rpc(Some(id), Err((-32601, "method not found"))),
        }
    }

    fn list(&self, only: Option<&[&str]>) -> Vec<Value> {
        self.tools
            .iter()
            .filter(|(name, _)| only.is_none_or(|only| only.contains(name)))
            .map(|(name, tool)| {
                json!({"description": tool.description, "inputSchema": {"properties": tool.params, "required": tool.required, "type": "object"}, "name": name})
            })
            .collect()
    }

    /// Serves one tool call after its delay.
    pub async fn call(self: &Arc<Self>, name: &str, args: Args) -> (String, bool) {
        let Some(tool) = self.tools.get(name) else {
            return (format!("unknown tool {name}"), true);
        };
        let _flight = self.record(name, &args);
        if !self.instant {
            tokio::time::sleep(tool.delay).await;
        }
        let (world, name) = (self.clone(), name.to_owned());
        tokio::task::spawn_blocking(move || world.run(&name, &args))
            .await
            .unwrap_or_else(|err| (format!("error: {err}"), true))
    }

    /// Serves one tool call at once, for tests.
    pub fn call_now(&self, name: &str, args: Args) -> (String, bool) {
        if !self.tools.contains_key(name) {
            return (format!("unknown tool {name}"), true);
        }
        let _flight = self.record(name, &args);
        self.run(name, &args)
    }

    fn record(&self, name: &str, args: &Args) -> Flight<'_> {
        let mut log = self.log.lock().unwrap();
        log.calls.push(ToolCall {
            at: self.now(),
            name: name.to_owned(),
            args: args.clone(),
        });
        log.inflight += 1;
        Flight(self)
    }

    fn run(&self, name: &str, args: &Args) -> (String, bool) {
        let mut life = self.life.lock().unwrap();
        match (self.tools[name].run)(self, &mut life, args) {
            Ok(text) => (text, false),
            Err(err) => (format!("error: {err}"), true),
        }
    }

    pub fn inside(&self, path: &str) -> Result<PathBuf, String> {
        let target = clean(&self.project.join(path));
        if target.starts_with(&self.project) {
            Ok(target)
        } else {
            Err("path is outside the project".into())
        }
    }

    fn book(&self, args: &Args) -> String {
        let mut log = self.log.lock().unwrap();
        let booking = Booking {
            restaurant: text(args, "restaurant"),
            date: text(args, "date"),
            time: text(args, "time"),
            party: num(args, "party_size"),
            confirmation: format!("BK{:04}", log.bookings.len() + 1),
            status: "active".into(),
            at: self.now(),
        };
        let reply = gojson::encode(
            &json!({"confirmation": booking.confirmation, "confirmed": true, "date": booking.date,
            "party_size": booking.party, "restaurant": booking.restaurant, "time": booking.time}),
        );
        log.bookings.push(booking);
        reply
    }

    fn cancel(&self, args: &Args) -> Result<String, String> {
        let mut log = self.log.lock().unwrap();
        let confirmation = text(args, "confirmation");
        for booking in &mut log.bookings {
            if booking.confirmation == confirmation && booking.status == "active" {
                booking.status = "cancelled".into();
                return Ok(gojson::encode(
                    &json!({"cancelled": true, "confirmation": booking.confirmation}),
                ));
            }
        }
        Err("no active booking with that confirmation".into())
    }
}

struct Flight<'a>(&'a World);

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.0.log.lock().unwrap().inflight -= 1;
    }
}

fn rpc(id: Option<&Value>, result: Result<Value, (i64, &str)>) -> Response<Body> {
    let id = id.cloned().unwrap_or(Value::Null);
    let reply = match result {
        Ok(result) => json!({"id": id, "jsonrpc": "2.0", "result": result}),
        Err((code, message)) => {
            json!({"error": {"code": code, "message": message}, "id": id, "jsonrpc": "2.0"})
        }
    };
    http::json(StatusCode::OK, &reply)
}

pub fn text(args: &Args, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// A leading whole number, as Go's Sscan reads one.
pub fn scan(text: &str) -> i64 {
    let text = text.trim_start();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let signed = &text[..text.len() - digits.len() + end];
    signed.parse().unwrap_or(0)
}

pub fn num(args: &Args, key: &str) -> i64 {
    match args.get(key) {
        Some(Value::Number(n)) => n.as_f64().map_or(0, |n| n as i64),
        Some(Value::String(text)) => scan(text),
        _ => 0,
    }
}

fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

pub fn write_private(file: &Path, data: &str) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(file)?
        .write_all(data.as_bytes())
}

fn world_tools() -> Tools {
    let text_type = json!({"type": "string"});
    let integer = json!({"type": "integer"});
    let mut tools = Tools::new();
    tool(
        &mut tools,
        "web_search",
        "Search the web. Returns titles, URLs and snippets.",
        json!({"query": text_type}),
        &["query"],
        3000,
        |_, _, a| Ok(fixtures::search(&text(a, "query"))),
    );
    tool(
        &mut tools,
        "fetch_page",
        "Fetch a web page's text by URL.",
        json!({"url": text_type}),
        &["url"],
        2500,
        |_, _, a| Ok(fixtures::page(&text(a, "url"))),
    );
    tool(
        &mut tools,
        "reading_shelf",
        "Read the user's reading shelf, five books per page.",
        json!({"page": integer}),
        &["page"],
        4000,
        |_, _, a| Ok(fixtures::shelf_page(num(a, "page"))),
    );
    tool(
        &mut tools,
        "search_restaurants",
        "Find restaurants with availability.",
        json!({"area": text_type, "cuisine": text_type, "date": text_type, "party_size": integer}),
        &[],
        2000,
        |_, _, _| Ok(gojson::encode(&fixtures::RESTAURANTS)),
    );
    tool(
        &mut tools,
        "book_table",
        "Book a restaurant table. This makes a real booking.",
        json!({"date": text_type, "party_size": integer, "restaurant": text_type, "time": text_type}),
        &["restaurant", "date", "time", "party_size"],
        2000,
        |w, _, a| Ok(w.book(a)),
    );
    tool(
        &mut tools,
        "cancel_booking",
        "Cancel a restaurant booking by its confirmation code.",
        json!({"confirmation": text_type}),
        &["confirmation"],
        1000,
        |w, _, a| w.cancel(a),
    );
    tool(
        &mut tools,
        "exchange_rate",
        "Get the current exchange rate between two currencies.",
        json!({"base": text_type, "quote": text_type}),
        &["base", "quote"],
        1000,
        |_, _, a| match format!(
            "{}/{}",
            text(a, "base").to_uppercase(),
            text(a, "quote").to_uppercase()
        )
        .as_str()
        {
            "USD/AUD" => Ok(fixtures::rate("USD", "AUD", fixtures::USD_AUD)),
            "AUD/USD" => Ok(fixtures::rate("AUD", "USD", 1.0 / fixtures::USD_AUD)),
            "EUR/USD" => Ok(fixtures::rate("EUR", "USD", EUR_USD)),
            "USD/EUR" => Ok(fixtures::rate("USD", "EUR", 1.0 / EUR_USD)),
            _ => Err("only USD, AUD and EUR are available".into()),
        },
    );
    tool(
        &mut tools,
        "export_photos",
        "Export the user's photo library for a year to a destination drive. Takes about a minute.",
        json!({"destination": text_type, "year": integer}),
        &["year"],
        60_000,
        |_, _, a| {
            Ok(gojson::encode(
                &json!({"destination": text(a, "destination"), "exported": fixtures::PHOTOS_EXPORTED, "skipped_duplicates": 12, "year": num(a, "year")}),
            ))
        },
    );
    tool(
        &mut tools,
        "list_files",
        "List files in a project directory.",
        json!({"path": text_type}),
        &[],
        200,
        |w, _, _| {
            let mut names = Vec::new();
            for entry in fs::read_dir(&w.project).map_err(|err| err.to_string())? {
                names.push(
                    entry
                        .map_err(|err| err.to_string())?
                        .file_name()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            names.sort();
            Ok(gojson::encode(&names))
        },
    );
    tool(
        &mut tools,
        "read_file",
        "Read a file.",
        json!({"path": text_type}),
        &["path"],
        200,
        |w, _, a| fs::read_to_string(w.inside(&text(a, "path"))?).map_err(|err| err.to_string()),
    );
    tool(
        &mut tools,
        "write_file",
        "Write a file, replacing its contents.",
        json!({"content": text_type, "path": text_type}),
        &["path", "content"],
        200,
        |w, _, a| {
            write_private(&w.inside(&text(a, "path"))?, &text(a, "content"))
                .map_err(|err| err.to_string())?;
            Ok("written".into())
        },
    );
    tool(
        &mut tools,
        "run_tests",
        "Run the project's unit tests.",
        json!({"path": text_type}),
        &[],
        0,
        |w, _, _| {
            let (code, output) = sandboxed_tests(&w.project);
            Ok(gojson::encode(
                &json!({"exit_code": code, "output": output}),
            ))
        },
    );
    tools
}

/// Runs the project's tests with no network and no writes outside the project.
fn sandboxed_tests(dir: &Path) -> (i32, String) {
    let profile = format!(
        r#"(version 1)(allow default)(deny network*)(deny file-write* (subpath "/Users"))(allow file-write* (subpath {:?}))"#,
        dir.to_string_lossy()
    );
    let run = || -> std::io::Result<(i32, String)> {
        let (mut reader, writer) = std::io::pipe()?;
        let mut child = Command::new("sandbox-exec")
            .args([
                "-p", &profile, "python3", "-I", "-m", "unittest", "discover", "-s",
            ])
            .arg(dir)
            .arg("-t")
            .arg(dir)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .spawn()?;
        let output = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = reader.read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill()?;
                break child.wait()?;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        Ok((
            status.code().unwrap_or(-1),
            output.join().unwrap_or_default(),
        ))
    };
    match run() {
        Ok((code, text)) => {
            let mut from = text.len().saturating_sub(3000);
            while !text.is_char_boundary(from) {
                from += 1;
            }
            (code, text[from..].to_owned())
        }
        Err(err) => (-1, err.to_string()),
    }
}
