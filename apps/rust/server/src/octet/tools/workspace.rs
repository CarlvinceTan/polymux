//! Go's coding tools, `read`, `write`, `edit` and `bash`, copied from PiG's
//! `durable/tools` and scoped to the folder a bot works in. Relative paths
//! resolve against that folder, exactly as Go's node execution environment
//! does; `bash` runs in its own process group with the bot's proxy and SSH
//! environment, so a stop can end it.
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

/// The file and shell tools, in Go's declaration order.
pub(crate) const HANDLED: [&str; 4] = [READ, WRITE, EDIT, BASH];

/// Whether a tool of this name exists.
pub(crate) fn handles(name: &str) -> bool {
    HANDLED.contains(&name)
}

/// Go's `DEFAULT_MAX_LINES` and `DEFAULT_MAX_BYTES`: how much of a file or a
/// command's output the model is shown.
const MAX_LINES: usize = 2000;
const MAX_BYTES: usize = 50 * 1024;

/// The tool declarations, copied from PiG's `durable/tools`.
pub(crate) fn schemas(tools: &[&str]) -> Vec<Value> {
    let mut out = Vec::new();
    for name in tools {
        let source = match *name {
            READ => READ_JSON,
            WRITE => WRITE_JSON,
            EDIT => EDIT_JSON,
            BASH => BASH_JSON,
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
}

impl Tools<'_> {
    /// Runs one file or shell tool, answering Go's tool result text.
    pub(crate) async fn execute(&self, name: &str, args: &RawValue) -> Result<String> {
        match name {
            READ => self.read(args),
            WRITE => self.write(args),
            EDIT => self.edit(args),
            BASH => self.bash(args).await,
            _ => Err("unsupported file or shell tool".into()),
        }
    }

    /// Go's `executeWrite`: the file and its parent directories, then a receipt.
    fn write(&self, args: &RawValue) -> Result<String> {
        let input: WriteInput = serde_json::from_str(args.get())?;
        let path = resolve(&self.cwd, &input.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, input.content.as_bytes())?;
        self.saved(&input.path)?;
        Ok(format!("Successfully wrote to {}", input.path))
    }

    /// Go's `executeEdit`: exact text replacement, keeping the file's line endings.
    fn edit(&self, args: &RawValue) -> Result<String> {
        let input = edit_input(args)?;
        let path = resolve(&self.cwd, &input.path);
        let raw = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => {
                return Err(
                    format!("Could not edit file: {}. Path is not a file.", input.path).into(),
                );
            }
        };
        let (bom, content) = strip_bom(&raw);
        let ending = line_ending(content);
        let normalized = normalize_to_lf(content);
        let applied = apply_edits(&normalized, &input.edits, &input.path)?;
        let final_content = format!("{bom}{}", restore_endings(&applied, &ending));
        std::fs::write(&path, final_content.as_bytes())?;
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

    /// Go's `readText`: the selected lines, truncated at the head limits.
    fn read(&self, args: &RawValue) -> Result<String> {
        let input: ReadInput = serde_json::from_str(args.get())?;
        let path = resolve(&self.cwd, &input.path);
        let bytes = std::fs::read(&path)?;
        let text = String::from_utf8_lossy(&bytes);
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        read_text(text, &input)
    }

    /// Go's `bash`: one command in the agent's folder, in its own process group.
    async fn bash(&self, args: &RawValue) -> Result<String> {
        let input: BashInput = serde_json::from_str(args.get())?;
        if let Some(timeout) = input.timeout {
            if !(timeout.is_finite() && timeout > 0.0) {
                return Err("Invalid timeout: must be a finite number of seconds".into());
            }
        }
        let mut command = tokio::process::Command::new("/bin/bash");
        command
            .arg("-c")
            .arg(&input.command)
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
        let pid = child.id().unwrap_or_default();
        let guard = self.turns.began_shell(self.thread, self.agent, pid);
        let mut stdout = child.stdout.take().ok_or("missing shell output")?;
        let reader = tokio::spawn(async move {
            use tokio::io::AsyncReadExt as _;
            let mut buffer = Vec::new();
            let _ = stdout.read_to_end(&mut buffer).await;
            buffer
        });
        let deadline = input
            .timeout
            .map(|seconds| tokio::time::Instant::now() + Duration::from_secs_f64(seconds));
        let mut timed_out = false;
        let status = match deadline {
            None => child.wait().await?,
            Some(deadline) => match tokio::time::timeout_at(deadline, child.wait()).await {
                Ok(status) => status?,
                Err(_) => {
                    kill_group(pid);
                    timed_out = true;
                    child.wait().await?
                }
            },
        };
        let bytes = reader.await.unwrap_or_default();
        drop(guard);
        let output = truncate_tail(&String::from_utf8_lossy(&bytes));
        if timed_out {
            return Err(harness(&output, "error", &timeout_text(input.timeout)).into());
        }
        let code = status.code().or_else(|| {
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
        });
        match code {
            Some(0) => Ok(if output.is_empty() {
                "(no tool output)".to_owned()
            } else {
                output
            }),
            code => Err(harness(&output, "error", &exit_text(code)).into()),
        }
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

/// Go's `renderDiagnostics`: the block a tool result's messages follow.
fn harness(text: &str, severity: &str, message: &str) -> String {
    let block = format!("<harness>\n[{severity}] {message}\n</harness>");
    if text.is_empty() {
        block
    } else {
        format!("{text}\n{block}")
    }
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

/// Go's `runCommand` with `RetainTail`: the last of the output the model is shown.
fn truncate_tail(text: &str) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut kept = if lines.len() > MAX_LINES {
        lines[lines.len() - MAX_LINES..].concat()
    } else {
        text.to_owned()
    };
    if kept.len() > MAX_BYTES {
        let mut start = kept.len() - MAX_BYTES;
        while start < kept.len() && !kept.is_char_boundary(start) {
            start += 1;
        }
        kept = kept[start..].to_owned();
    }
    kept
}

/// Go's `readText`: the requested lines, then the head limits and their notes.
fn read_text(text: &str, input: &ReadInput) -> Result<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let total = text.matches('\n').count() + 1;
    let start = match input.offset {
        Some(offset) if offset != 0.0 && !offset.is_nan() => (offset - 1.0).max(0.0).trunc(),
        _ => 0.0,
    };
    if start >= total as f64 {
        return Err(format!(
            "Offset {} is beyond end of file ({total} lines total)",
            number(input.offset.unwrap_or(0.0))
        )
        .into());
    }
    let first = start as usize;
    let last = match input.limit {
        Some(limit) if limit > 0.0 => (start + limit).min(total as f64) as usize,
        Some(_) => first,
        None => total,
    };
    let shown = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| *index >= first && *index < last && *index < lines.len())
        .map(|(_, line)| *line)
        .collect::<String>();
    let mut output = shown;
    let mut notes = Vec::new();
    let mut shown_lines = last.saturating_sub(first);
    if shown_lines > MAX_LINES {
        shown_lines = MAX_LINES;
        output = output
            .split_inclusive('\n')
            .take(MAX_LINES)
            .collect::<String>();
    }
    let mut limited_by_bytes = false;
    if output.len() > MAX_BYTES {
        let mut end = MAX_BYTES;
        while end > 0 && !output.is_char_boundary(end) {
            end -= 1;
        }
        shown_lines = output[..end].matches('\n').count();
        output.truncate(end);
        limited_by_bytes = true;
    }
    if shown_lines < last.saturating_sub(first) || limited_by_bytes {
        let limit = if limited_by_bytes {
            " (50KB limit)"
        } else {
            ""
        };
        notes.push(format!(
            "Showing lines {}-{} of {total}{limit}. Use offset={} to continue.",
            first + 1,
            first + shown_lines,
            first + shown_lines + 1
        ));
    } else if let Some(limit) = input.limit
        && limit > 0.0
        && (start + limit) < total as f64
    {
        notes.push(format!(
            "{} more lines in file. Use offset={} to continue.",
            number(total as f64 - (start + limit).min(total as f64)),
            number(start + limit + 1.0)
        ));
    }
    let mut result = output;
    for note in notes {
        result = harness(&result, "info", &note);
    }
    Ok(result)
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

/// Go's `applyEditsToNormalizedContent` over exact matches: every old text is
/// found once and no two edits overlap.
fn apply_edits(content: &str, edits: &[Edit], path: &str) -> Result<String> {
    let total = edits.len();
    let mut matched = Vec::with_capacity(total);
    for (index, edit) in edits.iter().enumerate() {
        let old = normalize_to_lf(&edit.old);
        if old.is_empty() {
            return Err(if total == 1 {
                format!("oldText must not be empty in {path}.")
            } else {
                format!("edits[{index}].oldText must not be empty in {path}.")
            }
            .into());
        }
        let Some(at) = content.find(&old) else {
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
        };
        let occurrences = content.matches(&old).count();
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
        matched.push((at, index, old.len(), normalize_to_lf(&edit.new)));
    }
    matched.sort_by_key(|(at, _, _, _)| *at);
    for pair in matched.windows(2) {
        let (start, index, length, _) = &pair[0];
        if start + length > pair[1].0 {
            return Err(format!(
                "edits[{index}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                pair[1].1
            )
            .into());
        }
    }
    let mut next = String::with_capacity(content.len());
    let mut cursor = 0;
    for (start, _, length, new) in &matched {
        next.push_str(&content[cursor..*start]);
        next.push_str(new);
        cursor = start + length;
    }
    next.push_str(&content[cursor..]);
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
fn resolve(cwd: &Path, path: &str) -> PathBuf {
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
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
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
fn kill_group(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(pid as libc::c_int), libc::SIGKILL);
    }
}

/// Renders a float like JavaScript's Number#toString for Go's messages.
fn number(value: f64) -> String {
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
