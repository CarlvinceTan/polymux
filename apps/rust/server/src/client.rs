use crate::{Body, auth::Auth, fail, full, response};
use http_body_util::{BodyExt, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use jiff::{Timestamp, tz::TimeZone};
use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

/// How long a device gets to take a request before it counts as asleep.
const DELIVERY: Duration = Duration::from_secs(5);
// A dropped network can leave a stream looking open, so presence also needs a
// recent check-in.
const PRESENCE: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub(crate) struct Clients {
    hub: Arc<Mutex<Hub>>,
}

#[derive(Default)]
struct Hub {
    states: HashMap<String, ClientState>,
    // When each device last reported or called in, and the call streams it
    // holds open: Go's clientDevice.seen and .streams, whose pair decides
    // whether the device counts as online.
    seen: HashMap<String, Instant>,
    streams: HashMap<String, Vec<mpsc::Sender<ClientRequest>>>,
    // One lock per device, so a Mac's computer-control calls run in order.
    locks: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    // Device calls waiting for an answer, keyed by request id.
    calls: HashMap<String, Pending>,
    last: String,
}

/// A call the server has relayed and is waiting on, Go's `clientCall`.
struct Pending {
    device: String,
    // Taken by the first answer, while the call stays findable until its
    // caller returns, as Go's buffered result channel does.
    done: Option<oneshot::Sender<ClientAnswer>>,
}

impl Hub {
    /// Go's `clientDevice.present`: the app is listening and checked in
    /// recently.
    fn present(&self, id: &str) -> bool {
        self.streams
            .get(id)
            .is_some_and(|streams| !streams.is_empty())
            && self
                .seen
                .get(id)
                .is_some_and(|seen| seen.elapsed() < PRESENCE)
    }

    /// Whether a device reported allowing a capability.
    fn allows(&self, id: &str, capability: &str) -> bool {
        self.states
            .get(id)
            .is_some_and(|state| state.capabilities.iter().any(|cap| cap == capability))
    }
}

// One open call stream, Go's attach/detach pair. The stream leaves the device
// when this drops, which is when the client hangs up.
pub(crate) struct Attached {
    hub: Arc<Mutex<Hub>>,
    id: String,
    stream: mpsc::Sender<ClientRequest>,
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut hub = self.hub.lock().unwrap();
        if let Some(streams) = hub.streams.get_mut(&self.id) {
            streams.retain(|stream| !stream.same_channel(&self.stream));
            if streams.is_empty() {
                hub.streams.remove(&self.id);
            }
        }
    }
}

/// Go's `contract.ClientRequest`: one call relayed to a device.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientRequest {
    pub(crate) id: String,
    pub(crate) capability: String,
    pub(crate) input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at: Option<i64>,
}

/// Go's `contract.ClientResult`: what a device answers a call with.
#[derive(Debug, Default)]
pub(crate) struct ClientAnswer {
    pub(crate) output: Option<String>,
    pub(crate) error: Option<String>,
    // A device's screenshots are accepted with the answer, but the Octet
    // worker carries tool results as text only, so they stop here.
    #[allow(dead_code)]
    pub(crate) images: Vec<ClientImage>,
}

/// One picture a device answer carried.
#[derive(Debug)]
pub(crate) struct ClientImage {
    #[allow(dead_code)]
    pub(crate) data: String,
    #[allow(dead_code)]
    pub(crate) mime_type: String,
}

#[derive(Clone, Default, Serialize)]
struct ClientState {
    platform: String,
    timezone: String,
    capabilities: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    permissions: Vec<String>,
}

impl<'de> Deserialize<'de> for ClientState {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = ClientState;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a client report object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<ClientState, M::Error> {
                let mut state = ClientState::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.to_ascii_lowercase().replace('ſ', "s").as_str() {
                        "timezone" => {
                            if let Some(value) = map.next_value()? {
                                state.timezone = value;
                            }
                        }
                        "platform" => {
                            if let Some(value) = map.next_value()? {
                                state.platform = value;
                            }
                        }
                        "capabilities" => state.capabilities = read_list(&mut map)?,
                        "permissions" => state.permissions = read_list(&mut map)?,
                        _ => {
                            return Err(M::Error::unknown_field(
                                &key,
                                &["platform", "timezone", "capabilities", "permissions"],
                            ));
                        }
                    }
                }
                Ok(state)
            }
        }
        decoder.deserialize_map(Fields)
    }
}

fn read_list<'de, M: MapAccess<'de>>(map: &mut M) -> Result<Vec<String>, M::Error> {
    Ok(map
        .next_value::<Option<Vec<Option<String>>>>()?
        .unwrap_or_default()
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect())
}

impl ClientState {
    fn validate(&mut self) -> bool {
        let caps = &mut self.capabilities;
        if !matches!(self.platform.as_str(), "ios" | "macos")
            || self.timezone.is_empty()
            || self.timezone.len() > 64
            || zone(&self.timezone).is_none()
            || caps.len() > 8
            || caps.iter().any(|cap| match cap.as_str() {
                "location" | "home" | "alarms" => false,
                "computer" => self.platform != "macos",
                _ => true,
            })
            || self.permissions.len() > 2
            || self
                .permissions
                .iter()
                .any(|p| !matches!(p.as_str(), "accessibility" | "screenRecording"))
        {
            return false;
        }
        caps.sort_unstable();
        caps.dedup();
        self.permissions.sort_unstable();
        self.permissions.dedup();
        true
    }
}

fn zone(name: &str) -> Option<TimeZone> {
    match name {
        "Local" => Some(TimeZone::system()),
        "UTC" => Some(TimeZone::UTC),
        _ => {
            let tz = TimeZone::get(name).ok()?;
            (tz.iana_name() == Some(name)).then_some(tz)
        }
    }
}

impl Clients {
    pub(crate) async fn report(&self, id: &str, req: Request<Incoming>) -> Response<Body> {
        if req.method() != Method::PUT {
            let mut reply = response(
                StatusCode::METHOD_NOT_ALLOWED,
                "text/plain; charset=utf-8",
                full("Method Not Allowed\n"),
            );
            reply
                .headers_mut()
                .insert(header::ALLOW, header::HeaderValue::from_static("PUT"));
            return reply;
        }
        if ["origin", "sec-fetch-site"].iter().any(|key| {
            req.headers()
                .get(*key)
                .is_some_and(|value| !value.is_empty())
        }) {
            return fail(
                StatusCode::FORBIDDEN,
                "native_only",
                "Use the Polymux app to manage settings and speech.",
            );
        }
        let invalid = |message| fail(StatusCode::BAD_REQUEST, "invalid_request", message);
        let Ok(body) = Limited::new(req.into_body(), 1 << 20).collect().await else {
            return invalid("Invalid JSON request.");
        };
        let bytes = body.to_bytes();
        let mut decoder = serde_json::Deserializer::from_slice(&bytes);
        let Ok(state) = Option::<ClientState>::deserialize(&mut decoder) else {
            return invalid("Invalid JSON request.");
        };
        if decoder.end().is_err() {
            return invalid("Expected one JSON object.");
        }
        let mut state = state.unwrap_or_default();
        if !state.validate() {
            return fail(
                StatusCode::BAD_REQUEST,
                "client",
                "Report a platform, an IANA timezone and known connections.",
            );
        }
        let body = polymux_settings::to_json(&state).expect("serializable client report");
        self.remember(id, state);
        response(
            StatusCode::OK,
            "application/json",
            full(format!("{body}\n")),
        )
    }

    fn remember(&self, id: &str, state: ClientState) {
        let mut hub = self.hub.lock().unwrap();
        hub.states.insert(id.to_owned(), state);
        hub.seen.insert(id.to_owned(), Instant::now());
        if hub.last.is_empty() {
            hub.last = id.to_owned();
        }
    }

    // answer delivers a device's result to the call waiting for it. Only the
    // device the request went to may answer, as Go's clientHub.answer checks.
    pub(crate) fn answer(&self, device: &str, request: &str, answer: ClientAnswer) -> bool {
        let mut hub = self.hub.lock().unwrap();
        let Some(call) = hub.calls.get_mut(request) else {
            return false;
        };
        if call.device != device {
            return false;
        }
        // A repeated answer finds the call still recorded and is dropped.
        if let Some(done) = call.done.take() {
            let _ = done.send(answer);
        }
        true
    }

    // attach opens a call stream for a device that has reported itself, Go's
    // hub.attach; the stream keeps the device online until it ends.
    pub(crate) fn attach(&self, id: &str) -> Option<(Attached, mpsc::Receiver<ClientRequest>)> {
        let mut hub = self.hub.lock().unwrap();
        if !hub.states.contains_key(id) {
            return None;
        }
        // Go buffers eight requests per stream; a ninth waits for it to shrink.
        let (stream, calls) = mpsc::channel(8);
        hub.streams
            .entry(id.to_owned())
            .or_default()
            .push(stream.clone());
        let attached = Attached {
            hub: self.hub.clone(),
            id: id.to_owned(),
            stream,
        };
        Some((attached, calls))
    }

    // online lists devices holding a stream that checked in within Go's
    // thirty-second presence window.
    pub(crate) fn online(&self) -> Vec<String> {
        let hub = self.hub.lock().unwrap();
        hub.states
            .keys()
            .filter(|id| hub.present(id))
            .cloned()
            .collect()
    }

    // forget drops a revoked device, mirroring Go's clientHub.forget.
    pub(crate) fn forget(&self, id: &str) {
        let mut hub = self.hub.lock().unwrap();
        hub.states.remove(id);
        hub.seen.remove(id);
        hub.streams.remove(id);
        if hub.last == id {
            hub.last = String::new();
        }
    }

    /// Everything any device reported allowing, in Go's order. A device that
    /// has gone offline still counts, as in Go, so its tools stay declared.
    pub(crate) fn allowed(&self) -> Vec<String> {
        let hub = self.hub.lock().unwrap();
        ["location", "home", "alarms", "computer"]
            .into_iter()
            .filter(|capability| {
                hub.states
                    .values()
                    .any(|state| state.capabilities.iter().any(|cap| cap == capability))
            })
            .map(str::to_owned)
            .collect()
    }

    /// Whether a device reported allowing a capability.
    pub(crate) fn allows(&self, id: &str, capability: &str) -> bool {
        self.hub.lock().unwrap().allows(id, capability)
    }

    /// The platform a device reported, for the tool answer's source.
    pub(crate) fn platform(&self, id: &str) -> String {
        let hub = self.hub.lock().unwrap();
        hub.states
            .get(id)
            .map(|state| state.platform.clone())
            .unwrap_or_default()
    }

    /// Go's `clientHub.pick`: the device the user sent from, then the most
    /// recently seen connected one. Location and computer control never fall
    /// back, since each must act on the device it was aimed at.
    pub(crate) fn pick(
        &self,
        preferred: &str,
        capability: &str,
    ) -> std::result::Result<String, String> {
        let hub = self.hub.lock().unwrap();
        let ready = |id: &str| hub.present(id) && hub.allows(id, capability);
        if ready(preferred) {
            return Ok(preferred.to_owned());
        }
        if hub.states.contains_key(preferred)
            && (capability == "location" || capability == "computer")
        {
            if !hub.allows(preferred, capability) {
                return Err(format!(
                    "that device hasn't allowed {capability}; ask its user to turn it on under Settings > Connections on it"
                ));
            }
            return Err("that device isn't connected; ask its user to open Polymux on it".into());
        }
        if capability == "computer" {
            return Err(
                "name the device to control; computer control never falls back to another one"
                    .into(),
            );
        }
        let best = hub
            .states
            .keys()
            .filter(|id| ready(id))
            .max_by_key(|id| hub.seen.get(*id).copied());
        match best {
            Some(id) => Ok(id.clone()),
            None => Err(format!(
                "no connected device has {capability} allowed; ask the user to open Polymux on a device and turn on {capability} under Settings > Connections"
            )),
        }
    }

    /// Go's `clientHub.call`: relay one call to a device and wait for its
    /// answer, giving up when the device is away or too slow.
    pub(crate) async fn invoke(
        &self,
        device: &str,
        capability: &str,
        args: &str,
        timeout: Duration,
    ) -> std::result::Result<ClientAnswer, String> {
        // A click and the typing after it must not race.
        let _serialized = if capability == "computer" {
            Some(self.lock(device).lock_owned().await)
        } else {
            None
        };
        let id = new_id();
        let (stream, done) = {
            let mut hub = self.hub.lock().unwrap();
            let stream = if hub.present(device) {
                hub.streams
                    .get(device)
                    .and_then(|streams| streams.last())
                    .cloned()
            } else {
                None
            };
            let Some(stream) = stream else {
                return Err("the device is not connected".into());
            };
            let (sender, answer) = oneshot::channel();
            hub.calls.insert(
                id.clone(),
                Pending {
                    device: device.to_owned(),
                    done: Some(sender),
                },
            );
            (stream, answer)
        };
        // A device that wakes late must not run what the server has given up on.
        let expiring = (DELIVERY + timeout).as_millis() as i64;
        let request = ClientRequest {
            id: id.clone(),
            capability: capability.to_owned(),
            input: args.to_owned(),
            expires_at: Some(Timestamp::now().as_millisecond() + expiring),
        };
        let _waiter = Waiter {
            hub: self.hub.clone(),
            id,
        };
        let taken = tokio::time::timeout(DELIVERY, stream.send(request)).await;
        if !matches!(taken, Ok(Ok(()))) {
            return Err("the device did not take the request; it may be asleep or offline".into());
        }
        match tokio::time::timeout(timeout, done).await {
            Ok(Ok(answer)) => Ok(answer),
            _ => Err("the device did not answer in time; it may be asleep or offline".into()),
        }
    }

    /// The lock that serializes a device's computer-control calls.
    fn lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut hub = self.hub.lock().unwrap();
        Arc::clone(hub.locks.entry(id.to_owned()).or_default())
    }

    pub(crate) fn touch(&self, id: &str) {
        let mut hub = self.hub.lock().unwrap();
        if hub.states.contains_key(id) {
            hub.seen.insert(id.to_owned(), Instant::now());
            hub.last = id.to_owned();
        }
    }

    /// Go's `userZone`: the given device's zone for a message turn, else the
    /// last device the user used.
    pub(crate) fn zone(&self, source: &str, message: bool) -> String {
        let hub = self.hub.lock().unwrap();
        if message && let Some(state) = hub.states.get(source) {
            return state.timezone.clone();
        }
        hub.states
            .get(&hub.last)
            .map(|state| state.timezone.clone())
            .unwrap_or_default()
    }

    pub(crate) fn context(&self, source: &str, auth: Option<&Auth>) -> Option<String> {
        self.context_at(source, auth, Timestamp::now())
    }

    fn context_at(&self, source: &str, auth: Option<&Auth>, now: Timestamp) -> Option<String> {
        let (id, state, lead) = {
            let hub = self.hub.lock().unwrap();
            if let Some(state) = hub.states.get(source) {
                (source.to_owned(), state.clone(), "The user sent this from")
            } else {
                (
                    hub.last.clone(),
                    hub.states.get(&hub.last)?.clone(),
                    "No user device started this turn; the user last used",
                )
            }
        };
        let name = auth
            .and_then(|auth| auth.device_name(&id))
            .unwrap_or_else(|| "this device".into());
        let quoted = serde_json::to_string(&name).ok()?;
        let local = now.to_zoned_datetime(zone(&state.timezone)?);
        let time = format!(
            "{} {} {}",
            local.strftime("%A"),
            local.day(),
            local.strftime("%B %Y %H:%M %:z")
        );
        let platform = if state.platform == "ios" {
            "iOS"
        } else {
            "macOS"
        };
        let allowed = if state.capabilities.is_empty() {
            "none".to_owned()
        } else {
            state.capabilities.join(", ")
        };
        Some(format!(
            "{lead} {quoted} ({platform}). Local time there: {time} ({}). Use this device's timezone for times and schedules; its location is where the user is. Connections allowed on it: {allowed}.",
            state.timezone,
        ))
    }
}

/// Drops a call's waiter when its caller returns, whatever the outcome.
struct Waiter {
    hub: Arc<Mutex<Hub>>,
    id: String,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        self.hub.lock().unwrap().calls.remove(&self.id);
    }
}

/// How long a device gets to answer a capability's request: driving a Mac can
/// mean launching an app or waiting on a page, so it gets longer than a sensor
/// read.
pub(crate) fn timeout(capability: &str) -> Duration {
    if capability == "computer" {
        Duration::from_secs(180)
    } else {
        Duration::from_secs(30)
    }
}

/// Go's `ID`: sixteen random bytes in hex.
fn new_id() -> String {
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .expect("system randomness");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_wins_and_checkins_do_not_change_last_used() {
        let clients = Clients::default();
        let winter = "2026-07-01T23:04:00Z".parse().unwrap();
        let summer = "2026-01-01T23:04:00Z".parse().unwrap();
        assert_eq!(clients.context_at("x", None, winter), None);
        for (id, platform, timezone) in [("a", "ios", "UTC"), ("b", "macos", "Australia/Sydney")] {
            let mut state = ClientState {
                platform: platform.into(),
                timezone: timezone.into(),
                ..Default::default()
            };
            assert!(state.validate());
            clients.remember(id, state);
        }
        let input = |id, now| clients.context_at(id, None, now).unwrap();
        assert!(input("unreported", winter).starts_with(
            "No user device started this turn; the user last used \"this device\" (iOS)."
        ));
        assert!(input("b", winter).contains("The user sent this from \"this device\" (macOS). Local time there: Thursday 2 July 2026 09:04 +10:00 (Australia/Sydney)."));
        clients.touch("b");
        clients.touch("unreported");
        let updated = ClientState {
            platform: "ios".into(),
            timezone: "Europe/London".into(),
            ..Default::default()
        };
        clients.remember("a", updated);
        assert!(
            input("unreported", summer)
                .contains("Friday 2 January 2026 10:04 +11:00 (Australia/Sydney).")
        );
        assert!(input("a", summer).contains("(Europe/London)."));
    }

    fn report(clients: &Clients, id: &str, capabilities: &[&str]) {
        let mut state = ClientState {
            platform: "ios".into(),
            timezone: "UTC".into(),
            capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
            ..Default::default()
        };
        assert!(state.validate());
        clients.remember(id, state);
    }

    #[test]
    fn only_a_listening_device_runs_a_connection() {
        let clients = Clients::default();
        report(&clients, "phone", &["home", "location"]);
        assert_eq!(clients.allowed(), ["location", "home"]);
        assert!(clients.allows("phone", "home"));
        assert_eq!(clients.platform("phone"), "ios");
        // Reported but not listening: no call goes to it.
        assert_eq!(clients.online(), Vec::<String>::new());
        assert_eq!(
            clients.pick("phone", "location").unwrap_err(),
            "that device isn't connected; ask its user to open Polymux on it"
        );
        let (_attached, _calls) = clients.attach("phone").expect("a reported device attaches");
        assert_eq!(clients.online(), ["phone"]);
        assert_eq!(clients.pick("phone", "location").expect("ready"), "phone");
        assert_eq!(
            clients.pick("phone", "alarms").unwrap_err(),
            "no connected device has alarms allowed; ask the user to open Polymux on a device and turn on alarms under Settings > Connections"
        );
        assert!(clients.attach("absent").is_none());
    }

    #[tokio::test]
    async fn an_answer_reaches_the_call_waiting_for_it() {
        let clients = Clients::default();
        report(&clients, "phone", &["location"]);
        let (_attached, mut calls) = clients.attach("phone").expect("a reported device attaches");
        let mut sent = String::new();
        let responder = async {
            let call = calls.recv().await.expect("one call frame");
            assert_eq!(call.capability, "location");
            assert_eq!(call.input, "{}");
            assert!(call.expires_at.is_some_and(|at| at > 0));
            // Only the device the call went to may answer it.
            assert!(!clients.answer("other", &call.id, ClientAnswer::default()));
            assert!(clients.answer(
                "phone",
                &call.id,
                ClientAnswer {
                    output: Some("51.5,-0.1".into()),
                    ..Default::default()
                }
            ));
            sent.clone_from(&call.id);
        };
        let ((), answer) = tokio::join!(
            responder,
            clients.invoke("phone", "location", "{}", Duration::from_secs(30))
        );
        assert_eq!(
            answer.expect("the device answered").output.as_deref(),
            Some("51.5,-0.1")
        );
        // The waiter leaves with its caller, so a late answer finds nothing.
        assert!(!clients.answer("phone", &sent, ClientAnswer::default()));
    }

    #[tokio::test]
    async fn a_silent_device_gives_up_after_its_timeout() {
        let clients = Clients::default();
        report(&clients, "phone", &["alarms"]);
        let (_attached, _calls) = clients.attach("phone").expect("a reported device attaches");
        let result = clients
            .invoke("phone", "alarms", "{}", Duration::from_millis(10))
            .await;
        assert_eq!(
            result.unwrap_err(),
            "the device did not answer in time; it may be asleep or offline"
        );
    }
}
