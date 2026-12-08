//! Go's `packages/search/video.go`: evenly spaced JPEG frames and the first
//! minute of sound from a clip, both through the `ffmpeg` family on PATH.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::process::Command;

/// Keeps a clip well inside the model's 58-frame, 8K-token window.
const MAX_FRAMES: u32 = 8;
/// Bounds the soundtrack sent with a clip so frames and audio share the window.
const MAX_AUDIO: u32 = 60;
const LIMIT: Duration = Duration::from_secs(30);

/// A scratch folder removed when dropped, Go's `os.MkdirTemp` plus `RemoveAll`.
struct Scratch(PathBuf);

impl Scratch {
    fn new(prefix: &str) -> Option<Self> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{nanos}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).ok()?;
        Some(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn run(command: &mut Command) -> Option<Vec<u8>> {
    command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = command.output().await.ok()?;
    output.status.success().then_some(output.stdout)
}

/// Evenly spaced JPEG frames of a clip, or none when ffmpeg cannot read it.
pub(crate) async fn frames(path: &str) -> Vec<Vec<u8>> {
    tokio::time::timeout(LIMIT, sample(path))
        .await
        .unwrap_or_default()
}

async fn sample(path: &str) -> Vec<Vec<u8>> {
    let Some(out) = run(Command::new("ffprobe").args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=nw=1:nk=1",
        path,
    ]))
    .await
    else {
        return Vec::new();
    };
    let Ok(seconds) = String::from_utf8_lossy(&out).trim().parse::<f64>() else {
        return Vec::new();
    };
    if seconds.is_nan() || seconds <= 0.0 || seconds.is_infinite() {
        return Vec::new();
    }
    let count = MAX_FRAMES.min(1.max((seconds / 4.0).ceil() as u32));
    let Some(dir) = Scratch::new("frames") else {
        return Vec::new();
    };
    let rate = format!("{:.6}", f64::from(count) / seconds);
    let pattern = dir.0.join("%02d.jpg");
    let pattern = pattern.to_string_lossy().into_owned();
    if run(Command::new("ffmpeg").args([
        "-v",
        "error",
        "-i",
        path,
        "-vf",
        &format!("fps={rate},scale=448:-2"),
        "-frames:v",
        &count.to_string(),
        &pattern,
    ]))
    .await
    .is_none()
    {
        return Vec::new();
    }
    let mut names: Vec<PathBuf> = std::fs::read_dir(&dir.0)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|name| name.extension().is_some_and(|ext| ext == "jpg"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
        .iter()
        .filter_map(|name: &PathBuf| std::fs::read(name).ok())
        .collect()
}

/// The clip's first minute as 16 kHz mono WAV, or nothing when it has no sound.
pub(crate) async fn audio(path: &str) -> Option<Vec<u8>> {
    tokio::time::timeout(LIMIT, track(path)).await.ok()?
}

async fn track(path: &str) -> Option<Vec<u8>> {
    let dir = Scratch::new("audio")?;
    let out: &Path = &dir.0.join("track.wav");
    run(Command::new("ffmpeg").args([
        "-v",
        "error",
        "-i",
        path,
        "-vn",
        "-t",
        &MAX_AUDIO.to_string(),
        "-ac",
        "1",
        "-ar",
        "16000",
        &out.to_string_lossy(),
    ]))
    .await?;
    let data = std::fs::read(out).ok()?;
    (data.len() > 44).then_some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(dir: &Path, name: &str, seconds: u32, sound: bool) -> Option<String> {
        let out = dir.join(name);
        let duration = format!("testsrc=duration={seconds}:size=160x120:rate=10");
        let sine = format!("sine=duration={seconds}");
        let mut args = vec!["-v", "error", "-y", "-f", "lavfi", "-i", &duration];
        if sound {
            args.extend(["-f", "lavfi", "-i", &sine, "-shortest"]);
        }
        let status = std::process::Command::new("ffmpeg")
            .args(args)
            .arg(&out)
            .status()
            .ok()?;
        status.success().then(|| out.to_string_lossy().into_owned())
    }

    #[tokio::test]
    async fn samples_one_frame_per_four_seconds_up_to_eight() {
        let Some(dir) = Scratch::new("video-test") else {
            return;
        };
        for (seconds, want) in [(2, 1), (9, 3), (60, 8)] {
            let Some(path) = clip(&dir.0, &format!("{seconds}.mp4"), seconds, false) else {
                eprintln!("ffmpeg is not installed; skipping");
                return;
            };
            let frames = frames(&path).await;
            assert_eq!(frames.len(), want, "{seconds}s clip");
            assert!(frames.iter().all(|frame| frame.starts_with(&[0xff, 0xd8])));
        }
    }

    #[tokio::test]
    async fn audio_is_mono_wav_only_when_the_clip_has_sound() {
        let Some(dir) = Scratch::new("video-test") else {
            return;
        };
        let Some(loud) = clip(&dir.0, "loud.mp4", 3, true) else {
            eprintln!("ffmpeg is not installed; skipping");
            return;
        };
        let silent = clip(&dir.0, "silent.mp4", 3, false).unwrap();
        let wav = audio(&loud).await.expect("sound");
        assert_eq!(&wav[..4], b"RIFF");
        assert!(audio(&silent).await.is_none());
        let junk = dir.0.join("junk.mp4");
        std::fs::write(&junk, b"not a video").unwrap();
        let junk = junk.to_string_lossy().into_owned();
        assert!(frames(&junk).await.is_empty());
        assert!(audio(&junk).await.is_none());
        assert!(frames("/nonexistent/clip.mp4").await.is_empty());
    }
}
