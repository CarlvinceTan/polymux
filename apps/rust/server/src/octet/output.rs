//! Go's `attach_file`: copies one regular workspace file into the attachments
//! folder and publishes it onto the reply.
use super::manage::Manage;
use crate::octet::Result;
use polymux_store::{Attachment, MessageEvent, Part};
use ring::digest;
use serde_json::value::RawValue;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

const OUTPUT_LIMIT: u64 = 128 << 20;

pub(super) fn execute(manage: &mut Manage<'_>, call_id: &str, args: &RawValue) -> Result<String> {
    if call_id.is_empty() {
        return Err("file delivery requires an active reply and tool call identity".into());
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        path: String,
        #[serde(default)]
        name: String,
    }
    let input: Input = serde_json::from_str(args.get())?;
    if input.path.trim().is_empty() || input.path.len() > 4096 {
        return Err("provide a file path up to 4096 characters".into());
    }
    let path = if Path::new(&input.path).is_absolute() {
        PathBuf::from(&input.path)
    } else if manage.cwd.as_os_str().is_empty() {
        return Err("workspace is unavailable; provide an absolute file path".into());
    } else {
        manage.cwd.join(&input.path)
    };
    let mut source = File::open(&path).map_err(|error| format!("open output file: {error}"))?;
    let info = source
        .metadata()
        .map_err(|error| format!("open output file: {error}"))?;
    if !info.is_file() {
        return Err("output must be a regular file".into());
    }
    if info.len() > OUTPUT_LIMIT {
        return Err("output file exceeds 128 MB".into());
    }
    let name = if input.name.is_empty() {
        Path::new(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned()
    } else {
        input.name.clone()
    };
    if name.chars().count() > 255 || name.chars().any(char::is_control) {
        return Err("filename must contain up to 255 printable characters".into());
    }
    let name = name.trim().replace('\\', "/");
    let name = Path::new(&name)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    if matches!(name.as_str(), "" | "." | ".." | "/") {
        return Err("provide a filename".into());
    }
    let id = short_hash(&format!("output\x00{}\x00{call_id}", manage.reply.id));
    let attachments = manage.data.join("attachments");
    let stored = attachments.join(&id);
    // A reused identity must publish the same bytes, like Go.
    if let Ok((saved, existing)) = manage.store.attachment(&id) {
        if !same_bytes(&path, &existing) {
            return Err("file tool identity was reused with different content".into());
        }
        publish(manage, saved.clone(), &existing)?;
        return receipt(&saved);
    }
    private_dir(&attachments)?;
    let mut copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stored)
        .map_err(|_| "save output")?;
    let copied = std::io::copy(&mut source, &mut copy).and_then(|_| copy.sync_all());
    if copied.is_err() {
        let _ = fs::remove_file(&stored);
        return Err("copy output".into());
    }
    let size = copy
        .metadata()
        .map(|info| info.len() as i64)
        .unwrap_or_default();
    let mime = output_mime(&name, &stored);
    let media = mime.split('/').next().unwrap_or_default();
    let kind = match media {
        "image" | "video" | "audio" => media,
        _ => "file",
    };
    let attachment = Attachment {
        id: id.clone(),
        kind: kind.to_owned(),
        name,
        mime_type: mime,
        size,
        url: format!("/attachments/{id}/content"),
        indexing_state: "pending".into(),
        ..Default::default()
    };
    if let Err(error) = publish(
        manage,
        attachment.clone(),
        stored.to_str().ok_or("non-UTF-8 attachment path")?,
    ) {
        let _ = fs::remove_file(&stored);
        return Err(error);
    }
    receipt(&attachment)
}

/// Go's output MIME: the extension's type, else the file's first 512 bytes.
fn output_mime(name: &str, path: &Path) -> String {
    use crate::serve::attachment::upload::mime;
    let typed = mime::content_type(name, "");
    if typed != "application/octet-stream" {
        return typed;
    }
    let mut prefix = Vec::new();
    if let Ok(mut file) = File::open(path) {
        let _ = file.read_to_end(&mut prefix);
    }
    mime::detect(&prefix)
}

fn same_bytes(left: &Path, right: &str) -> bool {
    let Ok(mut a) = File::open(left) else {
        return false;
    };
    let Ok(mut b) = File::open(right) else {
        return false;
    };
    let mut left_hash = digest::Context::new(&digest::SHA256);
    let mut right_hash = digest::Context::new(&digest::SHA256);
    if read_hash(&mut a, &mut left_hash).is_err() || read_hash(&mut b, &mut right_hash).is_err() {
        return false;
    }
    left_hash.finish().as_ref() == right_hash.finish().as_ref()
}

fn read_hash(file: &mut File, context: &mut digest::Context) -> std::io::Result<()> {
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        context.update(&buffer[..read]);
    }
}

fn publish(manage: &mut Manage<'_>, attachment: Attachment, path: &str) -> Result<()> {
    let mut next = manage.reply.clone();
    next.parts.get_or_insert_default().push(Part {
        kind: "attachment".into(),
        attachment: Some(attachment.clone()),
        ..Default::default()
    });
    let event = MessageEvent {
        conversation_id: manage.reply.thread_id.clone(),
        kind: "message.attachment".into(),
        message_id: Some(manage.reply.id.clone()),
        agent_id: manage.reply.agent_id.clone(),
        run_id: manage.reply.run_id.clone(),
        attachment: Some(attachment.clone()),
        ..Default::default()
    };
    match manage
        .store
        .publish_attachment(&attachment, path, event, Some(next))
    {
        Ok(published) => {
            // Keep the published parts on the live reply, as Go's stream does.
            if let Some(message) = published.message {
                *manage.reply = message;
            }
            Ok(())
        }
        Err(_) => Err("deliver output".into()),
    }
}

fn receipt(attachment: &Attachment) -> Result<String> {
    Ok(format!("Attached {} to the conversation.", attachment.name))
}

fn short_hash(value: &str) -> String {
    let hash = digest::digest(&digest::SHA256, value.as_bytes());
    hash.as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("create the attachment folder".into()),
    }
    Ok(())
}
