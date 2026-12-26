//! One Octet worker process per profile, serving every turn that runs at once.
//!
//! The worker stays a separate binary, so a crash stays out of the server. Each
//! turn is a task inside it, every frame carries the turn's id, and stopping a
//! turn ends only that task. If the process dies, every turn it was running sees
//! its stream close, which the host settles as it settled a dead per-turn
//! worker; the next turn starts a fresh process. A turn whose credential the
//! worker can only hold process-wide gets a process of its own.
use super::{HELLO_EOF, Result, json};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command as Process},
    sync::{mpsc, oneshot},
};

/// The live shared worker of each (binary, directory); the last turn using one stops it.
fn registry() -> &'static Mutex<HashMap<(PathBuf, PathBuf), Weak<Worker>>> {
    static WORKERS: OnceLock<Mutex<HashMap<(PathBuf, PathBuf), Weak<Worker>>>> = OnceLock::new();
    WORKERS.get_or_init(Default::default)
}

pub(crate) struct Worker {
    commands: mpsc::UnboundedSender<Command>,
    ids: AtomicU64,
}

enum Command {
    Hello(oneshot::Sender<Result<Value>>),
    Begin {
        id: Arc<str>,
        request: Vec<u8>,
        sink: mpsc::UnboundedSender<Line>,
        started: oneshot::Sender<Result<()>>,
    },
    Frame(Arc<str>, Vec<u8>),
    Abort(Arc<str>),
}

/// What a turn hears from the worker.
enum Line {
    Frame(String),
    /// The turn's task ended, successfully or not.
    End(bool),
}

impl Worker {
    /// The worker every turn of this profile shares, spawned on first use.
    pub(crate) fn shared(binary: &Path, dir: &Path) -> Arc<Self> {
        let key = (binary.to_owned(), dir.to_owned());
        let mut workers = registry().lock().unwrap_or_else(|error| error.into_inner());
        if let Some(worker) = workers.get(&key).and_then(Weak::upgrade) {
            return worker;
        }
        workers.retain(|_, worker| worker.strong_count() > 0);
        let worker = Self::dedicated(binary, dir);
        workers.insert(key, Arc::downgrade(&worker));
        worker
    }

    /// A process for the turns that hold this handle, shared with nobody else.
    pub(crate) fn dedicated(binary: &Path, dir: &Path) -> Arc<Self> {
        let (commands, inbox) = mpsc::unbounded_channel();
        tokio::spawn(supervise(binary.to_owned(), dir.to_owned(), inbox));
        Arc::new(Self {
            commands,
            ids: AtomicU64::new(0),
        })
    }

    /// The handshake the running process answered, spawning it if needed.
    pub(crate) async fn hello(&self) -> Result<Value> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(Command::Hello(reply))
            .map_err(|_| HELLO_EOF)?;
        answer.await.map_err(|_| HELLO_EOF)?
    }

    /// Starts one turn; its frames come back on the returned output.
    pub(crate) async fn begin(self: &Arc<Self>, mut request: Value) -> Result<(Input, Output)> {
        let id: Arc<str> = format!("t{}", self.ids.fetch_add(1, Ordering::Relaxed)).into();
        request["turn_id"] = json!(&*id);
        let mut encoded = serde_json::to_vec(&request)?;
        encoded.push(b'\n');
        drop(request);
        let (sink, lines) = mpsc::unbounded_channel();
        let (started, ready) = oneshot::channel();
        self.commands
            .send(Command::Begin {
                id: id.clone(),
                request: encoded,
                sink,
                started,
            })
            .map_err(|_| HELLO_EOF)?;
        ready.await.map_err(|_| HELLO_EOF)??;
        let input = Input {
            commands: self.commands.clone(),
            id,
        };
        let output = Output {
            lines,
            input: input.clone(),
            ended: None,
            _worker: self.clone(),
        };
        Ok((input, output))
    }
}

/// Writes one turn's frames to the worker.
#[derive(Clone)]
pub(crate) struct Input {
    commands: mpsc::UnboundedSender<Command>,
    id: Arc<str>,
}

impl Input {
    pub(crate) fn send(&self, mut frame: Value) -> Result<()> {
        frame["turn_id"] = json!(&*self.id);
        let mut encoded = serde_json::to_vec(&frame)?;
        encoded.push(b'\n');
        self.commands
            .send(Command::Frame(self.id.clone(), encoded))
            .map_err(|_| "Octet worker exited".into())
    }

    /// Ends this turn only: its provider stream drops and its journal closes.
    pub(crate) fn abort(&self) {
        let _ = self.commands.send(Command::Abort(self.id.clone()));
    }
}

/// Reads one turn's frames; dropping it before the turn ends stops the turn.
pub(crate) struct Output {
    lines: mpsc::UnboundedReceiver<Line>,
    input: Input,
    ended: Option<bool>,
    _worker: Arc<Worker>,
}

impl Output {
    /// The next frame, or `None` once the turn's task or the whole worker ended.
    pub(crate) async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        if self.ended.is_some() {
            return Ok(None);
        }
        match self.lines.recv().await {
            Some(Line::Frame(line)) => Ok(Some(line)),
            Some(Line::End(ok)) => {
                self.ended = Some(ok);
                Ok(None)
            }
            None => {
                self.ended = Some(false);
                Ok(None)
            }
        }
    }

    /// Waits for the turn's task to end, as the host waited for a per-turn worker to exit.
    pub(crate) async fn finish(&mut self) -> bool {
        while self.ended.is_none() {
            let _ = self.next_line().await;
        }
        self.ended == Some(true)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if self.ended.is_none() {
            self.input.abort();
        }
    }
}

/// The routing id a worker frame leads with.
fn turn_of(line: &str) -> Option<&str> {
    let rest = line.strip_prefix(r#"{"turn_id":""#)?;
    rest.get(..rest.find('"')?)
}

#[derive(Default)]
struct Running {
    child: Option<Child>,
    stdin: Option<mpsc::UnboundedSender<Vec<u8>>>,
    stdout: Option<mpsc::UnboundedReceiver<String>>,
    hello: Option<Value>,
    turns: HashMap<Arc<str>, mpsc::UnboundedSender<Line>>,
}

async fn supervise(binary: PathBuf, dir: PathBuf, mut inbox: mpsc::UnboundedReceiver<Command>) {
    let mut proc = Running::default();
    loop {
        tokio::select! {
            command = inbox.recv() => {
                let Some(command) = command else { break };
                match command {
                    Command::Hello(reply) => {
                        let _ = reply.send(proc.ensure(&binary, &dir).await);
                    }
                    Command::Begin { id, request, sink, started } => {
                        let accepted = proc.ensure(&binary, &dir).await.map(|_| {
                            proc.turns.insert(id, sink);
                            proc.write(request);
                        });
                        let _ = started.send(accepted);
                    }
                    Command::Frame(id, frame) => {
                        if proc.turns.contains_key(&id) {
                            proc.write(frame);
                        }
                    }
                    Command::Abort(id) => {
                        if proc.turns.remove(&id).is_some() {
                            proc.write(format!("{}\n", json!({"turn_id": &*id, "type": "abort"})).into_bytes());
                        }
                    }
                }
            }
            line = next(&mut proc.stdout) => match line {
                Some(line) => proc.route(line),
                // Every turn sees its stream close; the next one starts a fresh process.
                None => proc.stop().await,
            },
        }
    }
    proc.stop().await;
}

async fn next(stdout: &mut Option<mpsc::UnboundedReceiver<String>>) -> Option<String> {
    match stdout {
        Some(lines) => lines.recv().await,
        None => std::future::pending().await,
    }
}

impl Running {
    async fn ensure(&mut self, binary: &Path, dir: &Path) -> Result<Value> {
        if self.child.is_none() {
            self.spawn(binary, dir).await?;
        }
        self.hello.clone().ok_or_else(|| HELLO_EOF.into())
    }

    async fn spawn(&mut self, binary: &Path, dir: &Path) -> Result<()> {
        let mut child = Process::new(binary)
            .current_dir(dir)
            .env_clear()
            .env("HOME", dir)
            .env("PATH", "/usr/bin:/bin")
            .env("OCTET_CACHE_WARMING", "off")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().ok_or("missing worker stdin")?;
        let stdout = child.stdout.take().ok_or("missing worker stdout")?;
        let (input, mut outbox) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            while let Some(bytes) = outbox.recv().await {
                if stdin.write_all(&bytes).await.is_err() {
                    return;
                }
            }
        });
        let (lines, received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if lines.send(line).is_err() {
                    return;
                }
            }
        });
        self.child = Some(child);
        self.stdin = Some(input);
        self.stdout = Some(received);
        self.write(
            format!(
                "{}\n",
                json!({"protocol_version":1,"request_id":"hello","command":"hello"})
            )
            .into_bytes(),
        );
        let hello = match next(&mut self.stdout).await {
            Some(line) => serde_json::from_str::<Value>(&super::wire(Some(line))?)?,
            None => {
                self.stop().await;
                return Err(HELLO_EOF.into());
            }
        };
        self.hello = Some(hello);
        Ok(())
    }

    fn write(&self, bytes: Vec<u8>) {
        if let Some(stdin) = &self.stdin {
            let _ = stdin.send(bytes);
        }
    }

    fn route(&mut self, line: String) {
        let Some(id) = turn_of(&line).map(Arc::<str>::from) else {
            return;
        };
        if line.contains(r#""type":"turn_end""#)
            && let Ok(end) = serde_json::from_str::<Value>(&line)
            && end["type"] == "turn_end"
        {
            if let Some(sink) = self.turns.remove(&id) {
                let _ = sink.send(Line::End(end["ok"] == true));
            }
            return;
        }
        if let Some(sink) = self.turns.get(&id)
            && sink.send(Line::Frame(line)).is_err()
        {
            self.turns.remove(&id);
        }
    }

    async fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
        }
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::turn_of;

    #[test]
    fn reads_the_leading_turn_id() {
        assert_eq!(turn_of(r#"{"turn_id":"t3","type":"slot"}"#), Some("t3"));
        assert_eq!(turn_of(r#"{"type":"slot","turn_id":"t3"}"#), None);
        assert_eq!(turn_of(r#"{"turn_id":"t3"#), None);
    }
}
