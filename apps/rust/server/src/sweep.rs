use crate::State;
use polymux_providers::{hex, sha256};
use polymux_store::Cleanup;
use std::io::Error as IoError;
use std::path::{Component, Path, PathBuf};
use std::{fs, io};

/// Runs every pending cleanup once and reports whether any remain, as Go's sweep does.
pub(crate) fn sweep(state: &State, data: &Path) -> bool {
    let steps = match state.lock().unwrap().cleanups() {
        Ok(steps) => steps,
        Err(_) => return true,
    };
    let mut left = false;
    for step in steps {
        match clean(state, data, &step) {
            Ok(()) => {
                if state
                    .lock()
                    .unwrap()
                    .cleaned(&step.kind, &step.target)
                    .is_err()
                {
                    left = true;
                }
            }
            Err(error) => {
                eprintln!("deletion cleanup failed for {}: {error}", step.kind);
                left = true;
            }
        }
    }
    left
}

/// Finishes cleanups that failed or were cut short by a restart, retrying half a minute later.
pub(crate) async fn run(
    state: State,
    data: PathBuf,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut wake: tokio::sync::mpsc::Receiver<()>,
) {
    let mut timer;
    loop {
        if sweep(&state, &data) {
            timer = Some(Box::pin(tokio::time::sleep(
                std::time::Duration::from_secs(30),
            )));
        } else {
            timer = None;
        }
        tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => return,
            _ = wake.recv() => {}
            _ = async {
                match timer.as_mut() {
                    Some(sleep) => sleep.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
}

fn clean(state: &State, data: &Path, step: &Cleanup) -> Result<(), IoError> {
    match step.kind.as_str() {
        "agent" => {
            let mut result = Ok(());
            let attempts = [
                remove_draft(data, &step.target),
                state
                    .lock()
                    .unwrap()
                    .drop_credentials(&step.target)
                    .map_err(IoError::other),
                remove_media_jobs(data, &step.target),
                remove_folder(&data.join("agents").join(&step.target)),
            ];
            for attempt in attempts {
                if let Err(error) = attempt
                    && result.is_ok()
                {
                    result = Err(error);
                }
            }
            result
        }
        "attachment" => remove_attachment(data, &step.target),
        "draft" => remove_draft(data, &step.target),
        "group" => {
            if step.target.contains(['/', '\\', '.']) {
                return Ok(());
            }
            remove_draft(data, &step.target)?;
            match fs::remove_dir_all(data.join("groups").join(&step.target)) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        }
        "member" => {
            if !is_local(&step.target) {
                return Ok(());
            }
            remove_folder(&data.join("groups").join(&step.target))
        }
        "transcript" => {
            // Durable pointers name a session file this server wrote; plain paths and the other
            // engine's pointers belong to stores this server cannot open, like Go's Forget.
            let Some(path) = step
                .target
                .strip_prefix("octet:")
                .or_else(|| step.target.strip_prefix("octet-pending:"))
            else {
                return Ok(());
            };
            if !Path::new(path).starts_with(data) {
                return Ok(());
            }
            let mut problems: Vec<IoError> = Vec::new();
            for suffix in ["", ".writer.lock"] {
                if let Err(error) = fs::remove_file(format!("{path}{suffix}"))
                    && error.kind() != io::ErrorKind::NotFound
                {
                    problems.push(error);
                }
            }
            problems.into_iter().next().map_or(Ok(()), Err)
        }
        // Unknown kinds stay inert.
        _ => Ok(()),
    }
}

// Drafts are keyed by a hash of their conversation, like the draft routes.
fn remove_draft(data: &Path, id: &str) -> Result<(), IoError> {
    let path = data
        .join("drafts")
        .join(format!("{}.json", hex(&sha256(id.as_bytes()))));
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

// An attachment file sits inside the attachments folder, as its stored absolute path names it.
pub(crate) fn remove_attachment(data: &Path, path: &str) -> Result<(), IoError> {
    let base = absolute(&data.join("attachments"));
    let file = absolute(Path::new(path));
    if !file
        .strip_prefix(&base)
        .is_ok_and(|relative| !relative.as_os_str().is_empty())
    {
        return Ok(());
    }
    let mut problems: Vec<IoError> = Vec::new();
    for suffix in ["", ".jpg"] {
        let name = format!("{path}{suffix}");
        if let Err(error) = fs::remove_file(&name) {
            if error.kind() != io::ErrorKind::NotFound {
                problems.push(error);
            }
        }
    }
    problems.into_iter().next().map_or(Ok(()), Err)
}

// Media jobs name their owner inside; only their owner's finished outputs go with the agent.
fn remove_media_jobs(data: &Path, owner: &str) -> Result<(), IoError> {
    let dir = data.join("media-jobs");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut problems: Vec<IoError> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                problems.push(error);
                continue;
            }
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".json") else {
            continue;
        };
        if id.len() != 32
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            continue;
        }
        let raw = match fs::read(entry.path()) {
            Ok(raw) => raw,
            Err(error) => {
                problems.push(io::Error::new(
                    error.kind(),
                    format!("read media job {id}: {error}"),
                ));
                continue;
            }
        };
        let job: serde_json::Value = match serde_json::from_slice(&raw) {
            Ok(job) => job,
            Err(_) => continue,
        };
        let field = |key: &str| {
            job.get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
        };
        let kind = field("kind");
        if field("id") != id
            || field("owner") != owner
            || field("conversation").is_empty()
            || field("message").is_empty()
            || field("call").is_empty()
            || kind != "image" && kind != "video"
        {
            continue;
        }
        for suffix in [".bin", ".json"] {
            let path = dir.join(format!("{id}{suffix}"));
            if let Err(error) = fs::remove_file(&path)
                && error.kind() != io::ErrorKind::NotFound
            {
                problems.push(io::Error::new(
                    error.kind(),
                    format!("remove media output {id}: {error}"),
                ));
            }
        }
    }
    problems.into_iter().next().map_or(Ok(()), Err)
}

// A folder keeps whatever the agent wrote; only its sessions and an empty shell go.
fn remove_folder(dir: &Path) -> Result<(), IoError> {
    let info = match fs::symlink_metadata(dir) {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if info.file_type().is_symlink() {
        return Ok(());
    }
    match fs::remove_dir_all(dir.join("sessions")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    match fs::remove_dir(dir) {
        Err(error) if error.raw_os_error() == Some(crate::sys::ENOTEMPTY) => Ok(()),
        other => other,
    }
}

// Go resolves cleanup paths against the working directory without touching the filesystem.
fn absolute(path: &Path) -> PathBuf {
    let joined;
    let mut parts: Vec<Component<'_>> = Vec::new();
    let source = if path.is_absolute() {
        path
    } else {
        joined = std::env::current_dir().unwrap_or_default().join(path);
        &joined
    };
    for part in source.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if parts.last() != Some(&Component::ParentDir) => {
                if matches!(parts.last(), Some(Component::Normal(_))) {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    parts.iter().collect()
}

// Go's filepath.IsLocal: no root, no volume, no parent steps.
fn is_local(path: &str) -> bool {
    let path = Path::new(path);
    !path.as_os_str().is_empty()
        && path.is_relative()
        && !path.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}
