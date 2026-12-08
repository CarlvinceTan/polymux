//! The per-conversation checkouts of agent workspaces, copied from Go's
//! `packages/runtime/workspace.go`. Each conversation works in a detached
//! worktree of the workspace under one directory, so tools never touch the
//! user's own checkout, and a later turn finds its files again.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Stdio;

/// Go's `RepoError`: a workspace repository that could not be prepared. Its
/// text is shown in the conversation.
#[derive(Debug)]
pub(crate) struct RepoError(pub(crate) String);

impl RepoError {
    fn new(reason: impl std::fmt::Display) -> Self {
        Self(format!("Can't open repo: {reason}"))
    }
}

impl std::fmt::Display for RepoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RepoError {}

/// One lock for every checkout, as Go's manager holds one per server.
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The conversations whose session is open, with the definition it opened on and
/// the checkout it works in. Go prepares a checkout only when a session opens, so
/// a turn on an open session keeps its folder without another look at it.
static OPEN: std::sync::Mutex<Option<std::collections::HashMap<(String, String), (String, PathBuf)>>> =
    std::sync::Mutex::new(None);

/// The checkout of an open session that was opened on this definition.
pub(crate) fn open_session(agent: &str, scope: &str, definition: &str) -> Option<PathBuf> {
    let open = OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (opened, checkout) = open.as_ref()?.get(&(agent.to_owned(), scope.to_owned()))?;
    (opened == definition).then(|| checkout.clone())
}

/// Records that a session opened on this definition in this checkout.
pub(crate) fn opened(agent: &str, scope: &str, definition: &str, checkout: &Path) {
    OPEN.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_or_insert_default()
        .insert(
            (agent.to_owned(), scope.to_owned()),
            (definition.to_owned(), checkout.to_owned()),
        );
}

/// Ends the open session of a conversation, so the next turn prepares again.
pub(crate) fn closed(agent: &str, scope: &str) {
    if let Some(open) = OPEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_mut()
    {
        open.remove(&(agent.to_owned(), scope.to_owned()));
    }
}

/// Go's `Path`: the checkout a conversation uses. The name carries the agent
/// as well as the thread, so agents in one group never share a checkout.
pub(crate) fn path(data: &Path, agent: &str, thread: &str) -> PathBuf {
    data.join("worktrees").join(format!("{agent}--{thread}"))
}

/// Go's `checkPair`: a name that could leave the worktrees directory.
fn check_pair(agent: &str, thread: &str) -> Result<(), RepoError> {
    for name in [agent, thread] {
        if name.is_empty() || name.contains(['/', '\\', '.']) {
            return Err(RepoError::new(format!(
                "invalid conversation name {name:?}"
            )));
        }
    }
    Ok(())
}

/// Go's `gitOutput`: one git command, its trimmed output, and on failure git's
/// own message.
fn output(repo: &Path, args: &[&str]) -> Result<String, RepoError> {
    let result = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output();
    let result = result.map_err(|err| RepoError::new(format!("git {}: {err}", args.join(" "))))?;
    let mut text = String::from_utf8_lossy(&result.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&result.stderr));
    let text = text.trim().to_owned();
    if result.status.success() {
        return Ok(text);
    }
    let message = if text.is_empty() {
        format!("exit status {}", result.status.code().unwrap_or(-1))
    } else {
        text
    };
    Err(RepoError::new(format!("git {}: {message}", args.join(" "))))
}

fn git(repo: &Path, args: &[&str]) -> Result<(), RepoError> {
    output(repo, args).map(|_| ())
}

fn succeeds(repo: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn ref_exists(repo: &Path, name: &str) -> bool {
    succeeds(repo, &["show-ref", "--verify", "--quiet", name])
}

/// Go's `workspaceBase`: origin/dev, else origin/main, else origin's default.
fn base(repo: &Path) -> Result<String, RepoError> {
    for name in ["origin/dev", "origin/main"] {
        if ref_exists(repo, &format!("refs/remotes/{name}")) {
            return Ok(name.to_owned());
        }
    }
    match output(
        repo,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) {
        Ok(name) if !name.is_empty() => Ok(name),
        _ => Err(RepoError::new("origin has no development branch")),
    }
}

/// Go's `commonDir`: the resolved git common directory of a checkout.
fn common_dir(dir: &Path) -> Result<PathBuf, RepoError> {
    let out = output(dir, &["rev-parse", "--git-common-dir"])?;
    let mut common = PathBuf::from(out);
    if !common.is_absolute() {
        common = dir.join(common);
    }
    Ok(std::fs::canonicalize(&common).unwrap_or_else(|_| clean(&common)))
}

fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Go's `reuse`: an existing checkout only when it is a worktree of the
/// repository, detached.
fn reuse(repo: &Path, checkout: &Path) -> Result<PathBuf, RepoError> {
    let Ok(found) = common_dir(checkout) else {
        return Err(RepoError::new(format!(
            "{} is not a worktree of {}",
            checkout.display(),
            repo.display()
        )));
    };
    let expected = common_dir(repo)?;
    if found != expected {
        return Err(RepoError::new(format!(
            "{} is a worktree of another repository",
            checkout.display()
        )));
    }
    if succeeds(checkout, &["symbolic-ref", "--quiet", "HEAD"]) {
        git(checkout, &["checkout", "--detach"])?;
    }
    Ok(checkout.to_owned())
}

/// Go's `Ensure`: the conversation's detached checkout of the repository.
/// The first call fetches origin and starts from origin/dev when present.
pub(crate) fn ensure_blocking(
    data: &Path,
    repo: &str,
    agent: &str,
    thread: &str,
) -> Result<PathBuf, RepoError> {
    check_pair(agent, thread)?;
    let checkout = path(data, agent, thread);
    let repo = Path::new(repo);
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match std::fs::metadata(&checkout) {
        Ok(info) if info.is_dir() => return reuse(repo, &checkout),
        Ok(_) => {
            return Err(RepoError::new(format!(
                "{} is not a directory",
                checkout.display()
            )));
        }
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(RepoError::new(err));
        }
        Err(_) => {}
    }
    let dir = data.join("worktrees");
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(RepoError::new)?;
    }
    git(repo, &["fetch", "origin"])?;
    let base = base(repo)?;
    let target = checkout.to_string_lossy();
    git(repo, &["worktree", "add", "--detach", &target, &base])?;
    Ok(checkout)
}

/// Runs `ensure_blocking` off the async runtime's threads.
pub(crate) async fn ensure(
    data: PathBuf,
    repo: String,
    agent: String,
    thread: String,
) -> Result<PathBuf, RepoError> {
    tokio::task::spawn_blocking(move || ensure_blocking(&data, &repo, &agent, &thread))
        .await
        .map_err(|err| RepoError::new(err))?
}

/// Go's `integrated`: whether the checkout's commit is already in dev or main.
fn integrated(repo: &Path, checkout: &Path) -> bool {
    let Ok(head) = output(checkout, &["rev-parse", "HEAD"]) else {
        return false;
    };
    for name in ["dev", "origin/dev", "main", "origin/main"] {
        let full = if name.starts_with("origin/") {
            format!("refs/remotes/{name}")
        } else {
            format!("refs/heads/{name}")
        };
        if ref_exists(repo, &full) && succeeds(repo, &["merge-base", "--is-ancestor", &head, name])
        {
            return true;
        }
        let Ok(history) = output(repo, &["reflog", "show", "--format=%H", &full]) else {
            continue;
        };
        for commit in history.lines() {
            if succeeds(repo, &["merge-base", "--is-ancestor", &head, commit.trim()]) {
                return true;
            }
        }
    }
    false
}

/// Go's `Remove`: deletes a conversation's checkout. One with commits that
/// are not integrated stays in place and the error says why.
pub(crate) fn remove(data: &Path, repo: &str, agent: &str, thread: &str) -> Result<(), RepoError> {
    check_pair(agent, thread)?;
    let checkout = path(data, agent, thread);
    let repo = Path::new(repo);
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !checkout.exists() {
        return Ok(());
    }
    if !integrated(repo, &checkout) {
        return Err(RepoError::new(
            "checkout has commits not integrated into dev or main",
        ));
    }
    git(repo, &["worktree", "remove", &checkout.to_string_lossy()])
}

/// Runs git work from async code without stalling the runtime's other tasks.
pub(crate) fn blocking<R>(work: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

/// Go's deletion of a bot: its own chat's checkout, those of any group this
/// deletion emptied, and every child or peer checkout it left. A dirty or
/// unintegrated one stays in place.
pub(crate) fn retire_agent(data: &Path, workspace: &str, agent: &str, emptied: &[String]) {
    if workspace.is_empty() {
        return;
    }
    let mut threads = vec![agent.to_owned()];
    threads.extend(emptied.iter().cloned());
    let (child, peer) = (format!("{agent}--child-"), format!("{agent}--peer-"));
    for entry in std::fs::read_dir(data.join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path().is_dir() && (name.starts_with(&child) || name.starts_with(&peer)) {
            threads.push(name[agent.len() + 2..].to_owned());
        }
    }
    for thread in threads {
        let _ = remove(data, workspace, agent, &thread);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("worktree-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git_sync(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "{args:?}");
    }

    #[test]
    fn names_that_could_leave_the_directory_are_refused() {
        for (agent, thread) in [("a", "../b"), ("", "t"), ("a/b", "t"), ("a", "t.x")] {
            assert!(check_pair(agent, thread).is_err(), "{agent} {thread}");
        }
        assert!(check_pair("agent", "child-0f").is_ok());
    }

    #[test]
    fn a_checkout_starts_at_origin_main_and_is_reused_then_removed() {
        let root = Scratch::new();
        let origin = root.path().join("origin");
        let repo = root.path().join("repo");
        std::fs::create_dir_all(&origin).unwrap();
        git_sync(&origin, &["init", "-q", "-b", "main"]);
        std::fs::write(origin.join("a.txt"), "one\n").unwrap();
        git_sync(&origin, &["add", "."]);
        git_sync(&origin, &["commit", "-q", "-m", "first"]);
        let status = std::process::Command::new("git")
            .args(["clone", "-q"])
            .arg(&origin)
            .arg(&repo)
            .status()
            .unwrap();
        assert!(status.success());
        let data = root.path().join("data");
        let repo = repo.to_string_lossy().into_owned();
        let first = ensure_blocking(&data, &repo, "agent", "agent").unwrap();
        assert_eq!(first, path(&data, "agent", "agent"));
        assert_eq!(
            std::fs::read_to_string(first.join("a.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            ensure_blocking(&data, &repo, "agent", "agent").unwrap(),
            first
        );
        remove(&data, &repo, "agent", "agent").unwrap();
        assert!(!first.exists());
    }

    #[test]
    fn a_folder_that_is_not_a_repository_explains_itself() {
        let root = Scratch::new();
        let error =
            ensure_blocking(root.path(), &root.path().to_string_lossy(), "a", "a").unwrap_err();
        assert!(
            error.0.starts_with("Can't open repo: git fetch origin:"),
            "{error}"
        );
    }
}
