//! polymux-computer-use is the Computer Use plugin's service. It hands agents' calls to a driver,
//! cua-driver by default, which drives the desktop and the browser on this machine.

mod cua;
mod desktop;
mod spec;
mod url;

use cua::{Cua, DriverTool};
use desktop::Desktop;
use polymux_plugin_kit::json::{Fields, go_json};
use polymux_plugin_kit::{App, Incoming, Reply, Route, bytes_reply, log, plain, read_body, status};
use serde_json::Value;
use spec::{Spec, ToolResult, gate, parse_input};
use std::env;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

const CALL_WAIT: Duration = Duration::from_secs(180);
const BODY_LIMIT: usize = 1 << 20;

/// The part of Computer Use that touches a desktop. The tool surface the model sees, the allowlist
/// and the approval gate depend only on this, so a driver is replaced by adding a variant here and
/// naming it in POLYMUX_COMPUTER_DRIVER.
enum Driver {
    Cua(Box<Cua>),
    Desktop(Desktop),
}

impl Driver {
    fn name(&self) -> &'static str {
        match self {
            Driver::Cua(_) => "cua-driver",
            Driver::Desktop(_) => "agent-desktop",
        }
    }

    /// What the model may ask for. It is static, so the gate needs no running driver.
    fn spec(&self) -> &'static Spec {
        match self {
            Driver::Cua(_) => &cua::SPEC,
            Driver::Desktop(_) => &desktop::SPEC,
        }
    }

    async fn tools(&self, deadline: Instant) -> Result<Vec<DriverTool>, String> {
        match self {
            Driver::Cua(driver) => driver.tools(deadline).await,
            Driver::Desktop(_) => Ok(desktop::tools()),
        }
    }

    async fn call(
        &self,
        deadline: Instant,
        tool: &str,
        args: spec::Args,
    ) -> Result<ToolResult, String> {
        match self {
            Driver::Cua(driver) => driver.call(deadline, tool, args).await,
            Driver::Desktop(driver) => driver.call(deadline, tool, args).await,
        }
    }

    async fn close(&self) {
        if let Driver::Cua(driver) = self {
            driver.close().await;
        }
    }
}

/// Picks the driver named in POLYMUX_COMPUTER_DRIVER; cua-driver is the default.
fn new_driver(name: &str, embedded: &str) -> Result<Driver, String> {
    match name {
        "" | "cua-driver" => Ok(Driver::Cua(Box::new(Cua::new(
            cua::driver_path(),
            embedded != "0",
        )))),
        "agent-desktop" => Ok(Driver::Desktop(Desktop::new(desktop::desktop_path()))),
        other => Err(format!(
            "unknown driver {other:?}; use cua-driver or agent-desktop"
        )),
    }
}

struct Service {
    driver: Driver,
}

#[tokio::main]
async fn main() -> ExitCode {
    let name = env::var("POLYMUX_COMPUTER_DRIVER").unwrap_or_default();
    let embedded = env::var("POLYMUX_CUA_EMBEDDED").unwrap_or_default();
    let driver = match new_driver(&name, &embedded) {
        Ok(driver) => driver,
        Err(error) => {
            log(
                "ERROR",
                "polymux-computer-use can't start",
                &[("error", &error)],
            );
            return ExitCode::FAILURE;
        }
    };
    let service = Arc::new(Service { driver });
    let port = env::var("POLYMUX_PLUGIN_PORT").unwrap_or_default();
    let token = env::var("POLYMUX_PLUGIN_TOKEN").unwrap_or_default();
    match service.run(&port, &token).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log(
                "ERROR",
                "polymux-computer-use stopped",
                &[("error", &error)],
            );
            ExitCode::FAILURE
        }
    }
}

impl App for Service {
    const ROUTES: &'static [Route] = &[
        Route {
            method: "GET",
            pattern: "/health",
        },
        Route {
            method: "POST",
            pattern: "/gate",
        },
        Route {
            method: "POST",
            pattern: "/tools/{name}",
        },
    ];

    async fn handle(&self, route: usize, params: Vec<String>, body: Incoming) -> Reply {
        if route == 0 {
            return status(200);
        }
        let body = read_body(body, BODY_LIMIT).await;
        let Some(call) = Fields::from_body(&body) else {
            return plain(400, "bad request");
        };
        if route == 1 {
            let (Some(tool), Some(answer)) = (call.text("tool"), call.text("answer")) else {
                return plain(400, "bad request");
            };
            let out = gate(self.driver.spec(), &tool, call.get("args"), &answer);
            return bytes_reply(&go_json(&out));
        }
        if call.text("chat").is_none() || call.text("agent").is_none() {
            return plain(400, "bad request");
        }
        let deadline = Instant::now() + CALL_WAIT;
        let result = match params[0].as_str() {
            "describe" => self.describe(deadline, call.get("args")).await,
            "call" => self.call(deadline, call.get("args")).await,
            _ => return plain(404, "404 page not found"),
        };
        bytes_reply(&go_json(&result))
    }
}

impl Service {
    async fn run(self: &Arc<Self>, port: &str, token: &str) -> Result<(), String> {
        if port.is_empty() || token.is_empty() {
            return Err("not started by Polymux".into());
        }
        let server = polymux_plugin_kit::bind(port, token).await?;
        // Dropping the server closes it at once, as the Go plugin did.
        let served = tokio::select! {
            result = server.serve(self.clone(), std::future::pending()) => result,
            () = polymux_plugin_kit::shutdown() => Ok(()),
        };
        self.driver.close().await;
        served
    }

    /// Lists the driver's tools with its guide, or one tool's full description and schema.
    async fn describe(&self, deadline: Instant, raw: Option<&Value>) -> ToolResult {
        let wanted = match raw {
            Some(Value::Object(map)) => Fields(map.clone()).text_or_empty("tool"),
            _ => String::new(),
        };
        let spec = self.driver.spec();
        let tools = match self.driver.tools(deadline).await {
            Ok(tools) => tools,
            Err(error) => {
                return ToolResult::text(format!(
                    "Computer Use isn't available: {error}. {}",
                    spec.missing
                ));
            }
        };
        let tools: Vec<DriverTool> = tools.into_iter().filter(|t| spec.offers(&t.name)).collect();
        if !wanted.is_empty() {
            return match tools.iter().find(|tool| tool.name == wanted) {
                Some(tool) => ToolResult::text(format!(
                    "{}\n\n{}\n\nAccepted arguments: {}\nDriver input schema:\n{}",
                    tool.name,
                    tool.description,
                    spec.accepts(&tool.name),
                    tool.schema.as_ref().map_or("", |schema| schema.get())
                )),
                None => ToolResult::text(format!(
                    "No tool named {wanted}. Call describe without a tool to list them."
                )),
            };
        }
        let mut out = String::from("Tools (call describe with a name for its arguments):\n");
        for tool in &tools {
            out.push_str(&format!(
                "- {}: {}\n",
                tool.name,
                first_sentence(&tool.description)
            ));
        }
        ToolResult::text(out)
    }

    /// Runs one driver tool and returns its text and pictures.
    async fn call(&self, deadline: Instant, raw: Option<&Value>) -> ToolResult {
        let (input, ok) = parse_input(raw);
        if !ok || input.tool.is_empty() {
            return ToolResult::text(format!(
                "Name a {} tool in `tool`, with its arguments in `args`.",
                self.driver.name()
            ));
        }
        let spec = self.driver.spec();
        let reason = spec.check(&input);
        if !reason.is_empty() {
            return ToolResult::text(reason);
        }
        match self
            .driver
            .call(deadline, &input.tool, input.args.unwrap_or_default())
            .await
        {
            Ok(result) => result,
            Err(error) => {
                ToolResult::error(format!("{} failed: {error}. {}", input.tool, spec.missing))
            }
        }
    }
}

fn first_sentence(text: &str) -> String {
    let mut text = text.split('\n').next().unwrap_or("").trim().to_string();
    if let Some(i) = text.find(". ")
        && i > 0
    {
        text.truncate(i + 1);
    }
    text
}

#[cfg(test)]
mod tests;
