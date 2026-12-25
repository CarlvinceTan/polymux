//! Go's coding tools, `read`, `write`, `edit` and `bash`, copied from PiG's
//! `durable/tools` and scoped to the folder a bot works in. Relative paths
//! resolve against that folder, exactly as Go's node execution environment
//! does; `bash` runs in its own process group with the bot's proxy and SSH
//! environment, so a stop can end it.
use super::directory::{self, FIND, LS};
use super::image;
use super::output::{self, Diagnostic, Rendered};
use super::{Result, State};
use crate::stop::Turns;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

pub(crate) const READ: &str = "read";
pub(crate) const WRITE: &str = "write";
pub(crate) const EDIT: &str = "edit";
pub(crate) const BASH: &str = "bash";

/// The file, directory and shell tools.
pub(crate) const HANDLED: [&str; 6] = [READ, WRITE, EDIT, BASH, FIND, LS];

/// Whether a tool of this name exists.
pub(crate) fn handles(name: &str) -> bool {
    HANDLED.contains(&name)
}

/// What a tool answers: the text the model reads, and any images that ride with it.
pub(crate) struct Reply {
    pub(crate) text: String,
    pub(crate) images: Vec<Image>,
}

/// One image a `read` returns, as the base64 of the file.
pub(crate) struct Image {
    pub(crate) mime: String,
    pub(crate) data: String,
}

impl From<String> for Reply {
    fn from(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
        }
    }
}

/// The tool declarations, copied from PiG's `durable/tools` and coding agent.
pub(crate) fn schemas(tools: &[&str]) -> Vec<Value> {
    let mut out = Vec::new();
    for name in tools {
        let source = match *name {
            READ => READ_JSON,
            WRITE => WRITE_JSON,
            EDIT => EDIT_JSON,
            BASH => BASH_JSON,
            FIND => directory::FIND_JSON,
            LS => directory::LS_JSON,
            _ => continue,
        };
        if let Ok(value) = serde_json::from_str(source) {
            out.push(value);
        }
    }
    out
}

const READ_JSON: &str = r#"{"name":"read","description":"Read the contents of a file. Supports text files and images (jpg, png, gif, webp). Images are sent as attachments. For text files, output is truncated to 2000 lines or 50KB (whichever is hit first). Use offset/limit for large files. When you need the full file, continue with offset until complete.","parameters":{"type":"object","properties":{"path":{"type":"string","description":"Path to the file to read (relative or absolute)"},"offset":{"type":"number","description":"Line number to start reading from (1-indexed)"},"limit":{"type":"number","description":"Maximum number of lines to read"}},"required":["path"]}}"#;

const WRITE_JSON: &str = r#"{"name":"write","description":"Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.","parameters":{"type":"object","properties":{"path":{"type":"string","description":"Path to the file to write (relative or absolute)"},"content":{"type":"string","description":"Content to write to the file"}},"required":["path","content"]}}"#;

const EDIT_JSON: &str = r#"{"name":"edit","description":"Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes.","parameters":{"type":"object","properties":{"path":{"type":"string","description":"Path to the file to edit (relative or absolute)"},"edits":{"type":"array","items":{"type":"object","properties":{"oldText":{"type":"string","description":"Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call."},"newText":{"type":"string","description":"Replacement text for this targeted edit."}},"required":["oldText","newText"]},"description":"One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead."}},"required":["path","edits"]}}"#;

const BASH_JSON: &str = r#"{"name":"bash","description":"Execute a bash command in the current working directory. Returns combined stdout and stderr. Output is truncated to last 2000 lines or 50KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.","parameters":{"type":"object","properties":{"command":{"type":"string","description":"Bash command to execute"},"timeout":{"type":"number","description":"Timeout in seconds (optional, no default timeout)"}},"required":["command"]}}"#;

/// The environment a bot's commands run with, read from the server's secret
/// proxy and SSH key agent at the moment a command starts.
#[derive(Clone, Default)]
pub(crate) struct ShellEnv(Option<Arc<dyn Fn(&str) -> Vec<(String, String)> + Send + Sync>>);

impl ShellEnv {
    /// Go's `shellEnv`: the proxy's addresses and then the key agent's socket,
    /// which wins when both name a variable.
    pub(crate) fn values(&self, owner: &str) -> Vec<(String, String)> {
        match &self.0 {
            Some(env) => env(owner),
            None => Vec::new(),
        }
    }
}

#[cfg(unix)]
impl ShellEnv {
    pub(crate) fn new(
        proxy: Option<Arc<crate::proxy::Proxy>>,
        ssh: Option<Arc<crate::sshagent::Agent>>,
    ) -> Self {
        Self(Some(Arc::new(move |owner: &str| {
            let mut values: Vec<(String, String)> = proxy
                .as_ref()
                .map(|p| p.env(owner))
                .unwrap_or_default()
                .into_iter()
                .collect();
            if let Some(socket) = ssh.as_ref().and_then(|agent| agent.env(owner)) {
                for (name, value) in socket {
                    values.retain(|(existing, _)| *existing != name);
                    values.push((name, value));
                }
            }
            values
        })))
    }
}

/// One turn's file and shell tools.
pub(crate) struct Tools<'a> {
    pub(crate) state: State,
    /// The folder relative paths resolve against and commands run in.
    pub(crate) cwd: PathBuf,
    pub(crate) turns: Arc<Turns>,
    /// The conversation a running shell is stopped with.
    pub(crate) thread: &'a str,
    /// The bot whose proxy token and SSH keys a command runs with.
    pub(crate) agent: &'a str,
    pub(crate) env: Vec<(String, String)>,
    /// Whether the turn's model takes images.
    pub(crate) vision: bool,
    /// The run and call a command can leave for the background when a message waits.
    pub(crate) run: Option<&'a str>,
    pub(crate) call: &'a str,
}

impl Tools<'_> {
    /// Runs one file or shell tool, answering Go's tool result text.
    pub(crate) async fn execute(&self, name: &str, args: &RawValue) -> Result<Reply> {
        let outcome = match name {
            READ => self.read(args),
            WRITE => self.write(args).map(Reply::from),
            EDIT => self.edit(args).map(Reply::from),
            BASH => self.bash(args).await.map(Reply::from),
            LS => directory::ls(&self.cwd, args).map(Reply::from),
            FIND => directory::find(&self.cwd, args).map(Reply::from),
            _ => Err("unsupported file or shell tool".into()),
        };
        // A thrown error reaches the model as an error diagnostic; a result that
        // already carries its own text (a failed command, a directory tool) does not.
        outcome.map_err(|error| {
            if error.is::<Rendered>() {
                error
            } else {
                Box::new(Rendered(output::render(
                    "",
                    &[Diagnostic::new("error", error.to_string())],
                ))) as Box<dyn std::error::Error + Send + Sync>
            }
        })
    }

    /// Go's `executeWrite`: the file and its parent directories, then a receipt.
    fn write(&self, args: &RawValue) -> Result<String> {
        let input: WriteInput = serde_json::from_str(args.get())?;
        let path = resolve(&self.cwd, &input.path);
        mutation_guard(&path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| node_error(&error, "mkdir", &parent.display().to_string()))?;
        }
        std::fs::write(&path, input.content.as_bytes())
            .map_err(|error| node_error(&error, "open", &path.display().to_string()))?;
        self.saved(&input.path)?;
        Ok(format!("Successfully wrote to {}", input.path))
    }

    /// Go's `executeEdit`: exact text replacement, keeping the file's line endings.
    fn edit(&self, args: &RawValue) -> Result<String> {
        let input = edit_input(args)?;
        let path = resolve(&self.cwd, &input.path);
        mutation_guard(&path)?;
        let access = |error: &std::io::Error| -> String {
            format!(
                "Could not edit file: {}. Error code: {}.",
                input.path,
                file_error_code(error)
            )
        };
        let info = std::fs::metadata(&path).map_err(|error| access(&error))?;
        if !info.is_file() {
            return Err(format!("Could not edit file: {}. Path is not a file.", input.path).into());
        }
        let bytes = std::fs::read(&path).map_err(|error| access(&error))?;
        let raw = String::from_utf8_lossy(&bytes).into_owned();
        let (bom, content) = strip_bom(&raw);
        let ending = line_ending(content);
        let normalized = normalize_to_lf(content);
        let applied = apply_edits(&normalized, &input.edits, &input.path)?;
        let final_content = format!("{bom}{}", restore_endings(&applied, &ending));
        std::fs::write(&path, final_content.as_bytes()).map_err(|error| access(&error))?;
        self.saved(&input.path)?;
        Ok(format!(
            "Successfully replaced {} block(s) in {}.",
            input.edits.len(),
            input.path
        ))
    }

    /// Go's `fileActivity`: a saved skill or instructions file reports itself.
    fn saved(&self, path: &str) -> Result<()> {
        let Some((kind, label)) = file_activity(path) else {
            return Ok(());
        };
        let mut store = self.state.lock().unwrap();
        store.activity(self.thread, kind, path, &label)?;
        Ok(())
    }

    /// Go's `readFile`: a text file's selected lines, or an image.
    fn read(&self, args: &RawValue) -> Result<Reply> {
        let input: ReadInput = serde_json::from_str(args.get())?;
        let path = read_path(&self.cwd, &input.path);
        let shown = path.display().to_string();
        // Go's FileInfo refuses what is neither a file, a folder nor a link, such as a pipe
        // or a socket, before anything opens it; opening a pipe would wait for a writer.
        #[cfg(unix)]
        if let Ok(info) = std::fs::symlink_metadata(&path) {
            let kind = info.file_type();
            if !(kind.is_file() || kind.is_dir() || kind.is_symlink()) {
                return Err("Unsupported file type".into());
            }
        }
        let bytes = std::fs::read(&path).map_err(|error| {
            if error.raw_os_error() == Some(21) {
                "EISDIR: illegal operation on a directory, read".to_owned()
            } else {
                node_error(&error, "open", &shown)
            }
        })?;
        match image::detect(&bytes) {
            None => read_text(&bytes, &input).map(Reply::from),
            Some(mime) => read_image(&bytes, mime, &input.path, self.vision),
        }
    }

    /// Go's `bash`: one command in the agent's folder, in its own process group.
    async fn bash(&self, args: &RawValue) -> Result<String> {
        let input: BashInput = serde_json::from_str(args.get())?;
        if let Some(timeout) = input.timeout {
            if !(timeout.is_finite() && timeout > 0.0) {
                return Err("Invalid timeout: must be a finite number of seconds".into());
            }
        }
        if !self.cwd.is_dir() {
            return Err(format!(
                "Working directory does not exist: {}\nCannot execute bash commands.",
                self.cwd.display()
            )
            .into());
        }
        #[cfg(unix)]
        let mut command = tokio::process::Command::new("/bin/bash");
        #[cfg(unix)]
        command.arg("-c").arg(&input.command);
        // Windows has no /bin/bash: Git for Windows' bash on PATH runs the command,
        // and merges stderr into stdout itself since there is no dup2 hook.
        #[cfg(windows)]
        let mut command = tokio::process::Command::new("bash");
        #[cfg(windows)]
        command
            .arg("-c")
            .arg(format!("exec 2>&1\n{}", input.command))
            .creation_flags(crate::sys::SUSPENDED);
        command
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        for (name, value) in &self.env {
            command.env(name, value);
        }
        // A process group of its own, with stderr on stdout's pipe, so the output
        // is the combined stream and a stop reaches everything the command started.
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(1, 2) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let group = crate::sys::adopt(child.id())?;
        let pid = child.id().unwrap_or_default();
        let guard = self.turns.began_shell(self.thread, self.agent, pid);
        // The command belongs to a task of its own, so it can outlive this call when a
        // waiting message moves it to the background.
        let mut kill = KillGroup { pid, armed: true };
        let mut stdout = child.stdout.take().ok_or("missing shell output")?;
        let seen = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let reader = {
            let seen = seen.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt as _;
                let mut chunk = [0u8; 8192];
                while let Ok(read) = stdout.read(&mut chunk).await {
                    if read == 0 {
                        break;
                    }
                    seen.lock().unwrap().extend_from_slice(&chunk[..read]);
                }
            })
        };
        let timeout = input.timeout;
        let mut job = tokio::spawn(async move {
            // The group lives as long as the command; on Windows closing it ends stragglers.
            let _group = group;
            let deadline = timeout
                .map(|seconds| tokio::time::Instant::now() + Duration::from_secs_f64(seconds));
            let mut timed_out = false;
            let status = match deadline {
                None => child.wait().await,
                Some(deadline) => match tokio::time::timeout_at(deadline, child.wait()).await {
                    Ok(status) => status,
                    Err(_) => {
                        kill_group(pid);
                        timed_out = true;
                        child.wait().await
                    }
                },
            };
            let _ = reader.await;
            let quiet = guard.quiet();
            drop(guard);
            Done {
                status,
                timed_out,
                quiet,
            }
        });
        let started = tokio::time::Instant::now();
        let mut poll = tokio::time::interval_at(started + SHELL_POLL, SHELL_POLL);
        let done = loop {
            tokio::select! {
                done = &mut job => break done.map_err(|error| error.to_string())?,
                _ = poll.tick(), if self.run.is_some() => {
                    let Some(run) = self.run else { continue };
                    if started.elapsed() < SHELL_YIELD
                        || !self.state.lock().unwrap().has_steers(run).unwrap_or(false)
                    {
                        continue;
                    }
                    kill.armed = false;
                    let partial = tail_text(&seen.lock().unwrap());
                    let owner = Owner {
                        state: self.state.clone(),
                        run: run.to_owned(),
                        thread: self.thread.to_owned(),
                        agent: self.agent.to_owned(),
                        call: self.call.to_owned(),
                        command: input.command.clone(),
                    };
                    let fork = crate::maintenance::Fork::new();
                    tokio::spawn(async move {
                        let done = job.await;
                        let (text, failed, quiet) = match done {
                            Ok(done) => {
                                let code = done.status.as_ref().ok().and_then(exit_code);
                                let failed = done.timed_out || code != Some(0);
                                let mut text = tail_text(&seen.lock().unwrap());
                                if done.timed_out {
                                    text.push('\n');
                                    text.push_str(&timeout_text(timeout));
                                } else if failed {
                                    text.push('\n');
                                    text.push_str(&exit_text(code));
                                }
                                (text, failed, done.quiet)
                            }
                            Err(error) => (error.to_string(), true, false),
                        };
                        if !quiet {
                            let queued = owner.state.lock().unwrap().queue_shell(
                                &owner.run,
                                &owner.thread,
                                &owner.agent,
                                &owner.call,
                                &owner.command,
                                &text,
                                failed,
                            );
                            if let Err(error) = queued {
                                eprintln!("level=ERROR msg=\"report background command\" run={} error={error}", owner.run);
                            }
                        }
                        drop(fork);
                    });
                    return Ok(shell_notice(&partial));
                }
            }
        };
        kill.armed = false;
        let status = done.status?;
        let timed_out = done.timed_out;
        let bytes = std::mem::take(&mut *seen.lock().unwrap());
        let code = exit_code(&status);
        // Output past the limits is kept whole in a file; the model sees its tail.
        let spill = spill_output(&bytes);
        let decoded = String::from_utf8_lossy(&bytes);
        let decoded = decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded);
        let tail = output::bound_tail(decoded);
        let mut diagnostics = Vec::new();
        if let Some(path) = &spill {
            diagnostics.push(Diagnostic::new("info", format!("Full output: {path}")));
        }
        let failed = timed_out || code != Some(0);
        if timed_out {
            diagnostics.push(Diagnostic::new("error", timeout_text(input.timeout)));
        } else if failed {
            diagnostics.push(Diagnostic::new("error", exit_text(code)));
        }
        if tail.dropped_bytes > 0 {
            diagnostics.push(Diagnostic::new(
                "warn",
                format!(
                    "Output truncated to its end: {} lines, {} bytes dropped",
                    tail.dropped_lines, tail.dropped_bytes
                ),
            ));
        }
        let text = output::sanitize(&tail.text);
        let rendered = output::render(&text, &diagnostics);
        if failed {
            return Err(Box::new(Rendered(rendered)));
        }
        Ok(if rendered.is_empty() {
            "(no tool output)".to_owned()
        } else {
            rendered
        })
    }
}

#[derive(Deserialize)]
struct ReadInput {
    path: String,
    #[serde(default)]
    offset: Option<f64>,
    #[serde(default)]
    limit: Option<f64>,
}

#[derive(Deserialize)]
struct WriteInput {
    path: String,
    content: String,
}

#[derive(Deserialize)]
struct BashInput {
    command: String,
    #[serde(default)]
    timeout: Option<f64>,
}

#[derive(Deserialize)]
struct EditInput {
    path: String,
    edits: Vec<Edit>,
}

#[derive(Deserialize)]
struct Edit {
    #[serde(rename = "oldText")]
    old: String,
    #[serde(rename = "newText")]
    new: String,
}

fn timeout_text(timeout: Option<f64>) -> String {
    match timeout {
        Some(seconds) => format!("Command timed out after {} seconds", number(seconds)),
        None => "Command timed out".to_owned(),
    }
}

fn exit_text(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("Command exited with code {code}"),
        None => "Command ended without an exit code".to_owned(),
    }
}

/// Go's `readText`: the requested lines of a text file, bounded at the head
/// limits with the notes that tell the model how to continue.
fn read_text(bytes: &[u8], input: &ReadInput) -> Result<String> {
    let decoded = String::from_utf8_lossy(bytes);
    let text = decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded);
    let lines: Vec<&str> = text.split('\n').collect();
    let total = lines.len() as f64;
    let start_line = match input.offset {
        Some(offset) if offset != 0.0 && !offset.is_nan() => (offset - 1.0).max(0.0),
        _ => 0.0,
    };
    let display = start_line + 1.0;
    let slice_start = start_line.trunc();
    if start_line >= total {
        return Err(format!(
            "Offset {} is beyond end of file ({} lines total)",
            number(input.offset.unwrap_or(0.0)),
            lines.len()
        )
        .into());
    }
    let mut selected = total - slice_start;
    let mut user_limited = f64::NAN;
    if let Some(limit) = input.limit {
        let end_line = (start_line + limit).min(total);
        user_limited = end_line - start_line;
        let relative_end = end_line.trunc();
        let slice_end = if relative_end < 0.0 {
            (total + relative_end).max(0.0)
        } else {
            relative_end
        };
        selected = (slice_end - slice_start).max(0.0);
    }
    let empty = selected == 0.0;
    let first = slice_start as usize;
    let chosen = if empty {
        Vec::new()
    } else {
        lines[first..first + selected as usize].to_vec()
    };
    let head = chosen.join("\n");
    let mut diagnostics = Vec::new();
    let mut shown = head.clone();
    let cut = output::truncate_head(&head, output::MAX_BYTES, output::MAX_LINES);
    if cut.first_line_exceeds {
        // The start of the line, cut at the byte limit on a character boundary.
        let line = chosen.first().copied().unwrap_or("");
        let size = if start_line == start_line.trunc() {
            line.len()
        } else {
            0
        };
        let mut end = output::MAX_BYTES.min(line.len());
        while end > 0 && !line.is_char_boundary(end) {
            end -= 1;
        }
        shown = line[..end].to_owned();
        diagnostics.push(Diagnostic::new(
            "warn",
            format!(
                "Line {} is {}, exceeds the {} limit; showing its first {}. Use bash: sed -n '{}p' {} | tail -c +{}",
                number(display),
                output::format_size(size),
                output::format_size(output::MAX_BYTES),
                output::format_size(end),
                number(display),
                input.path,
                end + 1
            ),
        ));
    } else if cut.truncated {
        shown = cut.content.clone();
        let end_display = display + cut.output_lines as f64 - 1.0;
        let limit = if cut.by_lines {
            String::new()
        } else {
            format!(" ({} limit)", output::format_size(output::MAX_BYTES))
        };
        diagnostics.push(Diagnostic::new(
            "info",
            format!(
                "Showing lines {}-{} of {}{limit}. Use offset={} to continue.",
                number(display),
                number(end_display),
                lines.len(),
                number(end_display + 1.0)
            ),
        ));
    } else if !user_limited.is_nan() && start_line + user_limited < total {
        diagnostics.push(Diagnostic::new(
            "info",
            format!(
                "{} more lines in file. Use offset={} to continue.",
                number(total - (start_line + user_limited)),
                number(start_line + user_limited + 1.0)
            ),
        ));
    }
    let rendered = output::render(&shown, &diagnostics);
    Ok(if rendered.is_empty() {
        "(no tool output)".to_owned()
    } else {
        rendered
    })
}

/// Go's `readImage` without an image processor: an inline format within the
/// model's limits goes through as it is, anything else says why it cannot.
fn read_image(bytes: &[u8], mime: &str, path: &str, vision: bool) -> Result<Reply> {
    use base64::Engine as _;
    let size = bytes.len() as u64;
    let refuse = |message: String| -> Result<Reply> { Err(message.into()) };
    if !image::inline(mime) {
        return refuse(format!(
            "{path} is an image ({mime}) that needs converting, and no image processor is configured"
        ));
    }
    let unshrinkable = "and no image processor is configured to shrink it";
    if image::base64_length(size) > image::MAX_BASE64 {
        return refuse(format!(
            "{path} is an image ({mime}) of {}, too large to send, {unshrinkable}",
            output::format_size(bytes.len())
        ));
    }
    let Some((width, height)) = image::dimensions(bytes, mime) else {
        return refuse(format!(
            "{path} is an image ({mime}) whose size cannot be read"
        ));
    };
    if width > image::MAX_WIDTH as u64 || height > image::MAX_HEIGHT as u64 {
        return refuse(format!(
            "{path} is an image ({mime}) of {width}x{height}, larger than {}x{}, {unshrinkable}",
            image::MAX_WIDTH,
            image::MAX_HEIGHT
        ));
    }
    let mut message = format!("Read image file [{mime}].");
    if !vision {
        message
            .push_str(" The current model does not support images; it sees a placeholder instead.");
        // PiG's provider layer swaps the image for this placeholder; the model
        // would not see it anyway, so none is sent.
        return Ok(Reply {
            text: format!(
                "(tool image omitted: model does not support images)\n{}",
                output::render("", &[Diagnostic::new("info", message)])
            ),
            images: Vec::new(),
        });
    }
    Ok(Reply {
        text: output::render("", &[Diagnostic::new("info", message)]),
        images: vec![Image {
            mime: mime.to_owned(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        }],
    })
}

/// Go's `resolveReadToolPath`: the path, else the variants macOS gives names it
/// creates (a narrow no-break space before AM/PM, decomposed characters, a
/// curly apostrophe); the first that exists wins.
fn read_path(cwd: &Path, path: &str) -> PathBuf {
    use unicode_normalization::UnicodeNormalization as _;
    let resolved = resolve(cwd, path).display().to_string();
    let decomposed: String = resolved.nfd().collect();
    let meridiem = regex::Regex::new(r"(?i) (AM|PM)\.").unwrap();
    let variants = [
        resolved.clone(),
        meridiem
            .replace_all(&resolved, "\u{202F}${1}.")
            .into_owned(),
        decomposed.clone(),
        resolved.replace('\'', "\u{2019}"),
        decomposed.replace('\'', "\u{2019}"),
    ];
    for variant in &variants {
        if Path::new(variant).exists() {
            return PathBuf::from(variant);
        }
    }
    PathBuf::from(resolved)
}

/// Go's `spill_output`: output past the limits is kept whole in a log file,
/// and its path is reported to the model.
fn spill_output(bytes: &[u8]) -> Option<String> {
    let newlines = bytes.iter().filter(|byte| **byte == b'\n').count();
    let lines = newlines + usize::from(bytes.last().is_some_and(|byte| *byte != b'\n'));
    if bytes.len() <= output::MAX_BYTES && lines <= output::MAX_LINES {
        return None;
    }
    use crate::sys::{DirBuilderExt as _, OpenOptionsExt as _};
    use std::io::Write as _;
    let random = random_hex(22);
    let dir = std::env::temp_dir().join(format!("tmp-{}", &random[..6]));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).ok()?;
    let id = format!(
        "{}-{}-4{}-a{}-{}",
        &random[6..14],
        &random[14..18],
        &random[18..21],
        &random[21..22].repeat(3),
        random_hex(12)
    );
    let file = dir.join(format!("pi-output-{id}.log"));
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)
        .ok()?;
    out.write_all(bytes).ok()?;
    Some(file.display().to_string())
}

fn random_hex(length: usize) -> String {
    use ring::rand::{SecureRandom as _, SystemRandom};
    let mut bytes = vec![0u8; length.div_ceil(2)];
    let _ = SystemRandom::new().fill(&mut bytes);
    let mut text: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    text.truncate(length);
    text
}

/// Go's `toFileError` classes: how an edit reports a file it could not read or write.
fn file_error_code(error: &std::io::Error) -> &'static str {
    match error.raw_os_error() {
        Some(2) => "not_found",
        Some(1) | Some(13) => "permission_denied",
        Some(20) => "not_directory",
        Some(21) => "is_directory",
        Some(22) => "invalid",
        _ => "unknown",
    }
}

/// Go's file mutation queue resolves the real path first: a file under
/// something that is not a directory fails there, naming the whole path.
fn mutation_guard(path: &Path) -> Result<()> {
    for ancestor in path.ancestors().skip(1) {
        match std::fs::metadata(ancestor) {
            Ok(info) if !info.is_dir() => {
                return Err(
                    format!("ENOTDIR: not a directory, realpath '{}'", path.display()).into(),
                );
            }
            Ok(_) => break,
            Err(_) => continue,
        }
    }
    Ok(())
}

/// Node's error text for a failed file call: `ENOENT: no such file or
/// directory, open '/path'`.
pub(crate) fn node_error(error: &std::io::Error, call: &str, path: &str) -> String {
    let (code, text) = match error.raw_os_error() {
        Some(1) => ("EPERM", "operation not permitted"),
        Some(2) => ("ENOENT", "no such file or directory"),
        Some(13) => ("EACCES", "permission denied"),
        Some(17) => ("EEXIST", "file already exists"),
        Some(20) => ("ENOTDIR", "not a directory"),
        Some(21) => ("EISDIR", "illegal operation on a directory"),
        Some(28) => ("ENOSPC", "no space left on device"),
        Some(30) => ("EROFS", "read-only file system"),
        Some(66) => ("ENOTEMPTY", "directory not empty"),
        _ => return error.to_string(),
    };
    if path.is_empty() {
        format!("{code}: {text}, {call}")
    } else {
        format!("{code}: {text}, {call} '{path}'")
    }
}

/// Go's `prepareEditArguments` and `validateEditInput`: the shapes models send.
fn edit_input(args: &RawValue) -> Result<EditInput> {
    let invalid = || -> Box<dyn std::error::Error + Send + Sync> {
        "Edit tool input is invalid. edits must contain at least one replacement.".into()
    };
    let value: Value = serde_json::from_str(args.get())?;
    let object = value.as_object().ok_or_else(invalid)?;
    let path = object
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // edits may arrive as a JSON string, one object, or an array of objects.
    let mut candidates: Vec<Value> = match object.get("edits") {
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(items)) => items,
            Ok(single) if single_object(&single) => vec![single],
            _ => Vec::new(),
        },
        Some(Value::Array(items)) => items.clone(),
        Some(single) if single_object(single) => vec![single.clone()],
        _ => Vec::new(),
    };
    if let (Some(old), Some(new)) = (
        object.get("oldText").and_then(Value::as_str),
        object.get("newText").and_then(Value::as_str),
    ) {
        candidates.push(serde_json::json!({"oldText": old, "newText": new}));
    }
    let edits: Vec<Edit> = candidates
        .into_iter()
        .filter(|candidate| single_object(candidate))
        .filter_map(|candidate| serde_json::from_value(candidate).ok())
        .collect();
    if edits.is_empty() {
        return Err(invalid());
    }
    Ok(EditInput { path, edits })
}

/// Whether a value is an edit: an object with string `oldText` and `newText`.
fn single_object(value: &Value) -> bool {
    value.as_object().is_some_and(|edit| {
        edit.get("oldText").is_some_and(Value::is_string)
            && edit.get("newText").is_some_and(Value::is_string)
    })
}

/// Go's `applyEditsToNormalizedContent`: each old text is found exactly or, when any
/// edit needs it, in a form with smart quotes, Unicode dashes and spaces and
/// trailing blanks normalised; matches must be unique and disjoint, and lines
/// no edit touches keep their original bytes.
fn apply_edits(content: &str, edits: &[Edit], path: &str) -> Result<String> {
    let total = edits.len();
    let normalised: Vec<(String, String)> = edits
        .iter()
        .map(|edit| (normalize_to_lf(&edit.old), normalize_to_lf(&edit.new)))
        .collect();
    for (index, (old, _)) in normalised.iter().enumerate() {
        if old.is_empty() {
            return Err(if total == 1 {
                format!("oldText must not be empty in {path}.")
            } else {
                format!("edits[{index}].oldText must not be empty in {path}.")
            }
            .into());
        }
    }
    let fuzzy_content = fuzzy_form(content);
    let needs_fuzzy = normalised.iter().any(|(old, _)| {
        !content.contains(old.as_str()) && fuzzy_content.contains(&fuzzy_form(old))
    });
    let base: &str = if needs_fuzzy { &fuzzy_content } else { content };
    let mut matched: Vec<Matched> = Vec::with_capacity(total);
    for (index, (old, new)) in normalised.iter().enumerate() {
        // Exact text first; the normalised form only when the base is normalised.
        let (at, length) = match base.find(old.as_str()) {
            Some(at) => (at, old.len()),
            None => {
                let fuzzy_old = fuzzy_form(old);
                match fuzzy_content_find(base, &fuzzy_old) {
                    Some(at) => (at, fuzzy_old.len()),
                    None => {
                        return Err(if total == 1 {
                            format!(
                                "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
                            )
                        } else {
                            format!(
                                "Could not find edits[{index}] in {path}. The oldText must match exactly including all whitespace and newlines."
                            )
                        }
                        .into());
                    }
                }
            }
        };
        let fuzzy_old = fuzzy_form(old);
        let occurrences = if fuzzy_old.is_empty() {
            fuzzy_form(base).encode_utf16().count().saturating_sub(1)
        } else {
            fuzzy_form(base).matches(&fuzzy_old).count()
        };
        if occurrences > 1 {
            return Err(if total == 1 {
                format!(
                    "Found {occurrences} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
                )
            } else {
                format!(
                    "Found {occurrences} occurrences of edits[{index}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
                )
            }
            .into());
        }
        matched.push(Matched {
            edit: index,
            at,
            length,
            new: new.clone(),
        });
    }
    matched.sort_by_key(|entry| entry.at);
    for pair in matched.windows(2) {
        if pair[0].at + pair[0].length > pair[1].at {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                pair[0].edit, pair[1].edit
            )
            .into());
        }
    }
    let next = if needs_fuzzy {
        replace_preserving_lines(content, base, &matched)?
    } else {
        replace_all(base, &matched, 0)
    };
    if next == content {
        return Err(if total == 1 {
            format!(
                "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            )
        } else {
            format!("No changes made to {path}. The replacements produced identical content.")
        }
        .into());
    }
    Ok(next)
}

/// One edit located in the base text.
struct Matched {
    edit: usize,
    at: usize,
    length: usize,
    new: String,
}

/// Where a normalised old text sits in a base that is already normalised.
fn fuzzy_content_find(base: &str, fuzzy_old: &str) -> Option<usize> {
    fuzzy_form(base).find(fuzzy_old)
}

/// Go's `isJSWhitespace`: what JavaScript's `trimEnd` removes.
fn js_space(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// Go's `normalizeForFuzzyMatch`: NFKC, trailing blanks off each line, smart
/// quotes, Unicode dashes and spaces to their ASCII forms.
fn fuzzy_form(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    let composed: String = text.nfkc().collect();
    let lines: Vec<&str> = composed
        .split('\n')
        .map(|line| line.trim_end_matches(js_space))
        .collect();
    lines
        .join("\n")
        .chars()
        .map(|ch| match ch {
            '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' => '\'',
            '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

/// Go's `applyReplacements`: replacements in position order over a slice that
/// starts `offset` into the base.
fn replace_all(content: &str, replacements: &[Matched], offset: usize) -> String {
    let mut out = String::with_capacity(content.len());
    let mut position = 0;
    for entry in replacements {
        let at = entry.at - offset;
        out.push_str(&content[position..at]);
        out.push_str(&entry.new);
        position = at + entry.length;
    }
    out.push_str(&content[position..]);
    out
}

/// Each line keeps its newline.
fn lines_with_endings(content: &str) -> Vec<&str> {
    content.split_inclusive('\n').collect()
}

/// Go's `applyReplacementsPreservingUnchangedLines`: the lines a replacement
/// touches are rewritten from the normalised base; every other line is copied
/// from the original.
fn replace_preserving_lines(
    original: &str,
    base: &str,
    replacements: &[Matched],
) -> Result<String> {
    let original_lines = lines_with_endings(original);
    let base_lines = lines_with_endings(base);
    if original_lines.len() != base_lines.len() {
        return Err(
            "Cannot preserve unchanged lines because the base content has a different line count."
                .into(),
        );
    }
    let mut spans = Vec::with_capacity(base_lines.len());
    let mut offset = 0;
    for line in &base_lines {
        spans.push((offset, offset + line.len()));
        offset += line.len();
    }
    // (start line, end line, replacements touching them)
    let mut groups: Vec<(usize, usize, Vec<&Matched>)> = Vec::new();
    for entry in replacements {
        let outside = || -> Box<dyn std::error::Error + Send + Sync> {
            "Replacement range is outside the base content.".into()
        };
        let start = spans
            .iter()
            .position(|(_, end)| *end > entry.at)
            .filter(|line| entry.at >= spans[*line].0)
            .ok_or_else(outside)?;
        let last = start
            + spans[start..]
                .iter()
                .position(|(_, end)| *end >= entry.at + entry.length)
                .ok_or_else(outside)?;
        if last + 1 > spans.len() || last >= spans.len() {
            return Err(outside());
        }
        let end = last + 1;
        if let Some(current) = groups.last_mut().filter(|group| start < group.1) {
            current.1 = current.1.max(end);
            current.2.push(entry);
            continue;
        }
        groups.push((start, end, vec![entry]));
    }
    let mut out = String::new();
    let mut next_line = 0;
    for (start, end, members) in groups {
        out.push_str(&original_lines[next_line..start].concat());
        let (from, to) = (spans[start].0, spans[end - 1].1);
        let owned: Vec<Matched> = members
            .iter()
            .map(|entry| Matched {
                edit: entry.edit,
                at: entry.at,
                length: entry.length,
                new: entry.new.clone(),
            })
            .collect();
        out.push_str(&replace_all(&base[from..to], &owned, from));
        next_line = end;
    }
    out.push_str(&original_lines[next_line..].concat());
    Ok(out)
}

/// Go's `stripBom`: a leading byte order mark is kept for the rewrite.
fn strip_bom(content: &str) -> (&str, &str) {
    match content.strip_prefix('\u{FEFF}') {
        Some(rest) => ("\u{FEFF}", rest),
        None => ("", content),
    }
}

/// Go's `detectLineEnding`: the first ending the file uses.
fn line_ending(content: &str) -> &'static str {
    match (content.find("\r\n"), content.find('\n')) {
        (Some(crlf), Some(lf)) if crlf < lf => "\r\n",
        _ => "\n",
    }
}

/// Go's `normalizeToLF`: CRLF and stray CR become LF.
fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Go's `restoreLineEndings`: the file's own ending comes back.
fn restore_endings(text: &str, ending: &str) -> String {
    if ending == "\r\n" {
        text.replace('\n', "\r\n")
    } else {
        text.to_owned()
    }
}

/// Go's `fileActivity`: which saved file a receipt reports, and its label.
fn file_activity(path: &str) -> Option<(&'static str, String)> {
    let file = Path::new(path);
    let name = file.file_name()?.to_string_lossy().into_owned();
    match name.as_str() {
        "SKILL.md" => Some((
            "skill.saved",
            file.parent()
                .and_then(Path::file_name)
                .map(|dir| dir.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".".to_owned()),
        )),
        "AGENTS.md" | "CLAUDE.md" | "GEMINI.md" => Some(("instructions.updated", name)),
        _ => None,
    }
}

/// Go's `resolveToolPath`: `~`, `~\\`, `file://` and relative paths, then clean.
pub(crate) fn resolve(cwd: &Path, path: &str) -> PathBuf {
    // Go's `normalizeToolPath`: unicode spaces become spaces and a leading @ goes.
    let normalized: String = path
        .chars()
        .map(|ch| match ch {
            '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect();
    let normalized = normalized.strip_prefix('@').unwrap_or(&normalized);
    let expanded = match normalized {
        "~" => home(),
        _ => match normalized.strip_prefix("~/") {
            Some(rest) => home().join(rest),
            None => match normalized.strip_prefix("file://") {
                Some(rest) => PathBuf::from(rest),
                None => PathBuf::from(normalized),
            },
        },
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    clean(&joined)
}

fn home() -> PathBuf {
    #[cfg(unix)]
    let home = std::env::var_os("HOME");
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    home.map(PathBuf::from).unwrap_or_default()
}

/// Go's `filepath.Clean`: `.` and `..` resolve without touching the disk.
fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Kills a shell's whole process group.
/// A command left running while its call is dropped dies with it.
struct KillGroup {
    pid: u32,
    armed: bool,
}

impl Drop for KillGroup {
    fn drop(&mut self) {
        if self.armed {
            kill_group(self.pid);
        }
    }
}

struct Done {
    status: std::io::Result<std::process::ExitStatus>,
    timed_out: bool,
    quiet: bool,
}

struct Owner {
    state: State,
    run: String,
    thread: String,
    agent: String,
    call: String,
    command: String,
}

/// Go's `shellYield`: a command this short stays in the turn, even when a message waits.
const SHELL_YIELD: Duration = Duration::from_secs(5);
const SHELL_POLL: Duration = Duration::from_secs(1);
const SHELL_TAIL: usize = 16 << 10;

/// The last 16 KiB of what a command printed, without a split character.
fn tail_text(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(SHELL_TAIL);
    String::from_utf8_lossy(&bytes[start..])
        .trim_start_matches('\u{FFFD}')
        .to_owned()
}

fn shell_notice(partial: &str) -> String {
    let mut text = "This command is still running in the background, because a new message is waiting for you. Answer that message now. The command's result arrives by itself as a new message when it finishes, so don't run it again, wait for it, or change the files it's working on.".to_owned();
    if !partial.is_empty() {
        text.push_str("\nOutput so far:\n");
        text.push_str(partial);
    }
    text
}

fn exit_code(status: &std::process::ExitStatus) -> Option<i32> {
    status.code().or_else(|| {
        // Go reports a signalled command as 128 plus the signal number.
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            status.signal().map(|signal| 128 + signal)
        }
        #[cfg(not(unix))]
        {
            None
        }
    })
}

fn kill_group(pid: u32) {
    crate::sys::kill_group(pid);
}

/// Renders a float like JavaScript's Number#toString for Go's messages.
pub(crate) fn number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_files_report_go_activity_labels_and_others_stay_quiet() {
        // A skill is labelled by its folder, since its file name is always SKILL.md.
        assert_eq!(
            file_activity("skills/report/SKILL.md"),
            Some(("skill.saved", "report".to_owned()))
        );
        assert_eq!(
            file_activity("SKILL.md"),
            Some(("skill.saved", ".".to_owned()))
        );
        for name in ["AGENTS.md", "CLAUDE.md", "GEMINI.md"] {
            assert_eq!(
                file_activity(&format!("notes/{name}")),
                Some(("instructions.updated", name.to_owned()))
            );
        }
        assert_eq!(file_activity("notes/README.md"), None);
        assert_eq!(file_activity("notes/skills.md"), None);
    }

    #[test]
    fn relative_paths_resolve_against_the_folder_and_keep_their_parents() {
        let cwd = Path::new("/data/agents/bot");
        assert_eq!(
            resolve(cwd, "notes.txt"),
            PathBuf::from("/data/agents/bot/notes.txt")
        );
        assert_eq!(
            resolve(cwd, "../shared/notes.txt"),
            PathBuf::from("/data/agents/shared/notes.txt")
        );
        // Go resolves `~`, `~/`, `file://` and a leading `@` before joining.
        assert_eq!(resolve(cwd, "/tmp/x"), PathBuf::from("/tmp/x"));
        assert_eq!(
            resolve(cwd, &format!("~/{}", "notes.txt")),
            home().join("notes.txt")
        );
        assert_eq!(resolve(cwd, "file:///tmp/x"), PathBuf::from("/tmp/x"));
        assert_eq!(
            resolve(cwd, "@notes.txt"),
            PathBuf::from("/data/agents/bot/notes.txt")
        );
    }
}
