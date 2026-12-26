//! Decodes untrusted media in a macOS sandbox: no network, writes only under one path, a wall-clock timeout, and CPU
//! and file-size limits. macOS doesn't enforce address-space limits, so memory stays bounded by the decoders' own
//! limits: the image size cap before decoding and ffmpeg reading a single frame.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

const PROFILE: &str = r#"(version 1)
(allow default)
(deny network*)
(deny file-write*)
(allow file-write* (subpath (param "OUT")) (literal "/dev/null") (literal "/dev/dtracehelper"))"#;

/// CPU seconds and the largest file, in 512-byte blocks, a sandboxed decoder may use.
const CPU: u64 = 60;
const BLOCKS: u64 = 64 << 11;

/// The path the sandbox compares writes against: symlinks such as /var resolved, so the rule matches.
fn resolved(path: &Path) -> Option<PathBuf> {
    if let Ok(path) = path.canonicalize() {
        return Some(path);
    }
    Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
}

/// `program args…` in the sandbox, able to write only `writable` (a file or a folder). None off macOS, which has no
/// such sandbox, so untrusted media is never decoded there.
pub(crate) fn command(program: &OsStr, args: &[&OsStr], writable: &Path) -> Option<Command> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let writable = resolved(writable)?;
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(format!(
            "ulimit -t {CPU} -f {BLOCKS} || exit 125; out=$1; profile=$2; shift 2; \
             exec /usr/bin/sandbox-exec -D \"OUT=$out\" -p \"$profile\" \"$@\""
        ))
        .arg("sandbox")
        .arg(writable)
        .arg(PROFILE)
        .arg(program)
        .args(args)
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    Some(command)
}

/// Runs a sandboxed command to completion within `limit`, answering whether it succeeded.
pub(crate) async fn run(mut command: Command, limit: Duration) -> bool {
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    match tokio::time::timeout(limit, child.wait()).await {
        Ok(Ok(status)) => status.success(),
        _ => {
            let _ = child.kill().await;
            false
        }
    }
}

/// Runs a sandboxed command within `limit`, answering what it printed when it succeeded.
pub(crate) async fn output(mut command: Command, limit: Duration) -> Option<Vec<u8>> {
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let child = command.spawn().ok()?;
    // Dropping the child on a timeout kills it.
    let output = tokio::time::timeout(limit, child.wait_with_output()).await.ok()?.ok()?;
    output.status.success().then_some(output.stdout)
}

/// A poster for an image or video at `input`, written to `output` by this binary's `media-thumbnail` command in the
/// sandbox.
pub(crate) async fn thumbnail(input: &Path, output: &Path, kind: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let args = [
        OsStr::new("media-thumbnail"),
        OsStr::new(kind),
        input.as_os_str(),
        output.as_os_str(),
    ];
    let Some(command) = command(exe.as_os_str(), &args, output) else {
        return false;
    };
    let made = run(command, Duration::from_secs(30)).await;
    if !made {
        let _ = std::fs::remove_file(output);
    }
    made && output.is_file()
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("polymux-sandbox-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn shell(script: &str, writable: &Path) -> Command {
        command(OsStr::new("/bin/sh"), &[OsStr::new("-c"), OsStr::new(script)], writable).unwrap()
    }

    #[tokio::test]
    async fn writes_only_where_allowed() {
        let dir = scratch("write");
        let allowed = dir.join("out");
        std::fs::create_dir(&allowed).unwrap();
        let inside = format!("echo hi > '{}/file'", allowed.display());
        assert!(run(shell(&inside, &allowed), Duration::from_secs(10)).await);
        assert!(allowed.join("file").is_file());
        let outside = format!("echo hi > '{}/escaped'", dir.display());
        assert!(!run(shell(&outside, &allowed), Duration::from_secs(10)).await);
        assert!(!dir.join("escaped").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn has_no_network() {
        let dir = scratch("net");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // The same connection works unsandboxed, so a refusal here is the sandbox.
        let probe = format!("/usr/bin/nc -z -w 2 127.0.0.1 {port}");
        let open = std::process::Command::new("/bin/sh").args(["-c", &probe]).status().unwrap();
        assert!(open.success());
        assert!(!run(shell(&probe, &dir), Duration::from_secs(10)).await);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stops_at_the_time_limit() {
        let dir = scratch("time");
        let start = std::time::Instant::now();
        assert!(!run(shell("sleep 30", &dir), Duration::from_millis(300)).await);
        assert!(start.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(dir);
    }
}
