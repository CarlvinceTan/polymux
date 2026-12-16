//! Go's `clientTool`: one connection on the user's paired device, offered only
//! once a device reports allowing it and answered over the device's call
//! stream. Schemas are copied from `client.go`.
use super::Result;
use crate::auth::Auth;
use crate::client::{Clients, timeout};
use serde_json::{Value, value::RawValue};

pub(super) const LOCATION: &str = "get_location";
pub(super) const HOME: &str = "control_home";
pub(super) const ALARMS: &str = "manage_alarms";
pub(super) const COMPUTER: &str = "control_computer";

/// The capability each device tool runs, in Go's `allowed` order.
const TOOLS: [(&str, &str); 4] = [
    ("location", LOCATION),
    ("home", HOME),
    ("alarms", ALARMS),
    ("computer", COMPUTER),
];

/// Go's `externalTools`: tools whose effects are recorded before they run.
/// Computer control is not among them, since Go leaves it out too.
pub(crate) fn external(name: &str) -> bool {
    name == HOME || name == ALARMS
}

/// One `clientTool` per connection a device reported allowing.
pub(crate) fn allowed(clients: &Clients) -> Vec<&'static str> {
    clients
        .allowed()
        .iter()
        .filter_map(|capability| {
            TOOLS
                .iter()
                .find(|(cap, _)| cap == capability)
                .map(|(_, name)| *name)
        })
        .collect()
}

/// One turn's device tool calls.
pub(crate) struct Tools<'a> {
    pub(crate) clients: &'a Clients,
    pub(crate) auth: Option<&'a Auth>,
    /// The device the user sent from, Go's `work.DeviceID`.
    pub(crate) device: &'a str,
}

impl Tools<'_> {
    /// Runs one device tool, answering Go's `clientTool.Execute`.
    pub(crate) async fn execute(&mut self, name: &str, args: &RawValue) -> Result<String> {
        let capability = TOOLS
            .iter()
            .find(|(_, tool)| *tool == name)
            .map(|(capability, _)| *capability)
            .ok_or("unsupported device tool")?;
        let limit = if capability == "computer" {
            16384
        } else {
            4096
        };
        if args.get().len() > limit || serde_json::from_str::<Value>(args.get()).is_err() {
            return Err("invalid arguments".into());
        }
        let mut preferred = self.device.to_owned();
        if capability == "computer" {
            #[derive(Default, serde::Deserialize)]
            struct Named {
                #[serde(default)]
                device: String,
            }
            // Go ignores a malformed name and asks for the device instead.
            let named: Named = serde_json::from_str(args.get()).unwrap_or_default();
            preferred = self.computer_target(&named.device)?;
        }
        let id = self.clients.pick(&preferred, capability)?;
        let platform = self.clients.platform(&id);
        let name = self.name(&id);
        let answer = self
            .clients
            .invoke(&id, capability, args.get(), timeout(capability))
            .await
            .map_err(|err| format!("{name}: {err}"))?;
        // Go strips quotes and angle brackets, so a device name cannot end the
        // envelope its answer is read inside.
        let source =
            format!("device {name} ({})", platform_name(&platform)).replace(['"', '<', '>'], "");
        if let Some(error) = answer.error {
            // Go returns a device's own error as a failed result, with no harness block around it.
            return Err(Box::new(super::output::Rendered(polymux_store::wrap(
                &source, &error,
            ))));
        }
        let output = answer.output.unwrap_or_default();
        Ok(format!(
            "From {source}:\n{}",
            polymux_store::wrap(&source, &output)
        ))
    }

    /// The name the user gave a paired device, as Go's `deviceName`.
    fn name(&self, id: &str) -> String {
        self.auth
            .and_then(|auth| auth.device_name(id))
            .unwrap_or_else(|| "this device".into())
    }

    /// Go's `computerTarget`: the Mac a computer-control call names, among
    /// those listening that allow it. Anything else lists the choices, so the
    /// model asks instead of guessing.
    fn computer_target(&self, name: &str) -> Result<String> {
        let mut choices = Vec::new();
        for id in self.clients.online() {
            if !self.clients.allows(&id, "computer") {
                continue;
            }
            let label = self.name(&id);
            if !name.is_empty() && (label.to_lowercase() == name.to_lowercase() || id == name) {
                return Ok(id);
            }
            choices.push(label);
        }
        choices.sort();
        if choices.is_empty() {
            return Err("no Mac that is connected allows computer control; ask the user to turn on Computer under Settings > Connections on it".into());
        }
        if name.is_empty() {
            return Err(format!(
                "name the Mac to control in device; connected and allowed: {}",
                choices.join(", ")
            )
            .into());
        }
        Err(format!(
            "no allowed Mac is named {name:?}; connected and allowed: {}",
            choices.join(", ")
        )
        .into())
    }
}

fn platform_name(platform: &str) -> &str {
    if platform == "ios" { "iOS" } else { "macOS" }
}

/// The declarations for the device tools a turn offers.
pub(crate) fn schemas(names: &[&str]) -> Vec<Value> {
    let mut out = Vec::new();
    for name in names {
        let source = match *name {
            LOCATION => LOCATION_JSON,
            HOME => HOME_JSON,
            ALARMS => ALARMS_JSON,
            COMPUTER => COMPUTER_JSON,
            _ => continue,
        };
        if let Ok(value) = serde_json::from_str(source) {
            out.push(value);
        }
    }
    out
}

const LOCATION_JSON: &str = r#"{"name":"get_location","description":"Get the current location of the device the user is messaging from: coordinates, accuracy and address. Without a sending device, such as in a routine, it uses their most recent device that allows location.","parameters":{"additionalProperties":false,"properties":{},"required":[],"type":"object"}}"#;

const HOME_JSON: &str = r#"{"name":"control_home","description":"Control the user's Apple Home from their iPhone. list returns homes, rooms, accessories with their current values, and scenes. set changes one accessory value; scene runs a scene. Use IDs from list.","parameters":{"additionalProperties":false,"properties":{"accessory":{"description":"Accessory ID, for set","type":"string"},"action":{"enum":["list","set","scene"],"type":"string"},"characteristic":{"description":"For set","enum":["power","brightness","lock","temperature"],"type":"string"},"scene":{"description":"Scene ID, for scene","type":"string"},"value":{"description":"For set: power and lock use 1 (on, locked) or 0; brightness 0–100; temperature in °C","type":"number"}},"required":["action"],"type":"object"}}"#;

const ALARMS_JSON: &str = r#"{"name":"manage_alarms","description":"Manage alarms on the user's iPhone. They ring like Clock alarms, at the phone's local time. list shows the alarms Polymux set; set adds one; cancel removes one by ID.","parameters":{"additionalProperties":false,"properties":{"action":{"enum":["list","set","cancel"],"type":"string"},"id":{"description":"Alarm ID, for cancel","type":"string"},"label":{"description":"Short alarm title, for set","maxLength":64,"type":"string"},"time":{"description":"Local 24-hour time HH:MM, for set","pattern":"^([01][0-9]|2[0-3]):[0-5][0-9]$","type":"string"},"weekdays":{"description":"Repeat days, for set; omit for a one-time alarm at the next matching time","items":{"enum":["monday","tuesday","wednesday","thursday","friday","saturday","sunday"],"type":"string"},"maxItems":7,"type":"array"}},"required":["action"],"type":"object"}}"#;

const COMPUTER_JSON: &str = r#"{"name":"control_computer","description":"See and operate apps on one of the user's Macs, which must allow it under Settings > Connections. Name the device in device. tool is a Computer Use tool such as list_windows, get_window_state or click, and args are its arguments; screenshots come back as images. The device refuses anything outside the Computer Use allowlist. This never falls back to another Mac.","parameters":{"additionalProperties":false,"properties":{"args":{"description":"That tool's arguments","type":"object"},"device":{"description":"The Mac's name, as shown under Settings > Network","type":"string"},"tool":{"description":"The Computer Use tool to run","type":"string"}},"required":["device","tool"],"type":"object"}}"#;
