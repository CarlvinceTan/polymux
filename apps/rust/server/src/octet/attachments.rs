//! Go's `durableSession.content` for a message's attachments: a text block naming each file, its local copy and its
//! extracted text, and for a vision model the images themselves. An image goes as uploaded when its type and size
//! fit, else as the poster made at upload, so a turn stays within the worker's frame.

use base64::Engine as _;
use polymux_store::{Attachment, Store};
use serde_json::{Value, json};

/// The most images one turn carries, and their base64 size altogether.
const MAX_IMAGES: usize = 4;
const BUDGET: usize = 400_000;
/// Image types every vision provider takes.
const TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The images a turn sends, when its model can see them.
pub(super) struct Images {
    pub(super) list: Vec<Value>,
    left: usize,
}

impl Images {
    pub(super) fn new(vision: bool) -> Self {
        Self {
            list: Vec::new(),
            left: if vision { BUDGET } else { 0 },
        }
    }

    fn add(&mut self, path: &str, file: &Attachment) {
        if self.left == 0 || self.list.len() >= MAX_IMAGES || file.kind != "image" {
            return;
        }
        // The original when providers take its type, else the poster.
        let candidates = [
            (path.to_owned(), file.mime_type.as_str()),
            (format!("{path}.jpg"), "image/jpeg"),
        ];
        for (candidate, mime) in candidates {
            if !TYPES.contains(&mime) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&candidate) else {
                continue;
            };
            let encoded = (meta.len() as usize).div_ceil(3) * 4;
            if !meta.is_file() || encoded > self.left {
                continue;
            }
            let Ok(bytes) = std::fs::read(&candidate) else {
                continue;
            };
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            self.left -= data.len().min(self.left);
            self.list.push(json!({ "mime_type": mime, "data": data }));
            return;
        }
    }
}

/// The text block for one attachment, adding its image to `images` when the model can see it.
pub(super) fn describe(store: &Store, file: &Attachment, images: &mut Images) -> String {
    let (record, path) = match store.attachment(&file.id) {
        Ok(found) => found,
        Err(_) => (file.clone(), String::new()),
    };
    images.add(&path, &record);
    let mut text = format!("Attachment: {} ({})", record.name, record.mime_type);
    if !path.is_empty() {
        text.push_str(&format!("\nLocal file: {path}"));
    }
    if let Some(extracted) = record.extracted_text.as_ref().or(file.extracted_text.as_ref()) {
        text.push('\n');
        text.push_str(extracted);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(kind: &str, mime: &str) -> Attachment {
        Attachment {
            id: "a1".into(),
            kind: kind.into(),
            name: "photo".into(),
            mime_type: mime.into(),
            ..Default::default()
        }
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("polymux-attach-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_vision_model_gets_the_original_or_the_poster_and_others_get_none() {
        let dir = scratch("pick");
        let path = dir.join("a1");
        std::fs::write(&path, b"original").unwrap();
        std::fs::write(dir.join("a1.jpg"), b"poster").unwrap();
        let path = path.to_str().unwrap();
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let mut images = Images::new(true);
        images.add(path, &file("image", "image/png"));
        assert_eq!(images.list[0]["data"], encode(b"original"));
        assert_eq!(images.list[0]["mime_type"], "image/png");
        // A type providers don't take, or an original too big, goes as the poster.
        let mut images = Images::new(true);
        images.add(path, &file("image", "image/heic"));
        assert_eq!(images.list[0]["data"], encode(b"poster"));
        std::fs::write(dir.join("a1"), vec![0u8; BUDGET]).unwrap();
        let mut images = Images::new(true);
        images.add(path, &file("image", "image/png"));
        assert_eq!(images.list[0]["data"], encode(b"poster"));
        let mut blind = Images::new(false);
        blind.add(path, &file("image", "image/png"));
        assert!(blind.list.is_empty());
        let mut audio = Images::new(true);
        audio.add(path, &file("audio", "audio/m4a"));
        assert!(audio.list.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn images_stop_at_the_count_and_the_budget() {
        let dir = scratch("budget");
        let mut images = Images::new(true);
        for n in 0..6 {
            let path = dir.join(format!("i{n}"));
            std::fs::write(&path, vec![1u8; 10]).unwrap();
            images.add(path.to_str().unwrap(), &file("image", "image/png"));
        }
        assert_eq!(images.list.len(), MAX_IMAGES);
        let big = dir.join("big");
        std::fs::write(&big, vec![1u8; BUDGET]).unwrap();
        let mut images = Images::new(true);
        images.add(big.to_str().unwrap(), &file("image", "image/png"));
        assert!(images.list.is_empty(), "an image over the budget is left out");
        let _ = std::fs::remove_dir_all(dir);
    }
}
