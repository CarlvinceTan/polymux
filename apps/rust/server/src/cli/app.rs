// Ports apps/server/cmd/polymux/app.go: `app download` fetches the signed
// desktop disk image and checks it with macOS before keeping it.
use super::{Result, fail};
use std::ffi::OsString;

pub(crate) async fn run(args: &[OsString]) -> Result<()> {
    if args.len() != 1 || args[0] != "download" {
        return Err(fail("usage: polymux app download"));
    }
    if !cfg!(target_os = "macos") {
        return Err(fail("the Polymux desktop app is available on macOS only"));
    }
    #[cfg(target_os = "macos")]
    return download::run().await;
    #[cfg(not(target_os = "macos"))]
    unreachable!("only macOS downloads the desktop app")
}

#[cfg(target_os = "macos")]
mod download {
    use super::super::{Result, fail};
    use serde::Deserialize;
    use std::{
        fs::{self, OpenOptions},
        io::Write,
        os::unix::fs::OpenOptionsExt,
        path::{Path, PathBuf},
        process::Command,
        time::Duration,
    };

    const DOWNLOADS: &str = "https://polymux.com/api/downloads";
    const RELEASE: &str = "https://github.com/CarlvinceTan/polymux/releases/download/";
    const BUDGET: u64 = 1 << 30;

    #[derive(Deserialize)]
    struct Release {
        #[serde(default)]
        version: String,
        #[serde(default)]
        platforms: Platforms,
    }

    #[derive(Default, Deserialize)]
    struct Platforms {
        #[serde(default, rename = "macOS", alias = "MacOS", alias = "macos")]
        macos: Asset,
    }

    #[derive(Default, Deserialize)]
    struct Asset {
        #[serde(default)]
        url: String,
        #[serde(default)]
        size: i64,
    }

    pub(super) async fn run() -> Result<()> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 || attempt.url().scheme() != "https" {
                    attempt.error("unexpected download redirect")
                } else {
                    attempt.follow()
                }
            }))
            .build()?;
        let name = download(&client, Path::new(".")).await?;
        println!("Downloaded {name}. Open it and drag Polymux into Applications.");
        Ok(())
    }

    async fn download(client: &reqwest::Client, dir: &Path) -> Result<String> {
        let info = client
            .get(DOWNLOADS)
            .send()
            .await
            .map_err(|err| fail(format!("look up the stable Mac release: {err}")))?;
        if info.status() != reqwest::StatusCode::OK {
            return Err(fail(format!(
                "stable Mac release unavailable (HTTP {})",
                info.status().as_u16()
            )));
        }
        let body = info.bytes().await?;
        let release: Release = serde_json::from_slice(&body[..body.len().min(64 << 10)])
            .map_err(|err| fail(format!("read release information: {err}")))?;
        let name = format!("Polymux-{}-arm64.dmg", release.version);
        let asset = release.platforms.macos;
        if !stable(&release.version)
            || asset.url != format!("{RELEASE}stable-v{}/{name}", release.version)
            || asset.size <= 0
            || asset.size as u64 > BUDGET
        {
            return Err(fail("no valid stable Mac disk image"));
        }
        let response = client
            .get(&asset.url)
            .send()
            .await
            .map_err(|err| fail(format!("download disk image: {err}")))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(fail(format!(
                "download disk image: HTTP {}",
                response.status().as_u16()
            )));
        }
        let body = response.bytes().await?;
        let pointer = temp_path(dir);
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&pointer)?;
        let outcome = file
            .write_all(&body[..body.len().min(asset.size as usize + 1)])
            .and_then(|()| file.flush());
        drop(file);
        if let Err(err) = outcome {
            let _ = fs::remove_file(&pointer);
            return Err(fail(format!("save disk image: {err}")));
        }
        if body.len() as i64 != asset.size {
            let _ = fs::remove_file(&pointer);
            return Err(fail("disk image size did not match the release"));
        }
        let refusal = match Command::new("/usr/sbin/spctl")
            .args([
                "--assess",
                "--type",
                "open",
                "--context",
                "context:primary-signature",
            ])
            .arg(&pointer)
            .status()
        {
            Ok(status) if status.success() => None,
            Ok(status) => Some(status.to_string()),
            Err(err) => Some(err.to_string()),
        };
        if let Some(refusal) = refusal {
            let _ = fs::remove_file(&pointer);
            return Err(fail(format!(
                "macOS did not accept the disk image signature: {refusal}"
            )));
        }
        let kept = fs::hard_link(&pointer, dir.join(&name));
        let _ = fs::remove_file(&pointer);
        kept.map_err(|err| {
            fail(format!(
                "save {name} without replacing an existing file: {err}"
            ))
        })?;
        Ok(name)
    }

    /// A private name in `dir`, as `os.CreateTemp` picks one.
    fn temp_path(dir: &Path) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        dir.join(format!(".polymux-{}-{nanos}.dmg", std::process::id()))
    }

    /// Go's `stableVersion` pattern: three dotted numbers, nothing else.
    fn stable(version: &str) -> bool {
        let parts: Vec<&str> = version.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    }
}
