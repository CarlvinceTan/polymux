use crate::{State, approval::GateClient};
use base64::{Engine, engine::general_purpose::STANDARD};
use polymux_store::{Attachment, Message, MessageEvent, Part, Run};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use std::{
    error::Error,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const MODEL: &str = "test-model";
const PROVIDER: &str = "media-test";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    prompt: String,
}

impl Input {
    pub(crate) fn parse(args: &RawValue) -> Result<Self> {
        let input: Self = serde_json::from_str(args.get())?;
        if input.prompt.trim().is_empty() || input.prompt.chars().count() > 4000 {
            return Err("prompt must contain 1 to 4000 UTF-8 characters".into());
        }
        Ok(input)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Job<'a> {
    id: String,
    owner: &'a str,
    conversation: &'a str,
    kind: &'static str,
    prompt: &'a str,
    provider: &'static str,
    #[serde(rename = "type")]
    provider_type: &'static str,
    #[serde(rename = "baseURL")]
    base_url: String,
    model: &'static str,
    status: &'static str,
    message: String,
    call: &'a str,
    delivered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime: Option<&'static str>,
}

pub(crate) async fn generate(
    client: &GateClient,
    root: &Path,
    state: &State,
    run: &Run,
    reply: &mut Message,
    call: &str,
    input: Input,
) -> Result<String> {
    let dir = private_dir(root.join("media-jobs"))?;
    let id = short_hash(&format!(
        "{}\0{}\0{}\0{call}",
        run.agent_id, run.conversation_id, reply.id
    ));
    let mut job = Job {
        id,
        owner: &run.agent_id,
        conversation: &run.conversation_id,
        kind: "image",
        prompt: &input.prompt,
        provider: PROVIDER,
        provider_type: "openai",
        base_url: format!("{}/v1", client.origin()),
        model: MODEL,
        status: "uncertain",
        message: reply.id.clone(),
        call,
        delivered: false,
        mime: None,
    };
    let path = dir.join(format!("{}.json", job.id));
    match path.symlink_metadata() {
        Ok(_) => {
            return Err(format!(
                "media job {} already exists; do not resubmit automatically",
                job.id
            )
            .into());
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    save(&path, &serde_json::to_vec(&job)?, false)?;
    #[derive(Deserialize)]
    struct Output {
        data: Vec<Image>,
    }
    #[derive(Deserialize)]
    struct Image {
        b64_json: String,
    }
    let output: Output = client
        .post(
            "/v1/images/generations",
            json!({
                "model":MODEL,"prompt":input.prompt,"n":1,"output_format":"png"
            }),
        )
        .await
        .map_err(|_| {
            format!(
                "image job {} could not complete; do not resubmit automatically",
                job.id
            )
        })?;
    let image = output
        .data
        .first()
        .ok_or("image provider returned no image")?;
    let bytes = STANDARD.decode(&image.b64_json)?;
    let (width, height) = dimensions(&bytes).ok_or("image provider returned no valid PNG bytes")?;
    save(&dir.join(format!("{}.bin", job.id)), &bytes, false)?;
    job.status = "ready";
    job.mime = Some("image/png");
    save(&path, &serde_json::to_vec(&job)?, true)?;

    let id = short_hash(&format!("output\0{}\0{call}", reply.id));
    let output_dir = private_dir(root.join("attachments"))?;
    let output_path = output_dir.join(&id);
    save(&output_path, &bytes, false)?;
    let attachment = Attachment {
        id: id.clone(),
        kind: "image".into(),
        name: "Generated image.png".into(),
        mime_type: "image/png".into(),
        size: bytes.len() as i64,
        url: format!("/attachments/{id}/content"),
        indexing_state: "pending".into(),
        width: Some(width.into()),
        height: Some(height.into()),
        ..Default::default()
    };
    let event = MessageEvent {
        conversation_id: run.conversation_id.clone(),
        kind: "message.attachment".into(),
        message_id: Some(reply.id.clone()),
        agent_id: Some(run.agent_id.clone()),
        run_id: Some(run.id.clone()),
        attachment: Some(attachment.clone()),
        ..Default::default()
    };
    // Build the candidate without modifying the live reply until the journal commits.
    let mut next: Message = serde_json::from_value(serde_json::to_value(&*reply)?)?;
    next.parts.get_or_insert_default().push(Part {
        kind: "attachment".into(),
        attachment: Some(attachment.clone()),
        ..Default::default()
    });
    let published = state.lock().unwrap().publish_attachment(
        &attachment,
        output_path.to_str().ok_or("non-UTF-8 fixture path")?,
        event,
        Some(next),
    );
    match published {
        Ok(event) => *reply = event.message.ok_or("missing published media reply")?,
        Err(err) => {
            let _ = fs::remove_file(&output_path);
            return Err(err.into());
        }
    }
    job.delivered = true;
    save(&path, &serde_json::to_vec(&job)?, true)?;
    Ok("Attached Generated image.png to the conversation.".into())
}

pub(crate) fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const MAX_DECODE: usize = 16 << 20;
    let mut decoder = png::Decoder::new_with_limits(
        std::io::Cursor::new(bytes),
        png::Limits { bytes: MAX_DECODE },
    );
    let info = decoder.read_header_info().ok()?;
    let dimensions = (info.width, info.height);
    if info.width > 4096 || info.height > 4096 {
        return None;
    }
    let mut reader = decoder.read_info().ok()?;
    let size = reader
        .output_buffer_size()
        .filter(|size| *size <= MAX_DECODE)?;
    if reader.info().animation_control.is_some() {
        return None;
    }
    reader.next_frame(&mut vec![0; size]).ok()?;
    reader.finish().ok()?;
    Some(dimensions)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").unwrap();
    }
    out
}

fn short_hash(value: &str) -> String {
    hex(&digest::digest(&digest::SHA256, value.as_bytes()).as_ref()[..16])
}

fn private_dir(dir: PathBuf) -> Result<PathBuf> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    if crate::sys::canonicalize(&dir)? != dir || !dir.is_dir() {
        return Err("invalid fixture media directory".into());
    }
    Ok(dir)
}

fn save(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    let dir = path.parent().ok_or("missing media directory")?;
    let mut random = [0u8; 16];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| "media temporary name randomness unavailable")?;
    let tmp = dir.join(format!(".media-{}", hex(&random)));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if replace {
            fs::rename(&tmp, path)?;
        } else {
            fs::hard_link(&tmp, path)?;
            fs::remove_file(&tmp)?;
        }
        crate::sys::sync_dir(dir)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_pixels_and_checks_png_chunks() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgb);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[0, 0, 255]).unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(dimensions(&bytes), Some((1, 1)));
        assert_eq!(dimensions(&bytes[..24]), None);
        assert_eq!(dimensions(&bytes[..bytes.len() - 1]), None);
        let mut corrupt = bytes.clone();
        let idat = corrupt
            .windows(4)
            .position(|chunk| chunk == b"IDAT")
            .unwrap();
        let size = u32::from_be_bytes(corrupt[idat - 4..idat].try_into().unwrap()) as usize;
        corrupt[idat + 4 + size] ^= 1;
        assert_eq!(dimensions(&corrupt), None);
    }
}
