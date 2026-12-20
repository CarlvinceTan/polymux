//! Go's live voice consultation (`apps/server/internal/server/voice.go`): an
//! ephemeral turn for one bot whose only voice into the user's typed chat is
//! `send_to_user`, plus private peer forwarding. Nothing it writes becomes an
//! ordinary reply, and its transcript is thrown away.
use super::{
    Error, HELLO_EOF, Result, Run, Runtime, State, Store, ToolCall, TurnProfile, Usage,
    WRONG_WORKER, bounded, chat, chat_prompt, coordinate, core, frame, manage, memory_ctx, send,
    skills, tool_result, tool_search, tools, wire,
};
use polymux_store::{Message, ToolActivity};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::AsyncBufReadExt,
    process::Command,
    time::{Instant, timeout_at},
};

/// Go's `voiceWork.role`: the spokesperson turns findings into speech.
const ROLE: &str = "You are consulting privately with the user's spokesperson agent. Return your findings to the spokesperson, who will speak to the user. These exchanges do not appear in the user's typed chat. Use send_to_user or show_html only to deliberately send a user-facing message or artifact to that chat. Do not reproduce the private exchange there. Retain your existing identity and configured tools. Use your scoped memory and typed history to answer references to earlier conversations. Save a durable fact or create a reminder when requested; do not save the private transcript as memory. Use only tools in the available tool list; unavailable management or continuation tools cannot run in this private consultation.";

/// One consultation's output budget, and the work-wide one Go charges
/// `chain.output` from every task.
const TASK_OUTPUT: usize = 64 << 10;
const CHAIN_OUTPUT: usize = 128 << 10;
const EXHAUSTED: &str = "voice output budget exhausted";

/// What a private consultation may do outside itself. Go's `voiceWork` owns
/// these: `voicePublish` writes the user's chat, `voiceWork.peer` forwards to
/// another bot, and `chainState` carries the shared output budget.
pub(crate) type Reply<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub(crate) trait Publish: Send + Sync {
    /// Go's `voicePublish.Execute`: a message the user sees in their chat.
    fn send(&self, call_id: &str, text: &str) -> Reply<String>;
    /// Go's `voiceWork.peer`: forward to a bot, or note it for the spokesperson.
    fn peer(&self, trigger: &str, target: &str, text: &str, intent: &str) -> Reply<String>;
    /// Charges the work's shared output budget, answering Go's exhausted error.
    fn charge(&self, bytes: usize) -> Reply<()>;
}

impl Runtime {
    /// Runs Go's `voiceWork.run` for one task: a fresh ephemeral session, no
    /// chat events, and only the run row this slice keeps.
    pub(crate) async fn private_turn(
        &mut self,
        state: &State,
        run: &mut Run,
        thread: &str,
        target: &str,
        trigger: &str,
        text: &str,
        publish: &dyn Publish,
    ) -> Result<(String, Usage)> {
        let profile = self.private_profile()?;
        let scope = run.conversation_id.clone();
        let parts = {
            let store = state.lock().unwrap();
            self.private_parts(&store, run, thread, target, &scope, trigger, text)?
        };
        std::fs::create_dir_all(&self.sessions)?;
        let file = format!(
            "voice-{}.jsonl",
            run.id.strip_prefix("run:").ok_or("invalid run ID")?
        );
        let path = self.sessions.join(file);
        let session = path
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or("invalid Octet session")?
            .to_owned();
        let mut worker = Command::new(&self.worker)
            .current_dir(&self.sessions)
            .env_clear()
            .env("HOME", &self.sessions)
            .env("PATH", "/usr/bin:/bin")
            .env("OCTET_CACHE_WARMING", "off")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let result = self
            .private_frames(
                state,
                run,
                &parts,
                publish,
                &profile,
                thread,
                &mut worker,
                &session,
            )
            .await;
        if result.is_err() {
            let _ = worker.kill().await;
        }
        let _ = std::fs::remove_file(&path);
        result
    }

    /// Go's `peerContext`, `memoryContext`, `workContext` and `autoContext`, in
    /// the order `voiceWork.run` builds them.
    #[allow(clippy::too_many_arguments)]
    fn private_parts(
        &self,
        store: &Store,
        run: &Run,
        thread: &str,
        target: &str,
        scope: &str,
        trigger: &str,
        text: &str,
    ) -> Result<Vec<String>> {
        let mut parts = vec![text.to_owned()];
        let work = polymux_store::Work {
            message: Message {
                id: run.id.clone(),
                thread_id: thread.to_owned(),
                role: "user".to_owned(),
                created_at: store.timestamp()?,
                ..Default::default()
            },
            trigger: trigger.to_owned(),
            ..Default::default()
        };
        parts.insert(0, store.peer_context(&work)?);
        let mut memory = self.memory.lock().unwrap();
        let blocks = memory_ctx::context(store, &mut memory, run, text, false, false)?;
        for block in blocks.into_iter().rev() {
            parts.insert(0, block);
        }
        parts.insert(0, store.work_context(target, scope)?);
        parts.push(store.auto_context(scope, trigger)?);
        Ok(parts)
    }

    /// The worker conversation itself: handshake, one run request, and the
    /// frames until settlement.
    #[allow(clippy::too_many_arguments)]
    async fn private_frames(
        &mut self,
        state: &State,
        run: &mut Run,
        parts: &[String],
        publish: &dyn Publish,
        profile: &TurnProfile,
        thread: &str,
        worker: &mut tokio::process::Child,
        session: &str,
    ) -> Result<(String, Usage)> {
        let silence = Duration::from_millis(self.request.timeout_ms.unwrap_or(600_000));
        let mut deadline = Instant::now() + silence;
        let mut input = worker.stdin.take().ok_or("missing worker stdin")?;
        let mut output =
            tokio::io::BufReader::new(worker.stdout.take().ok_or("missing worker stdout")?).lines();
        timeout_at(
            deadline,
            send(
                &mut input,
                json!({"protocol_version":1,"request_id":"hello","command":"hello"}),
            ),
        )
        .await??;
        let line = timeout_at(deadline, output.next_line()).await??;
        let hello = frame(
            serde_json::from_str(&wire(Some(line.ok_or(HELLO_EOF)?))?)?,
            "hello",
            1,
        )?;
        if hello.kind != "hello"
            || hello.data["sdk_version"] != "0.10.10"
            || hello.data["features"]["streaming"] != true
            || hello.data["features"]["polymux_wire"] != true
        {
            return Err(WRONG_WORKER.into());
        }
        let mut request = json!({
            "protocol_version":1,"request_id":"run","command":"run","run_id":"run",
            "session_id":session,"dir":self.sessions,"create":true,"resume":false,
            "resume_without_input":false,
            "model":self.model,"base_url":self.provider.to_string(),
            "context_window_tokens":self.context_window,"api_key":self.api_key.as_str(),
            "display_text":parts.join("\n"),"system_prompt":profile.prompt,
            "tools":profile.tools,
        });
        if !self.headers.is_empty() {
            if hello.data["features"]["provider_headers"] != true {
                return Err("Octet worker does not support provider headers".into());
            }
            request["headers"] = json!(self.headers);
        }
        if self.provider_https {
            if hello.data["features"]["provider_https"] != true {
                return Err("Octet worker does not support HTTPS providers".into());
            }
            request["provider_https"] = json!(true);
            if let Some(ca) = &self.provider_ca {
                request["provider_ca"] = json!(ca);
            }
        }
        if self.provider_diagnostics && hello.data["features"]["provider_http_400"] == true {
            request["provider_diagnostics"] = json!(true);
        }
        if self.image_input {
            request["image_input"] = json!(true);
        }
        {
            let store = state.lock().unwrap();
            let (utc, day) = store.utc_second()?;
            let weekday = [
                "Sunday",
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
            ][usize::from(day)];
            let clock = format!("Current UTC time: {utc} ({weekday})");
            request["input_parts"] = json!(
                std::iter::once(clock)
                    .chain(parts.iter().cloned())
                    .collect::<Vec<_>>()
            );
        }
        timeout_at(deadline, send(&mut input, request)).await??;
        let mut seq = 1;
        let mut usage = Usage::default();
        let mut produced = 0usize;
        // The worker accepts every run before prompting the model.
        {
            let line = wire(timeout_at(deadline, output.next_line()).await??)?;
            let accepted = frame(serde_json::from_str(&line)?, "run", seq)?;
            if accepted.kind != "accepted" {
                return Err(format!("unsupported Octet fixture event {}", accepted.kind).into());
            }
            seq += 1;
        }
        let answer = loop {
            let line = wire(timeout_at(deadline, output.next_line()).await??)?;
            let raw: Value = serde_json::from_str(&line)?;
            if raw["type"] == "tool_call" {
                let result = self
                    .private_tool(
                        state,
                        run,
                        publish,
                        &profile.names,
                        thread,
                        serde_json::from_str(&line)?,
                    )
                    .await?;
                deadline = Instant::now() + silence;
                timeout_at(deadline, send(&mut input, result)).await??;
                continue;
            }
            let event = frame(raw, "run", seq)?;
            seq += 1;
            match event.kind.as_str() {
                "model_delta" if event.data["channel"] == "text" => {
                    let delta = event.data["text"].as_str().ok_or("missing text delta")?;
                    deadline = Instant::now() + silence;
                    produced += delta.len();
                    publish.charge(delta.len())?;
                    if produced > TASK_OUTPUT {
                        return Err(EXHAUSTED.into());
                    }
                }
                "model_step" => {
                    let stats = &event.data["run_usage"];
                    usage.input_tokens = stats["input"].as_i64().unwrap_or_default();
                    usage.output_tokens = stats["output"].as_i64().unwrap_or_default();
                }
                "final_result" if event.data["status"] == "completed" => {
                    break event.data["output"]
                        .as_str()
                        .ok_or("missing completed output")?
                        .to_owned();
                }
                other => return Err(format!("unsupported Octet fixture event {other}").into()),
            }
        };
        if answer.len() > TASK_OUTPUT {
            return Err(EXHAUSTED.into());
        }
        // Go charges text the model never streamed as deltas.
        if answer.len() > produced {
            publish.charge(answer.len() - produced)?;
        }
        drop(input);
        if !timeout_at(deadline, worker.wait()).await??.success() {
            return Err("Octet worker exited unsuccessfully".into());
        }
        Ok((answer, usage))
    }

    /// The prompt and tool schemas Go's `voice.go` gives one consultation.
    fn private_profile(&self) -> Result<TurnProfile> {
        let definition = self
            .definition
            .as_ref()
            .ok_or("private consultation needs a bot definition")?;
        let can_read = self.can_read(definition);
        let mut names: Vec<&str> = vec![chat::SEND, coordinate::MESSAGE];
        names.extend([
            "track_work",
            "recall_history",
            "save_memory",
            "recall_memory",
            "forget_memory",
            "manage_routines",
            "manage_projects",
            "manage_triggers",
        ]);
        names.push(manage::schema::SHOW_HTML);
        names.push(manage::schema::ATTACH_FILE);
        names.extend(tools::HANDLED);
        names.push(tool_search::TOOL);
        if !can_read {
            names.push(skills::READ_SKILL);
        }
        let prompt = chat_prompt::build(&chat_prompt::Prompt {
            agent: chat_prompt::Agent {
                id: &definition.agent.id(),
                name: definition.agent.name(),
                role: definition.agent.role(),
                prompt: &definition.prompt,
            },
            tools: &names,
            scope: None,
            intro: false,
            automatic: false,
            worker: false,
            installed: &self.installed,
            configured: &definition.skills,
            can_read,
            mcp_down: false,
        })?;
        let mut schemas = vec![publish_schema()];
        // A private consultation offers no external agents to delegate to.
        schemas.extend(coordinate::schemas(&names, false, true, &[]));
        schemas.extend(core::declared(&names));
        schemas.extend(manage::declared(&names));
        schemas.extend(tools::schemas(&names));
        if names.contains(&tool_search::TOOL) {
            schemas.push(tool_search::schema());
        }
        if names.contains(&skills::READ_SKILL) {
            schemas.push(skills::schema());
        }
        Ok(TurnProfile {
            prompt: format!("{prompt}\n\n{ROLE}"),
            tools: schemas,
            names: names.iter().map(|name| (*name).to_owned()).collect(),
        })
    }

    /// Runs one tool call of a consultation, keeping Go's tool row on the
    /// private run and answering the worker's `tool_result` frame.
    async fn private_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        publish: &dyn Publish,
        declared: &[String],
        thread: &str,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        let call_id = call.call_id;
        let name = call.name.clone();
        // Go's turn offers exactly this tool list; nothing else may run here.
        if !declared.iter().any(|declared| *declared == name) {
            return Err(format!("unsupported private consultation tool {name}").into());
        }
        let tool = begin(run, &call_id, &name);
        let result = match name.as_str() {
            chat::SEND => sent(publish, &call_id, call.args),
            coordinate::MESSAGE => forwarded(publish, run, call.args),
            tool_search::TOOL => {
                tool_search::execute(call.args, &tool_search::Pool::of_names(declared))
            }
            skills::READ_SKILL => {
                let configured = self
                    .definition
                    .as_ref()
                    .map(|definition| definition.skills.clone())
                    .unwrap_or_default();
                skills::execute(call.args, &configured)
            }
            _ if core::handles(&name) => {
                let embedding = core::history_embedding(&name, call.args).await;
                let zone = self.user_zone();
                let mut store = state.lock().unwrap();
                let mut memory = self.memory.lock().unwrap();
                let mut waits = std::collections::HashSet::new();
                core::Core {
                    store: &mut store,
                    memory: &mut memory,
                    run,
                    waits: &mut waits,
                    message_seq: 0,
                    zone,
                    turns: &self.turns,
                    embedding,
                }
                .execute(&call_id, &name, call.args)
            }
            _ if tools::handles(&name) => {
                tools::Tools {
                    state: state.clone(),
                    run,
                    access: &self.tools,
                    cwd: self.data.join("agents").join(&run.agent_id),
                    posted: 0,
                }
                .execute(&call_id, &name, call.args)
                .await
            }
            _ if manage::handles(&name) => {
                let mut store = state.lock().unwrap();
                let data = self.data.clone();
                let cwd = data.join("agents").join(&run.agent_id);
                let mut reply = announcement(thread, run);
                let mut removals = Vec::new();
                let mut reload = false;
                let mut posted = 0usize;
                manage::Manage {
                    store: &mut store,
                    run,
                    reply: &mut reply,
                    data: &data,
                    cwd: &cwd,
                    removals: &mut removals,
                    group_allowed: false,
                    reload: &mut reload,
                    posted: &mut posted,
                }
                .execute(&call_id, &name, call.args)
            }
            _ => Err("unsupported private consultation tool".into()),
        };
        let failed = result.is_err();
        let mut done = tool.clone();
        done.status = if failed { "failed" } else { "completed" }.to_owned();
        done.output = Some(
            result
                .as_deref()
                .map(|text| super::excerpt(text))
                .unwrap_or_default(),
        );
        run.activity = "generating".to_owned();
        run.summary = "Composing reply".to_owned();
        run.tool_id = None;
        let last = run.tools.len() - 1;
        run.tools[last] = done;
        Ok(tool_result(&call_id, result))
    }
}

/// Go's `voicePublish.Schema`.
fn publish_schema() -> Value {
    json!({
        "name": chat::SEND,
        "description": "Deliberately send a useful message to the user's typed conversation. Do not publish private voice transcripts or internal agent exchanges.",
        "parameters": {
            "type": "object",
            "additionalProperties": false,
            "properties": {"text": {"type": "string", "maxLength": 16384}},
            "required": ["text"]
        }
    })
}

/// The message a card or attachment publishes onto. Go's `htmlScope` files
/// artifacts under the run, so the same identity keeps one card per turn.
fn announcement(thread: &str, run: &Run) -> Message {
    Message {
        id: run.id.clone(),
        thread_id: thread.to_owned(),
        role: "assistant".to_owned(),
        agent_id: Some(run.agent_id.clone()),
        run_id: Some(run.id.clone()),
        status: "done".to_owned(),
        parts: Some(Vec::new()),
        ..Default::default()
    }
}

fn begin(run: &mut Run, call_id: &str, name: &str) -> ToolActivity {
    let tool = ToolActivity {
        id: call_id.to_owned(),
        run_id: run.id.clone(),
        name: name.to_owned(),
        status: "running".to_owned(),
        summary: Some(String::new()),
        output: None,
    };
    run.activity = "tool".to_owned();
    run.summary = format!("Using {name}");
    run.tool_id = Some(tool.id.clone());
    run.tools.push(tool.clone());
    tool
}

#[derive(Deserialize)]
struct Sent {
    #[serde(default)]
    text: String,
}

/// Go's `voicePublish.Execute`.
fn sent(
    publish: &dyn Publish,
    call_id: &str,
    args: &serde_json::value::RawValue,
) -> Result<String> {
    let input: Sent = serde_json::from_str(args.get())?;
    if call_id.is_empty()
        || call_id.len() > 256
        || input.text.trim().is_empty()
        || input.text.len() > 16_384
    {
        return Err("invalid user-facing message".into());
    }
    publish.send(call_id, &polymux_chatstyle::tidy(&input.text))?;
    Ok("Message sent to the user's typed conversation.".to_owned())
}

#[derive(Deserialize)]
struct Forward {
    #[serde(default)]
    agent_id: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    intent: String,
}

/// Go's `peerTool.Execute` and `voiceWork.peer` for a private consultation.
fn forwarded(
    publish: &dyn Publish,
    run: &Run,
    args: &serde_json::value::RawValue,
) -> Result<String> {
    let input: Forward = serde_json::from_str(args.get())?;
    if input.message.trim().is_empty() || input.message.len() > 8192 || input.agent_id.len() > 128 {
        return Err("invalid peer message".into());
    }
    publish.peer(&run.trigger, &input.agent_id, &input.message, &input.intent)
}

/// Go's `chainState` charge for one consultation's output.
pub(crate) fn spend(spoken: &std::sync::atomic::AtomicUsize, bytes: usize) -> Result<()> {
    let total = spoken.fetch_add(bytes, std::sync::atomic::Ordering::SeqCst) + bytes;
    if total > CHAIN_OUTPUT {
        return Err(EXHAUSTED.into());
    }
    Ok(())
}
