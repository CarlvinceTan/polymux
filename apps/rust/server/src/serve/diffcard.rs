//! Go's `diffcard.go`: the HTML diff card a finished turn publishes, built from
//! the checkout's diff against the development branch.
use crate::State;
use polymux_store::{Attachment, Message, MessageEvent, Part};
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

/// Go's `diffLimit`: how much diff HTML one card carries.
const LIMIT: usize = 200 << 10;

/// Go's `diffCard`: publishes the workspace's diff as a card on the thread.
/// A checkout with nothing to show leaves the conversation alone.
pub(crate) async fn publish(
    state: &State,
    data: &Path,
    thread: &str,
    agent: &str,
    run: &str,
    dir: &Path,
) {
    let Ok(body) = diff_html(dir).await else {
        return;
    };
    if body.is_empty() {
        return;
    }
    let source = format!(
        "{body}<p>Committed changes stay in this detached checkout until integrated into dev.</p>"
    );
    let id = new_id();
    let attachments = data.join("attachments");
    if let Err(_) = std::fs::create_dir_all(&attachments) {
        return;
    }
    let path = attachments.join(&id);
    if write_private(&path, &source).is_err() {
        return;
    }
    let attachment = Attachment {
        id: id.clone(),
        kind: "html".to_owned(),
        name: "Changes.html".to_owned(),
        mime_type: "text/html".to_owned(),
        size: source.len() as i64,
        url: format!("/attachments/{id}/content"),
        extracted_text: Some(crate::octet::manage::html_text(&source)),
        indexing_state: "ready".to_owned(),
        ..Default::default()
    };
    let created = {
        let store = state.lock().unwrap();
        match store.timestamp() {
            Ok(at) => at,
            Err(_) => return,
        }
    };
    let message = Message {
        id: new_id(),
        thread_id: thread.to_owned(),
        role: "assistant".to_owned(),
        parts: Some(vec![Part {
            kind: "attachment".to_owned(),
            attachment: Some(attachment.clone()),
            ..Default::default()
        }]),
        status: "done".to_owned(),
        created_at: created,
        agent_id: Some(agent.to_owned()),
        run_id: Some(run.to_owned()),
        ..Default::default()
    };
    let event = MessageEvent {
        conversation_id: thread.to_owned(),
        kind: "message.done".to_owned(),
        message_id: Some(message.id.clone()),
        agent_id: Some(agent.to_owned()),
        run_id: Some(run.to_owned()),
        ..Default::default()
    };
    let published = state.lock().unwrap().publish_attachment(
        &attachment,
        path.to_string_lossy().as_ref(),
        event,
        Some(message),
    );
    if published.is_err() {
        let _ = std::fs::remove_file(&path);
    }
}

/// Go's `diffHTML`: the workspace's changed files, each with its own diff.
async fn diff_html(dir: &Path) -> Result<String, ()> {
    let base = match repo_output(dir, &["merge-base", "origin/dev", "HEAD"]).await {
        Ok(base) => base,
        Err(()) => repo_output(dir, &["merge-base", "origin/main", "HEAD"]).await?,
    };
    let base = base.trim();
    let stat = repo_output(dir, &["diff", "--numstat", "--no-renames", "-z", base]).await?;
    let mut files = Vec::new();
    let (mut added, mut removed) = (0_usize, 0_usize);
    for row in stat.split('\0') {
        let fields: Vec<&str> = row.splitn(3, '\t').collect();
        if fields.len() != 3 {
            continue;
        }
        added += fields[0].parse().unwrap_or(0);
        removed += fields[1].parse().unwrap_or(0);
        files.push(fields[2].to_owned());
    }
    if files.is_empty() {
        return Ok(String::new());
    }
    let mut body = format!(
        "<h3>{} files, +{} −{}</h3><style>pre{{white-space:pre-wrap;overflow-wrap:anywhere}}summary{{cursor:pointer}}</style>",
        files.len(),
        added,
        removed
    );
    for (index, file) in files.iter().enumerate() {
        let diff = repo_output(
            dir,
            &["diff", "--no-ext-diff", "--no-renames", base, "--", file],
        )
        .await?;
        let fragment = format!(
            "<details><summary>{}</summary><pre>{}</pre></details>",
            escape(file),
            escape(&diff)
        );
        if body.len() + fragment.len() > LIMIT - 100 {
            body.push_str(&format!(
                "<p>diff truncated, {} files more</p>",
                files.len() - index
            ));
            break;
        }
        body.push_str(&fragment);
    }
    Ok(body)
}

/// Go's `repoOutput`: one git command in the checkout, with prompting disabled.
async fn repo_output(dir: &Path, args: &[&str]) -> Result<String, ()> {
    let child = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output();
    let output = tokio::time::timeout(Duration::from_secs(20), child)
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    if !output.status.success() {
        return Err(());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Go's `html.EscapeString`, so a path or a diff cannot end the fragment early.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&#34;"),
            other => out.push(other),
        }
    }
    out
}

/// Writes the card owner-readable, as Go's `os.WriteFile(..., 0600)` does.
fn write_private(path: &Path, source: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(source.as_bytes())?;
    file.sync_all()
}

/// Go's `ID()`: a fresh 32-character hex identifier.
fn new_id() -> String {
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .expect("system randomness");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
