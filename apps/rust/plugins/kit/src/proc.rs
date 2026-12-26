//! Running other programs the way the Go plugins did, with Go's error texts.

use std::io::Read;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

/// Why a command didn't succeed, worded like Go's `os/exec`.
#[derive(Debug, Clone)]
pub struct Failure {
    pub text: String,
    /// The program doesn't exist (`exec.ErrNotFound` or `os.ErrNotExist`).
    pub missing: bool,
    /// It was killed for running past its wait.
    pub timed_out: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl Failure {
    fn new(text: impl Into<String>) -> Failure {
        Failure {
            text: text.into(),
            missing: false,
            timed_out: false,
        }
    }
}

/// The text of a failed start: Go reports a missing bare name from the PATH search.
pub fn spawn_error(program: &str, error: &std::io::Error) -> Failure {
    let missing = error.kind() == std::io::ErrorKind::NotFound;
    let text = match (missing, program.contains('/')) {
        (true, false) => format!("exec: \"{program}\": executable file not found in $PATH"),
        (true, true) => format!("fork/exec {program}: no such file or directory"),
        (false, _) => format!("fork/exec {program}: {}", crate::os_error(error)),
    };
    Failure {
        text,
        missing,
        timed_out: false,
    }
}

fn exit_error(status: ExitStatus) -> Option<Failure> {
    if status.success() {
        return None;
    }
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(windows)]
    let signal: Option<i32> = None;
    let text = match (signal, status.code()) {
        (Some(signal), _) => format!("signal: {}", signal_name(signal)),
        (None, Some(code)) => format!("exit status {code}"),
        _ => "exit status 1".into(),
    };
    Some(Failure::new(text))
}

fn signal_name(signal: i32) -> String {
    match signal {
        1 => "hangup".into(),
        2 => "interrupt".into(),
        3 => "quit".into(),
        6 => "aborted".into(),
        9 => "killed".into(),
        11 => "segmentation fault".into(),
        13 => "broken pipe".into(),
        15 => "terminated".into(),
        other => format!("signal {other}"),
    }
}

/// The first executable file called `name` on the PATH, like Go's `exec.LookPath`.
pub fn which(name: &str) -> Option<std::path::PathBuf> {
    let dirs = std::env::var_os("PATH")?;
    let extensions = std::env::var("PATHEXT").unwrap_or_default();
    find(name, std::env::split_paths(&dirs), &extensions)
}

/// Windows runs a file whose extension is in PATHEXT (`.COM;.EXE;…`), tried in order
/// unless `name` already has one, as Go does; Unix needs an execute bit.
fn find(
    name: &str,
    dirs: impl Iterator<Item = std::path::PathBuf>,
    _extensions: &str,
) -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    let names: Vec<String> = {
        let extensions: Vec<String> = match _extensions {
            "" => vec![".com".into(), ".exe".into(), ".bat".into(), ".cmd".into()],
            list => list
                .split(';')
                .filter(|ext| ext.starts_with('.'))
                .map(str::to_ascii_lowercase)
                .collect(),
        };
        let lower = name.to_ascii_lowercase();
        if extensions.iter().any(|ext| lower.ends_with(ext.as_str())) {
            vec![name.to_owned()]
        } else {
            extensions
                .iter()
                .map(|ext| format!("{name}{ext}"))
                .collect()
        }
    };
    #[cfg(not(windows))]
    let names = [name.to_owned()];
    dirs.flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|path| {
            path.metadata()
                .is_ok_and(|meta| meta.is_file() && runnable(&meta))
        })
}

#[cfg(unix)]
fn runnable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(windows)]
fn runnable(_meta: &std::fs::Metadata) -> bool {
    true
}

/// Runs a program and returns its stdout and stderr together, like Go's `CombinedOutput`.
/// The program is killed after `wait`, or when this future is dropped.
pub async fn combined(
    program: &str,
    args: &[String],
    wait: Duration,
) -> (Vec<u8>, Result<(), Failure>) {
    let Ok((mut reader, writer)) = std::io::pipe() else {
        return (Vec::new(), Err(Failure::new("can't open a pipe")));
    };
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null()).kill_on_drop(true);
    command.stdout(
        writer
            .try_clone()
            .map_or_else(|_| Stdio::null(), Stdio::from),
    );
    command.stderr(writer);
    let spawned = command.spawn();
    drop(command);
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => return (Vec::new(), Err(spawn_error(program, &error))),
    };
    let read = tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        let _ = reader.read_to_end(&mut bytes);
        bytes
    });
    let result = match timeout(wait, child.wait()).await {
        Ok(Ok(status)) => exit_error(status).map_or(Ok(()), Err),
        Ok(Err(error)) => Err(spawn_error(program, &error)),
        Err(_) => {
            let _ = child.kill().await;
            Err(Failure {
                text: "signal: killed".into(),
                missing: false,
                timed_out: true,
            })
        }
    };
    (read.await.unwrap_or_default(), result)
}

/// Runs a program and returns its stdout as text, like Go's `Output` with errors ignored: nothing
/// when it can't start, whatever was printed when it is killed after `wait`.
pub async fn stdout_text(program: &str, args: &[String], wait: Duration) -> String {
    let spawned = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let Ok(mut child) = spawned else {
        return String::new();
    };
    let mut out = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = timeout(wait, async {
            let _ = stdout.read_to_end(&mut out).await;
            let _ = child.wait().await;
        })
        .await;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).into()).collect()
    }

    #[test]
    fn finds_a_program_by_its_runnable_name() {
        let dir = std::env::temp_dir().join(format!("polymux-which-{}", std::process::id()));
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let program = if cfg!(windows) { "tool.exe" } else { "tool" };
        std::fs::write(dir.join(program), b"").unwrap();
        // A plain file of the same name earlier on the PATH is not a program.
        std::fs::write(other.join("tool"), b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let runnable = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(dir.join(program), runnable).unwrap();
        }
        let dirs = || [other.clone(), dir.clone()].into_iter();
        assert_eq!(find("tool", dirs(), ".COM;.EXE"), Some(dir.join(program)));
        assert_eq!(find(program, dirs(), ".COM;.EXE"), Some(dir.join(program)));
        assert_eq!(find("missing", dirs(), ".COM;.EXE"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn combines_both_streams_and_reports_the_exit() {
        let script = args(&["-c", "echo out; echo err >&2; exit 3"]);
        let (out, result) = combined("sh", &script, Duration::from_secs(5)).await;
        assert_eq!(String::from_utf8_lossy(&out), "out\nerr\n");
        assert_eq!(result.unwrap_err().text, "exit status 3");
    }

    #[tokio::test]
    async fn names_a_missing_program_like_go() {
        let (_, result) = combined("/nonexistent/x", &[], Duration::from_secs(1)).await;
        let failure = result.unwrap_err();
        assert!(failure.missing);
        assert_eq!(
            failure.text,
            "fork/exec /nonexistent/x: no such file or directory"
        );
        let (_, result) = combined("polymux-no-such-command", &[], Duration::from_secs(1)).await;
        assert_eq!(
            result.unwrap_err().text,
            "exec: \"polymux-no-such-command\": executable file not found in $PATH"
        );
    }

    #[tokio::test]
    async fn kills_a_command_that_runs_too_long() {
        let (_, result) = combined("sleep", &args(&["30"]), Duration::from_millis(100)).await;
        let failure = result.unwrap_err();
        assert!(failure.timed_out);
        assert_eq!(failure.text, "signal: killed");
    }

    #[tokio::test]
    async fn keeps_stdout_printed_before_the_kill() {
        let script = args(&["-c", "echo early; sleep 30"]);
        let out = stdout_text("sh", &script, Duration::from_millis(300)).await;
        assert_eq!(out, "early\n");
    }
}
