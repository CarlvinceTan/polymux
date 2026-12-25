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
    let (data, message) = (data_dir(manage), message_id(manage));
    publish_file(
        &mut ManageSink(manage),
        &data,
        &message,
        call_id,
        &name,
        "",
        &path,
    )
}

/// Where `publish_file` finds and records attachments: a roster turn's live reply, or a
/// background delivery.
pub(crate) trait Sink: Send {
    fn find(&mut self, id: &str) -> Option<(Attachment, String)>;
    fn publish(&mut self, attachment: Attachment, path: &str) -> Result<()>;
}

struct ManageSink<'a, 'b>(&'a mut Manage<'b>);

impl Sink for ManageSink<'_, '_> {
    fn find(&mut self, id: &str) -> Option<(Attachment, String)> {
        self.0.store.attachment(id).ok()
    }

    fn publish(&mut self, attachment: Attachment, path: &str) -> Result<()> {
        publish(self.0.store, self.0.reply, attachment, path)
    }
}

fn data_dir(manage: &Manage<'_>) -> PathBuf {
    manage.data.to_path_buf()
}

fn message_id(manage: &Manage<'_>) -> String {
    manage.reply.id.clone()
}

/// Go's `outputFiles.publish`: saves a copy of `source` as the attachment this message and
/// call identify, publishing it once. An empty `mime` is read from the name, then the bytes.
pub(crate) fn publish_file(
    sink: &mut dyn Sink,
    data: &Path,
    message: &str,
    call_id: &str,
    name: &str,
    mime: &str,
    source: &Path,
) -> Result<String> {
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
    let size = File::open(source)
        .and_then(|file| file.metadata())
        .map_err(|_| "copy output")?
        .len();
    if size > OUTPUT_LIMIT {
        return Err("output file exceeds 128 MB".into());
    }
    let mime = if mime.is_empty() {
        output_mime(&name, source)
    } else {
        mime.to_owned()
    };
    let mime = mime.split(';').next().unwrap_or_default().to_owned();
    let id = short_hash(&format!("output\x00{message}\x00{call_id}"));
    let attachments = data.join("attachments");
    let stored = attachments.join(&id);
    // A reused identity must publish the same bytes, like Go.
    if let Some((saved, existing)) = sink.find(&id) {
        if saved.name != name
            || saved.mime_type != mime
            || saved.size != size as i64
            || !same_bytes(source, &existing)
        {
            return Err("file tool identity was reused with different content".into());
        }
        sink.publish(saved.clone(), &existing)?;
        return receipt(&saved);
    }
    private_dir(&attachments)?;
    let mut input = File::open(source).map_err(|_| "copy output")?;
    let mut copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stored)
        .map_err(|_| "save output")?;
    let copied = std::io::copy(&mut input, &mut copy).and_then(|_| copy.sync_all());
    if copied.is_err() {
        let _ = fs::remove_file(&stored);
        return Err("copy output".into());
    }
    let size = copy
        .metadata()
        .map(|info| info.len() as i64)
        .unwrap_or_default();
    let media = mime.split('/').next().unwrap_or_default();
    let kind = match media {
        "image" | "video" | "audio" => media,
        _ => "file",
    };
    let mut attachment = Attachment {
        id: id.clone(),
        kind: kind.to_owned(),
        name,
        mime_type: mime.clone(),
        size,
        url: format!("/attachments/{id}/content"),
        indexing_state: "pending".into(),
        ..Default::default()
    };
    if kind == "image" {
        if let Some((width, height)) = image_size(&stored) {
            attachment.width = Some(width as f64);
            attachment.height = Some(height as f64);
        }
    }
    let poster = PathBuf::from(format!("{}.jpg", stored.display()));
    if (kind == "image" || kind == "video") && make_thumbnail(&stored, &poster, kind).is_ok() {
        attachment.thumbnail_url = Some(format!("/attachments/{id}/thumbnail"));
    }
    if let Err(error) = sink.publish(
        attachment.clone(),
        stored.to_str().ok_or("non-UTF-8 attachment path")?,
    ) {
        let _ = fs::remove_file(&stored);
        let _ = fs::remove_file(&poster);
        return Err(error);
    }
    receipt(&attachment)
}

/// Go's `makeThumbnail`: a JPEG no larger than 512 pixels either way, or a video's first frame.
pub(crate) fn make_thumbnail(path: &Path, output: &Path, kind: &str) -> Result<()> {
    let ffmpeg = |input: &Path| -> Result<()> {
        let mut command = std::process::Command::new("ffmpeg");
        command.args(["-v", "error", "-y"]);
        if kind == "video" {
            command.args(["-ss", "0"]);
        }
        let mut child = command
            .arg("-i")
            .arg(input)
            .args(["-frames:v", "1", "-vf", "scale=512:-2"])
            .arg(output)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let start = std::time::Instant::now();
        loop {
            match child.try_wait()? {
                Some(status) if status.success() => return Ok(()),
                Some(_) => return Err("ffmpeg could not make a poster".into()),
                None if start.elapsed() > std::time::Duration::from_secs(20) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("ffmpeg timed out".into());
                }
                None => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
    };
    if kind == "video" {
        return ffmpeg(path);
    }
    let reader = image::ImageReader::open(path)?.with_guessed_format()?;
    let Ok((width, height)) = reader.into_dimensions() else {
        return ffmpeg(path);
    };
    if width > 16000 || height > 16000 || u64::from(width) * u64::from(height) > 64_000_000 {
        return Err("image is too large for thumbnail".into());
    }
    let Ok(decoded) = image::ImageReader::open(path)?
        .with_guessed_format()?
        .decode()
    else {
        return ffmpeg(path);
    };
    let (mut w, mut h) = (width, height);
    if w > 512 || h > 512 {
        if w > h {
            h = (h * 512 / w).max(1);
            w = 512;
        } else {
            w = (w * 512 / h).max(1);
            h = 512;
        }
    }
    let scaled = if (w, h) == (width, height) {
        decoded
    } else {
        decoded.resize_exact(w, h, image::imageops::FilterType::CatmullRom)
    };
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(output)?;
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, 80)
        .encode_image(&image::DynamicImage::ImageRgb8(scaled.to_rgb8()))?;
    Ok(())
}

/// Go's `image.DecodeConfig`: the pixel size a PNG, JPEG or GIF header declares.
pub(crate) fn image_size(path: &Path) -> Option<(u32, u32)> {
    let mut head = Vec::new();
    File::open(path)
        .ok()?
        .take(1 << 20)
        .read_to_end(&mut head)
        .ok()?;
    let size = if head.starts_with(b"\x89PNG\r\n\x1a\n") && head.len() >= 24 {
        (
            u32::from_be_bytes(head[16..20].try_into().ok()?),
            u32::from_be_bytes(head[20..24].try_into().ok()?),
        )
    } else if head.starts_with(b"GIF8") && head.len() >= 10 {
        (
            u32::from(u16::from_le_bytes(head[6..8].try_into().ok()?)),
            u32::from(u16::from_le_bytes(head[8..10].try_into().ok()?)),
        )
    } else if head.starts_with(&[0xff, 0xd8]) {
        jpeg_size(&head)?
    } else {
        return None;
    };
    (size.0 > 0 && size.1 > 0).then_some(size)
}

fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    while at + 4 <= bytes.len() {
        if bytes[at] != 0xff {
            return None;
        }
        let marker = bytes[at + 1];
        if marker == 0xff {
            at += 1;
            continue;
        }
        if (0xd0..=0xd9).contains(&marker) || marker == 0x01 {
            at += 2;
            continue;
        }
        let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            let body = bytes.get(at + 4..at + 4 + 5)?;
            return Some((
                u32::from(u16::from_be_bytes([body[3], body[4]])),
                u32::from(u16::from_be_bytes([body[1], body[2]])),
            ));
        }
        at += 2 + length;
    }
    None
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

/// Attaches a file to the turn's reply, keeping the published parts on the live reply as Go's
/// stream does.
pub(crate) fn publish(
    store: &mut polymux_store::Store,
    reply: &mut polymux_store::Message,
    attachment: Attachment,
    path: &str,
) -> Result<()> {
    let mut next = reply.clone();
    next.parts.get_or_insert_default().push(Part {
        kind: "attachment".into(),
        attachment: Some(attachment.clone()),
        ..Default::default()
    });
    let event = MessageEvent {
        conversation_id: reply.thread_id.clone(),
        kind: "message.attachment".into(),
        message_id: Some(reply.id.clone()),
        agent_id: reply.agent_id.clone(),
        run_id: reply.run_id.clone(),
        attachment: Some(attachment.clone()),
        ..Default::default()
    };
    match store.publish_attachment(&attachment, path, event, Some(next)) {
        Ok(published) => {
            if let Some(message) = published.message {
                *reply = message;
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
