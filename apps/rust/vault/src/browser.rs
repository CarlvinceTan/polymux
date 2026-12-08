//! Go's browser.go and passkey.go: fills a page and drives a virtual authenticator in
//! a loopback Chromium over its debugging protocol. Browser failures are fixed text,
//! since Chromium may echo the secret-bearing arguments.

use crate::{Error, Item, Store, origin};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
    time::{Instant, timeout_at},
};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MESSAGE_LIMIT: usize = 2 << 20;

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Binding {
    pub field: String,
    pub selector: String,
}

/// What a fill needs from the vault before it talks to the browser.
#[derive(Debug)]
pub struct FillPlan {
    pub id: String,
    pub origin: String,
    pub bindings: Vec<Binding>,
    pub endpoint: String,
}

/// What a passkey ceremony needs from the vault before it talks to the browser.
#[derive(Debug)]
pub struct PasskeyPlan {
    pub item: Item,
    pub origin: String,
    pub endpoint: String,
}

const NO_BROWSER: Error = Error::Browser("configure Chromium using vault_manage operation=browser");

impl Store {
    /// The first half of Go's `Fill`: the entry, its origin and the bindings.
    pub fn fill_plan(&mut self, id: &str, mut bindings: Vec<Binding>) -> Result<FillPlan, Error> {
        let item = self.get(id)?;
        let origin = origin(&item.url)
            .map_err(|_| Error::Browser("save a website before filling this entry"))?;
        if bindings.is_empty() {
            if !item.field("password").is_empty() {
                bindings.push(Binding {
                    field: "password".into(),
                    selector: r#"input[type="password"]"#.into(),
                });
            } else if !item.field("totp").is_empty() {
                bindings.push(Binding {
                    field: "totp".into(),
                    selector: r#"input[autocomplete="one-time-code"]"#.into(),
                });
            }
            if !item.field("username").is_empty() {
                bindings.push(Binding {
                    field: "username".into(),
                    selector: r#"input[autocomplete="username"],input[type="email"],input[name="username"]"#
                        .into(),
                });
            }
        }
        if bindings.is_empty() || bindings.len() > 16 {
            return Err(Error::Invalid);
        }
        if bindings
            .iter()
            .any(|binding| binding.selector.is_empty() || binding.selector.len() > 512)
        {
            return Err(Error::Invalid);
        }
        let endpoint = self.browser()?;
        if endpoint.is_empty() {
            return Err(NO_BROWSER);
        }
        Ok(FillPlan {
            id: id.to_owned(),
            origin,
            bindings,
            endpoint,
        })
    }

    /// The first half of Go's `Passkey`.
    pub fn passkey_plan(&mut self, id: &str) -> Result<PasskeyPlan, Error> {
        let item = self.get(id)?;
        if item.kind != "passkey" || crate::item::passkey(&item).is_err() {
            return Err(Error::Invalid);
        }
        let origin = origin(&item.url)?;
        let endpoint = self.browser()?;
        if endpoint.is_empty() {
            return Err(NO_BROWSER);
        }
        Ok(PasskeyPlan {
            item,
            origin,
            endpoint,
        })
    }

    /// Go's `saveCounter`: keeps the larger sign count, unless the key changed.
    pub fn save_counter(&mut self, original: &Item, count: u32) -> Result<(), Error> {
        let mut current = self.get(&original.id)?;
        if current.field("credentialID") != original.field("credentialID")
            || current.field("privateKey") != original.field("privateKey")
        {
            return Err(Error::Conflict);
        }
        let previous: u32 = current.field("signCount").parse().unwrap_or(0);
        if count <= previous {
            return Ok(());
        }
        current
            .fields
            .get_or_insert_default()
            .insert("signCount".into(), count.to_string());
        self.save(current)?;
        Ok(())
    }
}

/// Go's `endpoint`: an HTTP loopback address with a port and no path.
fn endpoint(raw: &str) -> Result<reqwest::Url, Error> {
    let url = reqwest::Url::parse(raw)
        .ok()
        .filter(|url| {
            url.scheme() == "http"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .ok_or(Error::Browser("use a loopback Chromium debugging address"))?;
    let host = url.host_str().unwrap_or_default();
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let local = host == "localhost"
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback());
    // The parser drops a port that is the scheme's default, so look for one in the text.
    let explicit = raw
        .strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .and_then(|authority| authority.rsplit_once(':'))
        .is_some_and(|(_, port)| {
            !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
        });
    if !local || !(url.port().is_some() || explicit) || !matches!(url.path(), "" | "/") {
        return Err(Error::Browser(
            "use a loopback Chromium debugging address with a port",
        ));
    }
    Ok(url)
}

fn authority(url: &reqwest::Url) -> String {
    format!(
        "{}:{}",
        url.host_str().unwrap_or_default(),
        url.port_or_known_default().unwrap_or(0)
    )
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Target {
    id: String,
    r#type: String,
    url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    socket: String,
}

/// A client WebSocket: just the handshake and text messages Chromium needs.
struct Socket {
    stream: TcpStream,
}

impl Socket {
    async fn open(url: &reqwest::Url) -> Result<Self, Error> {
        const FAILED: Error = Error::Browser("could not connect to the Chromium page");
        let stream = timeout_at(
            Instant::now() + Duration::from_secs(5),
            TcpStream::connect(authority(url)),
        )
        .await
        .map_err(|_| FAILED)?
        .map_err(|_| FAILED)?;
        let mut socket = Self { stream };
        let mut nonce = [0u8; 16];
        SystemRandom::new().fill(&mut nonce).map_err(|_| FAILED)?;
        let key = STANDARD.encode(nonce);
        let mut path = url.path().to_owned();
        if let Some(query) = url.query() {
            path = format!("{path}?{query}");
        }
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            authority(url)
        );
        let handshake = async {
            socket.stream.write_all(request.as_bytes()).await?;
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if head.len() > 16 << 10 {
                    return Err(std::io::ErrorKind::InvalidData.into());
                }
                socket.stream.read_exact(&mut byte).await?;
                head.push(byte[0]);
            }
            Ok::<_, std::io::Error>(String::from_utf8_lossy(&head).into_owned())
        };
        let head = timeout_at(Instant::now() + Duration::from_secs(5), handshake)
            .await
            .map_err(|_| FAILED)?
            .map_err(|_| FAILED)?;
        let accept = STANDARD.encode(digest::digest(
            &digest::SHA1_FOR_LEGACY_USE_ONLY,
            format!("{key}{GUID}").as_bytes(),
        ));
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap_or_default();
        let granted = lines.any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("sec-websocket-accept") && value.trim() == accept
            })
        });
        if !status.split(' ').nth(1).is_some_and(|code| code == "101") || !granted {
            return Err(FAILED);
        }
        Ok(socket)
    }

    async fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
        let mut frame = vec![0x80 | opcode];
        match payload.len() {
            len if len < 126 => frame.push(0x80 | len as u8),
            len if len <= u16::MAX as usize => {
                frame.push(0x80 | 126);
                frame.extend((len as u16).to_be_bytes());
            }
            len => {
                frame.push(0x80 | 127);
                frame.extend((len as u64).to_be_bytes());
            }
        }
        let mut mask = [0u8; 4];
        SystemRandom::new()
            .fill(&mut mask)
            .map_err(|_| std::io::Error::other("no randomness"))?;
        frame.extend(mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(n, byte)| byte ^ mask[n % 4]),
        );
        self.stream.write_all(&frame).await
    }

    async fn read_message(&mut self) -> std::io::Result<String> {
        let mut message = Vec::new();
        loop {
            let mut head = [0u8; 2];
            self.stream.read_exact(&mut head).await?;
            let (last, opcode) = (head[0] & 0x80 != 0, head[0] & 0x0f);
            let len = match head[1] & 0x7f {
                126 => {
                    let mut bytes = [0u8; 2];
                    self.stream.read_exact(&mut bytes).await?;
                    u16::from_be_bytes(bytes) as u64
                }
                127 => {
                    let mut bytes = [0u8; 8];
                    self.stream.read_exact(&mut bytes).await?;
                    u64::from_be_bytes(bytes)
                }
                len => len as u64,
            };
            if len > MESSAGE_LIMIT as u64 || message.len() as u64 + len > MESSAGE_LIMIT as u64 {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            let mut mask = [0u8; 4];
            let masked = head[1] & 0x80 != 0;
            if masked {
                self.stream.read_exact(&mut mask).await?;
            }
            let mut payload = vec![0u8; len as usize];
            self.stream.read_exact(&mut payload).await?;
            if masked {
                for (n, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[n % 4];
                }
            }
            match opcode {
                0x8 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                0x9 => self.write_frame(0xA, &payload).await?,
                0xA => {}
                0x0..=0x2 => {
                    message.extend(payload);
                    if last {
                        return String::from_utf8(message)
                            .map_err(|_| std::io::ErrorKind::InvalidData.into());
                    }
                }
                _ => return Err(std::io::ErrorKind::InvalidData.into()),
            }
        }
    }
}

/// One DevTools connection to a page, with Go's per-call ten second limit inside
/// an overall deadline.
struct Cdp {
    socket: Socket,
    id: i64,
    deadline: Instant,
    cancel: Option<watch::Receiver<bool>>,
}

impl Cdp {
    async fn connect(
        raw: &str,
        origin: &str,
        target: &str,
        deadline: Instant,
        cancel: Option<watch::Receiver<bool>>,
    ) -> Result<Self, Error> {
        let base = endpoint(raw)?;
        let mut listing = base.clone();
        listing.set_path("/json/list");
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| Error::Invalid)?;
        let unavailable =
            Error::Browser("Chromium is unavailable; check the Vault browser connection");
        let discovery = Error::Browser("Chromium discovery failed");
        let mut response = timeout_at(deadline, client.get(listing).send())
            .await
            .map_err(|_| unavailable)?
            .map_err(|_| unavailable)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(discovery);
        }
        let mut body = Vec::new();
        while let Some(chunk) = timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| discovery)?
            .map_err(|_| discovery)?
        {
            body.extend_from_slice(&chunk);
            if body.len() > 1 << 20 {
                return Err(discovery);
            }
        }
        let targets: Vec<Target> = serde_json::from_slice(&body).map_err(|_| discovery)?;
        let mut matches = targets.into_iter().filter(|candidate| {
            origin_of(&candidate.url).is_some_and(|bound| bound == origin)
                && candidate.r#type == "page"
                && (target.is_empty() || candidate.id == target)
        });
        let (Some(page), None) = (matches.next(), matches.next()) else {
            return Err(Error::Browser(
                "open one page at the saved vault origin, or select its exact target ID",
            ));
        };
        let invalid = Error::Browser("Chromium returned an invalid page connection");
        let socket = reqwest::Url::parse(&page.socket)
            .ok()
            .filter(|url| {
                url.scheme() == "ws"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && authority(url) == authority(&base)
            })
            .ok_or(invalid)?;
        let socket = Socket::open(&socket).await?;
        Ok(Self {
            socket,
            id: 0,
            deadline,
            cancel,
        })
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        if Instant::now() >= self.deadline {
            return Err(Error::Browser("Chromium request interrupted"));
        }
        let until = self.deadline.min(Instant::now() + Duration::from_secs(10));
        self.id += 1;
        let id = self.id;
        let sent = json!({"id": id, "method": method, "params": params}).to_string();
        let exchange = async {
            self.socket
                .write_frame(0x1, sent.as_bytes())
                .await
                .map_err(|_| Error::Browser("Chromium request failed"))?;
            loop {
                let text = self
                    .socket
                    .read_message()
                    .await
                    .map_err(|_| Error::Browser("Chromium request interrupted"))?;
                let message: Value = serde_json::from_str(&text)
                    .map_err(|_| Error::Browser("Chromium request interrupted"))?;
                if message["id"].as_i64() != Some(id) {
                    continue;
                }
                // Browser errors and events may echo the secret-bearing arguments.
                if message.get("error").is_some() {
                    return Err(Error::Browser("Chromium rejected the vault operation"));
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
        };
        let interrupted = Error::Browser("Chromium request interrupted");
        let cancelled = async {
            match self.cancel.as_mut() {
                Some(cancel) => stopped(cancel).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            result = timeout_at(until, exchange) => result.map_err(|_| interrupted)?,
            () = cancelled => Err(interrupted),
        }
    }
}

/// Resolves once the server is stopping; a dropped sender never stops anything.
async fn stopped(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|stopping| *stopping).await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn origin_of(url: &str) -> Option<String> {
    origin(url).ok()
}

fn invalid() -> Error {
    Error::Browser("invalid Chromium response")
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, Error> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(invalid()),
    }
}

fn number(value: &Value, key: &str) -> Result<i64, Error> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(number) => number.as_i64().ok_or_else(invalid),
    }
}

/// The reference driver's native setters run in an isolated world, with an origin check at the moment of use.
const FILL_FUNCTION: &str = r#"function(origin, bindings) {
  if (this.location.origin !== origin) return -1;
  const view = this.defaultView;
  const targets = bindings.map(binding => {
    const element = [...this.querySelectorAll(binding.selector)].find(element =>
      (element instanceof view.HTMLInputElement || element instanceof view.HTMLTextAreaElement) &&
      !element.disabled && !element.readOnly && element.type !== 'hidden' && element.getClientRects().length);
    return {element, value: binding.value};
  });
  if (targets.some(target => !target.element)) return -1;
  for (const {element, value} of targets) {
    const prototype = element instanceof view.HTMLTextAreaElement ? view.HTMLTextAreaElement.prototype : view.HTMLInputElement.prototype;
    Object.getOwnPropertyDescriptor(prototype, 'value').set.call(element, value);
    element.dispatchEvent(new view.Event('input', {bubbles: true}));
    element.dispatchEvent(new view.Event('change', {bubbles: true}));
  }
  return targets.length;
}"#;

/// The second half of Go's `Fill`: types the values into the page. `values` runs
/// once the page is known to be ready, so a recovery code is spent only then.
pub async fn fill(
    plan: &FillPlan,
    target: &str,
    values: impl FnOnce(&str, &[&str]) -> Result<HashMap<String, String>, Error>,
) -> Result<usize, Error> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut cdp = Cdp::connect(&plan.endpoint, &plan.origin, target, deadline, None).await?;
    let tree = cdp.call("Page.getFrameTree", json!({})).await?;
    let frame = tree
        .get("frameTree")
        .and_then(|tree| tree.get("frame"))
        .map_or(Ok(""), |frame| text(frame, "id"))?;
    let world = cdp
        .call(
            "Page.createIsolatedWorld",
            json!({"frameId": frame, "worldName": "Polymux vault"}),
        )
        .await?;
    let context = number(&world, "executionContextId")?;
    let document = cdp
        .call(
            "Runtime.evaluate",
            json!({"expression": "document", "contextId": context, "silent": true}),
        )
        .await?;
    let object = document
        .get("result")
        .map_or(Ok(""), |result| text(result, "objectId"))?;
    if object.is_empty() {
        return Err(Error::Browser("the page changed before filling"));
    }
    let fields: Vec<&str> = plan
        .bindings
        .iter()
        .map(|binding| binding.field.as_str())
        .collect();
    let values = values(&plan.origin, &fields)?;
    let arguments: Vec<Value> = plan
        .bindings
        .iter()
        .map(|binding| {
            json!({
                "selector": binding.selector,
                "value": values.get(&binding.field).cloned().unwrap_or_default(),
            })
        })
        .collect();
    let result = cdp
        .call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object, "functionDeclaration": FILL_FUNCTION,
                "arguments": [{"value": plan.origin}, {"value": arguments}],
                "returnByValue": true, "silent": true,
            }),
        )
        .await?;
    let filled = result
        .get("result")
        .map_or(Ok(0), |result| number(result, "value"))?;
    if result.get("exceptionDetails").is_some() || filled != plan.bindings.len() as i64 {
        return Err(Error::Browser(
            "the page changed or a visible field was unavailable; inspect the form before retrying",
        ));
    }
    Ok(plan.bindings.len())
}

/// The second half of Go's `Passkey`: keeps a virtual authenticator holding the
/// credential until the page uses it, two minutes pass or `cancel` fires. `ready`
/// runs once the credential is in place; `save` records a larger sign count.
pub async fn passkey(
    plan: PasskeyPlan,
    target: &str,
    ready: impl FnOnce(),
    cancel: watch::Receiver<bool>,
    save: impl Fn(&Item, u32) -> Result<(), Error>,
) -> Result<(), Error> {
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut cdp = Cdp::connect(
        &plan.endpoint,
        &plan.origin,
        target,
        deadline,
        Some(cancel.clone()),
    )
    .await?;
    ceremony(&mut cdp, &plan, ready, deadline, cancel, save).await
}

async fn ceremony(
    cdp: &mut Cdp,
    plan: &PasskeyPlan,
    ready: impl FnOnce(),
    deadline: Instant,
    mut cancel: watch::Receiver<bool>,
    save: impl Fn(&Item, u32) -> Result<(), Error>,
) -> Result<(), Error> {
    cdp.call("WebAuthn.enable", json!({"enableUI": false}))
        .await?;
    let created = cdp
        .call(
            "WebAuthn.addVirtualAuthenticator",
            json!({"options": {
                "automaticPresenceSimulation": true, "ctap2Version": "ctap2_1",
                "hasResidentKey": true, "hasUserVerification": true,
                "isUserVerified": true, "protocol": "ctap2", "transport": "internal",
            }}),
        )
        .await?;
    let authenticator = text(&created, "authenticatorId")?.to_owned();
    if authenticator.is_empty() {
        return Err(Error::Browser("Chromium did not create an authenticator"));
    }
    let outcome = serve(
        cdp,
        plan,
        &authenticator,
        ready,
        deadline,
        &mut cancel,
        save,
    )
    .await;
    cdp.deadline = Instant::now() + Duration::from_secs(1);
    cdp.cancel = None;
    let _ = cdp
        .call(
            "WebAuthn.removeVirtualAuthenticator",
            json!({"authenticatorId": authenticator}),
        )
        .await;
    outcome
}

async fn serve(
    cdp: &mut Cdp,
    plan: &PasskeyPlan,
    authenticator: &str,
    ready: impl FnOnce(),
    deadline: Instant,
    cancel: &mut watch::Receiver<bool>,
    save: impl Fn(&Item, u32) -> Result<(), Error>,
) -> Result<(), Error> {
    let item = &plan.item;
    let decode = |name: &str| {
        URL_SAFE_NO_PAD
            .decode(
                item.field(name)
                    .replace('+', "-")
                    .replace('/', "_")
                    .trim_end_matches('='),
            )
            .unwrap_or_default()
    };
    let pem = item.field("privateKey").trim();
    let body: String = pem
        .strip_prefix("-----BEGIN PRIVATE KEY-----")
        .and_then(|rest| rest.strip_suffix("-----END PRIVATE KEY-----"))
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let key = STANDARD.decode(&body).unwrap_or_default();
    let count: u32 = item.field("signCount").parse().unwrap_or(0);
    let credential_id = STANDARD.encode(decode("credentialID"));
    cdp.call(
        "WebAuthn.addCredential",
        json!({"authenticatorId": authenticator, "credential": {
            "credentialId": credential_id, "isResidentCredential": true,
            "privateKey": STANDARD.encode(&key), "rpId": item.field("rpID"),
            "signCount": count, "userHandle": STANDARD.encode(decode("userHandle")),
        }}),
    )
    .await?;
    ready();
    let expired = Error::Browser("passkey use expired or was canceled");
    let mut ticker = tokio::time::interval_at(
        Instant::now() + Duration::from_millis(500),
        Duration::from_millis(500),
    );
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => return Err(expired),
            () = stopped(cancel) => return Err(expired),
            _ = ticker.tick() => {}
        }
        let reply = cdp
            .call(
                "WebAuthn.getCredentials",
                json!({"authenticatorId": authenticator}),
            )
            .await?;
        let listed = match reply.get("credentials") {
            None | Some(Value::Null) => &Vec::new(),
            Some(Value::Array(listed)) => listed,
            Some(_) => return Err(invalid()),
        };
        for current in listed {
            let signed = number(current, "signCount")?;
            if text(current, "credentialId")? == credential_id && signed > i64::from(count) {
                return save(item, signed as u32);
            }
        }
    }
}
