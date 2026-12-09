//! Go's external ACP turns: a delegated child task runs on an Agent Client
//! Protocol agent instead of a model. The agent owns its tools; Polymux relays
//! the prompt and streams its activity back into the child's chat.
use super::{ReplyBuffer, Result, Run, Runtime, State, chat, reply_event};
use crate::acp;
use polymux_store::{Part, ToolActivity, Usage};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::DirBuilderExt};

/// A child turn that runs on an external agent, with the prompt it receives.
pub(super) struct Delegated {
    pub(super) external: polymux_store::ExternalAgent,
    pub(super) prompt: Vec<Value>,
}

/// What the `task` tool needs from the registry, read before the turn locks the
/// store.
#[derive(Default)]
pub(super) struct Prepared {
    /// Every registry agent, for `action: agents`.
    pub(super) agents: Vec<acp::Agent>,
    /// The IDs of the registry agents installed on this machine.
    pub(super) installed: Vec<String>,
    /// The registry agent a task names, for `external.agent`.
    pub(super) named: Option<acp::Agent>,
}

impl Runtime {
    /// The ACP registry, read from its cache on first use. Go keeps one for the whole server, which remembers what it
    /// scanned for five minutes and refreshes in the background, so every turn of this process shares one.
    pub(super) fn registry(&self) -> &acp::Registry {
        static SHARED: std::sync::OnceLock<acp::Registry> = std::sync::OnceLock::new();
        self.registry.get_or_init(|| {
            SHARED
                .get_or_init(|| {
                    acp::Registry::new(self.data.join("external-agents"), acp::REGISTRY_URL)
                })
                .clone()
        })
    }

    /// The registry agents installed here, as the description names them.
    pub(super) fn installed(&self) -> Vec<String> {
        self.registry()
            .detected()
            .into_iter()
            .map(|agent| format!("{} ({})", agent.id, agent.name))
            .collect()
    }

    /// Reads the registry for one `task` call, so the tool itself stays sync.
    pub(super) async fn prepare(&self, args: &serde_json::value::RawValue) -> Prepared {
        let Ok(input) = serde_json::from_str::<super::coord::Input>(args.get()) else {
            return Prepared::default();
        };
        let named = input
            .external
            .as_ref()
            .map(|external| external.agent.as_str());
        match input.action.as_str() {
            "agents" => Prepared {
                agents: self.registry().agents(),
                installed: self
                    .registry()
                    .detected()
                    .into_iter()
                    .map(|agent| agent.id)
                    .collect(),
                named: None,
            },
            "run" => match named.filter(|agent| !agent.is_empty()) {
                Some(agent) => Prepared {
                    named: self.registry().find(agent).await,
                    ..Prepared::default()
                },
                None => Prepared::default(),
            },
            _ => Prepared::default(),
        }
    }

    /// Resolves how to start the agent a task runs on.
    async fn launch(&self, external: &polymux_store::ExternalAgent) -> Result<acp::Launch> {
        if !external.agent.is_empty() {
            let launch = self
                .registry()
                .launch(&external.agent)
                .await
                .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { err.into() })?;
            return Ok(launch);
        }
        Ok(acp::Launch {
            command: external.command.clone(),
            args: external.args.clone(),
            env: Vec::new(),
        })
    }

    /// Runs one child turn on an external agent and returns its final text.
    pub(super) async fn acp_turn(
        &mut self,
        state: &State,
        thread: &str,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        delegated: &Delegated,
    ) -> Result<(String, Usage)> {
        let launch = self.launch(&delegated.external).await?;
        // Go's `openACP`: a child scopes its own checkout, so agents that persist
        // sessions can find them again.
        let scope = format!("child-{}", super::core::sha256_hex(&run.id));
        let cwd = match &self.worktree {
            Some(checkout) => checkout.clone(),
            None => {
                let cwd = self.data.join("acp").join(&run.agent_id).join(scope);
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&cwd)?;
                cwd
            }
        };
        let (mut session, mut received) = acp::Session::open(&acp::Config {
            command: launch.command,
            args: launch.args,
            env: launch.env,
            cwd,
            session_id: String::new(),
        })
        .await?;
        // Stop cancels this turn by tripping the thread's cancel, which asks the
        // agent to end its turn with `session/cancel`.
        let (cancel, _guard) = self.turns.track_turn(thread);
        let answer = {
            let sending = session.send(delegated.prompt.clone(), &cancel);
            tokio::pin!(sending);
            let mut live = true;
            loop {
                tokio::select! {
                    biased;
                    delta = received.recv(), if live => match delta {
                        Some(delta) => self.acp_delta(state, run, buffer, chat_state, delta)?,
                        None => live = false,
                    },
                    result = &mut sending => break result,
                }
            }
        };
        session.close().await;
        Ok((answer?, Usage::default()))
    }

    /// Applies one delta from the external agent, as Go's stream does for every
    /// tool chip and text chunk.
    fn acp_delta(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        delta: acp::Delta,
    ) -> Result<()> {
        match delta {
            acp::Delta::Text(text) => buffer.push(state, &text),
            acp::Delta::ToolStart { id, name, brief } => {
                if id.len() > 256 || run.tools.len() >= 32 {
                    return Err("tool metadata budget exhausted".into());
                }
                let mut step = std::mem::take(&mut buffer.step);
                chat_state.end_step(&mut step, &name);
                let tool = ToolActivity {
                    id: id.clone(),
                    run_id: run.id.clone(),
                    name: name.clone(),
                    status: "running".to_owned(),
                    summary: Some(super::bounded(&brief, 200)),
                    output: None,
                };
                let mut store = state.lock().unwrap();
                run.activity = "tool".to_owned();
                run.summary = format!("Using {name}");
                run.tool_id = Some(id);
                run.tools.push(tool.clone());
                store.run_tool_event(run, "tool.start", &tool)?;
                if !QUIET.contains(&tool.name.as_str()) {
                    buffer.message.parts.get_or_insert_default().push(Part {
                        kind: "tool".to_owned(),
                        name: Some(tool.name.clone()),
                        ..Default::default()
                    });
                    let event = reply_event("message.tool_call", &buffer.message, None);
                    buffer.message =
                        store.append_message(event, std::mem::take(&mut buffer.message))?;
                }
                Ok(())
            }
            acp::Delta::ToolDone {
                id,
                name,
                failed,
                output,
            } => {
                let mut done = ToolActivity {
                    id,
                    run_id: run.id.clone(),
                    name,
                    status: if failed { "failed" } else { "completed" }.to_owned(),
                    summary: None,
                    output: Some(super::excerpt(&output)),
                };
                if let Some(tool) = run.tools.iter_mut().find(|tool| tool.id == done.id) {
                    tool.status.clone_from(&done.status);
                    tool.output.clone_from(&done.output);
                    done.summary.clone_from(&tool.summary);
                }
                let mut store = state.lock().unwrap();
                store.run_tool_event(run, "tool.done", &done)?;
                run.activity = "generating".to_owned();
                run.summary = "Composing reply".to_owned();
                run.tool_id = None;
                Ok(())
            }
        }
    }
}

/// Go's `quietTools`: their own result is the card, so they leave no chip.
const QUIET: [&str; 8] = [
    "show_html",
    "send_to_user",
    "ask_user",
    "request_secret",
    "attach_file",
    "generate_image",
    "generate_video",
    "set_status",
];

/// Go's `promptBlocks`: the message's text, and each attachment as its extracted
/// text under its name, or as the name alone when none was extracted.
pub(super) fn prompt(message: &polymux_store::Message) -> Vec<Value> {
    let mut blocks = Vec::new();
    for part in message.parts.iter().flatten() {
        if let Some(text) = part.text.as_ref().filter(|text| !text.is_empty()) {
            blocks.push(json!({"type": "text", "text": text}));
        }
        if let Some(attachment) = &part.attachment {
            let text = match attachment.extracted_text.as_deref() {
                Some(extracted) if !extracted.is_empty() => {
                    format!("Attachment {}:\n{extracted}", attachment.name)
                }
                _ => format!("Attachment: {}", attachment.name),
            };
            blocks.push(json!({"type": "text", "text": text}));
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use polymux_store::{Attachment, Message, Part};

    fn attachment(name: &str, text: Option<&str>) -> Part {
        Part {
            kind: "attachment".into(),
            attachment: Some(Attachment {
                name: name.into(),
                extracted_text: text.map(str::to_owned),
                ..Attachment::default()
            }),
            ..Part::default()
        }
    }

    #[test]
    fn an_attachment_goes_to_the_agent_as_its_extracted_text() {
        let message = Message {
            parts: Some(vec![
                attachment("a.txt", Some("hello")),
                attachment("b.png", None),
                attachment("c.txt", Some("")),
            ]),
            ..Message::default()
        };
        let texts: Vec<String> = prompt(&message)
            .iter()
            .map(|block| block["text"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            texts,
            [
                "Attachment a.txt:\nhello",
                "Attachment: b.png",
                "Attachment: c.txt"
            ]
        );
    }
}
