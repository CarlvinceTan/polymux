use crate::State;
use polymux_store::{Message, MessageEvent, Part, Usage};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    error::Error,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub(crate) struct Runtime {
    worker: PathBuf,
    provider: hyper::Uri,
    model: String,
    request: RequestProfile,
    sessions: PathBuf,
}

#[derive(Default, Deserialize)]
struct RequestProfile {
    system_prompt: String,
    tools: Vec<Value>,
}

impl Runtime {
    pub(crate) fn new(db: &Path, mut args: impl Iterator<Item = OsString>) -> Result<Self> {
        let worker = fs::canonicalize(args.next().ok_or("expected Octet worker")?)?;
        let provider: hyper::Uri = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .ok_or("expected provider URL")?
            .parse()?;
        if provider.scheme_str() != Some("http")
            || provider.host() != Some("127.0.0.1")
            || provider.port_u16().is_none()
            || provider
                .authority()
                .is_some_and(|host| host.as_str().contains('@'))
        {
            return Err("Octet fixture provider must be literal loopback HTTP".into());
        }
        let model = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .ok_or("expected model")?;
        let request = args
            .next()
            .map(|file| -> Result<RequestProfile> { Ok(serde_json::from_slice(&fs::read(file)?)?) })
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            worker,
            provider,
            model,
            request,
            sessions: fs::canonicalize(db)?
                .parent()
                .ok_or("expected fixture database directory")?
                .join("octet"),
        })
    }

    pub(crate) async fn execute(&self, state: State, thread: &str, job: &str) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(30), self.turn(state, thread, job)).await?
    }

    async fn turn(&self, state: State, thread: &str, job: &str) -> Result<()> {
        let (mut run, path, mut reply) = {
            let mut store = state.lock().unwrap();
            let work = store.work(job)?;
            let id = store.new_run(job, thread, thread, &work.trigger)?.id;
            let mut run = store.run(&id)?;
            if run.status != "resuming"
                || run.trigger != "message"
                || work.trigger != "message"
                || run.conversation_id != thread
                || run.agent_id != thread
                || run.task_id.is_some()
                || !work.task_id.is_empty()
                || !work.delivery_id.is_empty()
                || work.message.id != job
                || work.message.thread_id != thread
            {
                return Err("Octet fixture supports only resumed direct text jobs".into());
            }
            let path = store.session(thread)?;
            let path = path
                .strip_prefix("octet:")
                .ok_or("expected Octet transcript")?;
            let path = fs::canonicalize(path)?;
            if path.parent() != Some(self.sessions.as_path()) {
                return Err("Octet transcript must be under the fixture's octet directory".into());
            }
            let reply_id = format!("reply:{}", run.id);
            run.status = "running".to_owned();
            run.activity = "preparing".to_owned();
            run.summary = "Preparing reply".to_owned();
            run.started_at = Some(store.timestamp()?);
            run.finished_at = None;
            run.source_message_id = Some(job.to_owned());
            run.message_id = Some(reply_id.clone());
            store.run_event(&mut run, "run.update")?;
            store.presence(thread, true)?;
            let reply = Message {
                id: reply_id,
                thread_id: thread.to_owned(),
                role: "assistant".to_owned(),
                parts: Some(Vec::new()),
                status: "streaming".to_owned(),
                created_at: store.timestamp()?,
                agent_id: Some(thread.to_owned()),
                run_id: Some(run.id.clone()),
                reply_to_id: Some(job.to_owned()),
                ..Default::default()
            };
            let reply = store.append_message(reply_event("message.start", &reply, None), reply)?;
            run.activity = "generating".to_owned();
            run.summary = "Composing reply".to_owned();
            store.run_event(&mut run, "run.update")?;
            store.save_submission(&run.id, 1)?;
            (run, path, reply)
        };

        let dir = path.parent().ok_or("missing Octet transcript directory")?;
        let session = path
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or("invalid Octet session")?;
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            return Err("expected .jsonl transcript".into());
        }
        let mut command = Command::new(&self.worker);
        command
            .current_dir(dir)
            .env_clear()
            .env("HOME", dir)
            .env("PATH", "/usr/bin:/bin")
            .env("OCTET_CACHE_WARMING", "off")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        let mut worker = command.spawn()?;
        let mut input = worker.stdin.take().ok_or("missing worker stdin")?;
        let mut output =
            BufReader::new(worker.stdout.take().ok_or("missing worker stdout")?).lines();
        send(
            &mut input,
            json!({"protocol_version":1,"request_id":"hello","command":"hello"}),
        )
        .await?;
        let hello = frame(output.next_line().await?, "hello", 1)?;
        if hello.kind != "hello"
            || hello.data["sdk_version"] != "0.10.7"
            || hello.data["features"]["streaming"] != true
            || hello.data["features"]["polymux_wire"] != true
        {
            return Err("expected the pinned Polymux Octet worker".into());
        }
        send(&mut input, json!({
            "protocol_version":1,"request_id":"run","command":"run","run_id":"run",
            "session_id":session,"dir":dir,"create":false,"resume":true,"resume_without_input":true,
            "model":self.model,"base_url":self.provider.to_string(),"context_window_tokens":131072,"api_key":"test-key",
            "display_text":"","system_prompt":self.request.system_prompt,"tools":self.request.tools,
        })).await?;
        let mut seq = 1;
        let mut text = String::new();
        let mut pending = String::new();
        let mut visible = false;
        let mut flush: Option<Instant> = None;
        let mut usage = Usage::default();
        let answer = loop {
            let event = frame(output.next_line().await?, "run", seq)?;
            seq += 1;
            match event.kind.as_str() {
                "model_delta" if event.data["channel"] == "text" => {
                    let delta = event.data["text"].as_str().ok_or("missing text delta")?;
                    text.push_str(delta);
                    if text.len() > 64 << 10 {
                        return Err("Octet reply exceeded text budget".into());
                    }
                    if !visible && "NO_RESPONSE".starts_with(text.trim()) {
                        continue;
                    }
                    pending.push_str(if visible { delta } else { &text });
                    visible = true;
                    reply.parts = Some(vec![text_part(text.clone())]);
                    if pending.len() >= 2048
                        || flush.is_none_or(|last| last.elapsed() >= Duration::from_millis(40))
                    {
                        reply = append_delta(&state, reply, std::mem::take(&mut pending))?;
                        flush = Some(Instant::now());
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
                "final_result" | "protocol_error" | "tool_call" | "tool_start" | "tool_finish" => {
                    return Err(format!("unsupported Octet fixture event {}", event.kind).into());
                }
                _ => {}
            }
        };
        drop(input);
        if !worker.wait().await?.success() {
            return Err("Octet worker exited unsuccessfully".into());
        }
        if !pending.is_empty() {
            reply = append_delta(&state, reply, pending)?;
        }
        let final_text = if answer.is_empty() { text } else { answer };
        if final_text.len() > 64 << 10 {
            return Err("Octet reply exceeded text budget".into());
        }
        let silent = final_text.trim() == "NO_RESPONSE";
        let parts = if silent {
            Vec::new()
        } else if final_text.contains("```") {
            vec![text_part(polymux_chatstyle::tidy(&final_text))]
        } else {
            final_text
                .split("\n\n")
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| text_part(polymux_chatstyle::tidy(part)))
                .collect()
        };
        if !silent && parts.is_empty() {
            return Err("empty Octet reply".into());
        }
        reply.parts = Some(parts);
        reply.status = if silent { "silent" } else { "done" }.to_owned();
        let mut store = state.lock().unwrap();
        run.status = "completed".to_owned();
        run.activity.clear();
        run.summary = "Reply complete".to_owned();
        run.outcome = Some(if silent { "silent" } else { "reply" }.to_owned());
        run.finished_at = Some(store.timestamp()?);
        run.tool_id = None;
        store.finalize_direct_text(
            reply_event("message.done", &reply, Some(usage)),
            reply,
            &mut run,
        )?;
        store.presence(thread, false)?;
        store.finish_job(job)?;
        Ok(())
    }
}

fn text_part(text: String) -> Part {
    Part {
        kind: "text".to_owned(),
        text: Some(text),
        ..Default::default()
    }
}

fn reply_event(kind: &str, reply: &Message, usage: Option<Usage>) -> MessageEvent {
    MessageEvent {
        conversation_id: reply.thread_id.clone(),
        kind: kind.to_owned(),
        message_id: Some(reply.id.clone()),
        agent_id: reply.agent_id.clone(),
        run_id: reply.run_id.clone(),
        usage,
        ..Default::default()
    }
}

fn append_delta(state: &State, reply: Message, text: String) -> Result<Message> {
    let event = MessageEvent {
        text: Some(text),
        ..reply_event("message.delta", &reply, None)
    };
    Ok(state.lock().unwrap().append_message(event, reply)?)
}

async fn send(input: &mut tokio::process::ChildStdin, value: Value) -> Result<()> {
    let mut frame = serde_json::to_vec(&value)?;
    frame.push(b'\n');
    input.write_all(&frame).await?;
    Ok(())
}

#[derive(Deserialize)]
struct Frame {
    protocol_version: u32,
    request_id: String,
    seq: u64,
    #[serde(rename = "type")]
    kind: String,
    data: Value,
}

fn frame(line: Option<String>, id: &str, seq: u64) -> Result<Frame> {
    let line = line.ok_or("Octet worker closed before settlement")?;
    if line.len() > 1 << 20 {
        return Err("oversized Octet frame".into());
    }
    let frame: Frame = serde_json::from_str(&line)?;
    if frame.protocol_version != 1 || frame.request_id != id || frame.seq != seq {
        return Err("unexpected Octet frame identity".into());
    }
    Ok(frame)
}
