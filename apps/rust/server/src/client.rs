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

#[derive(Default)]
pub(crate) struct Clients {
    hub: Arc<Mutex<Hub>>,
}

#[derive(Default)]
struct Hub {
    states: HashMap<String, ClientState>,
    // When each device last reported or called in, and how many call streams
    // it holds open: Go's clientDevice.seen and .streams, whose pair decides
    // whether the device counts as online.
    seen: HashMap<String, Instant>,
    streams: HashMap<String, usize>,
    last: String,
    // Device calls waiting for an answer, keyed by request id. Dispatch
    // starts to fill this with the device-tool slice; the answer route
    // already looks calls up exactly as Go's hub does.
    calls: HashMap<String, String>,
}

// One open call stream, Go's attach/detach pair. The count drops when the
// stream body is dropped, which is when the client hangs up.
pub(crate) struct Attached {
    hub: Arc<Mutex<Hub>>,
    id: String,
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut hub = self.hub.lock().unwrap();
        if let Some(count) = hub.streams.get_mut(&self.id) {
            *count -= 1;
            if *count == 0 {
                hub.streams.remove(&self.id);
            }
        }
    }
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

    // answer resolves a waiting device call, mirroring Go's clientHub.answer.
    pub(crate) fn answer(&self, device: &str, request: &str) -> bool {
        let hub = self.hub.lock().unwrap();
        hub.calls.get(request).is_some_and(|owner| owner == device)
    }

    // attach opens a call stream for a device that has reported itself, Go's
    // hub.attach; the answer keeps the device online until the stream ends.
    pub(crate) fn attach(&self, id: &str) -> Option<Attached> {
        let mut hub = self.hub.lock().unwrap();
        if !hub.states.contains_key(id) {
            return None;
        }
        *hub.streams.entry(id.to_owned()).or_default() += 1;
        Some(Attached {
            hub: self.hub.clone(),
            id: id.to_owned(),
        })
    }

    // online lists devices holding a stream that checked in within Go's
    // thirty-second presence window.
    pub(crate) fn online(&self) -> Vec<String> {
        let hub = self.hub.lock().unwrap();
        hub.seen
            .iter()
            .filter(|(id, seen)| {
                hub.streams.get(*id).is_some_and(|count| *count > 0)
                    && seen.elapsed() < Duration::from_secs(30)
            })
            .map(|(id, _)| id.clone())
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
        let local = now.to_zoned(zone(&state.timezone)?);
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
}
