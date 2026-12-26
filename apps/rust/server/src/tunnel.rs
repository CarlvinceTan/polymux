use crate::sys::{DirBuilderExt, OpenOptionsExt};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{Ed25519KeyPair, KeyPair},
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::watch,
    time::{sleep, timeout},
};
use zeroize::Zeroizing;

const VERSION: &str = "0.40.4";
const ARCHIVE_LIMIT: u64 = 64 << 20;

/// Pinned release archives; a download that does not match is never run.
const CHECKSUMS: [(&str, &str); 5] = [
    (
        "darwin-aarch64",
        "5d445cc123d9d615ae12f0e2a8e98d256cbc0692ff43b44d7418df6abccb6a77",
    ),
    (
        "darwin-x86_64",
        "4152777ec2a53aa625db23eaeb0315d01f8c06074c7564f0970f079a5ca60c99",
    ),
    (
        "linux-aarch64",
        "71da64f13fec9f429626ea42df36d91fbed3b3b8e8dedd4038f41661d0eed9d7",
    ),
    (
        "linux-x86_64",
        "579cca9f0a52fe5ffff4e5872afa70c5d7c35f9400e271d5fdfc2f2eb0799d46",
    ),
    (
        "windows-x86_64",
        "aee3d236629c7d6858a41880b82e840a374ad69080adc004ef94834114f5a10a",
    ),
];
/// The program inside a release archive.
const PROGRAM: &str = if cfg!(windows) {
    "dumbpipe.exe"
} else {
    "dumbpipe"
};

/// Where the dumbpipe sidecar comes from.
pub(crate) enum Binary {
    /// The fixture's `--tunnel-sidecar PATH`.
    Fixed(PathBuf),
    /// Go's lookup: `POLYMUX_DUMBPIPE`, then PATH, then a verified download in the data.
    Find,
}

/// A tunnel published once dumbpipe prints its ticket.
#[derive(Clone)]
pub(crate) struct Endpoint {
    pub origin: String,
    pub ticket: String,
}

pub(crate) struct Tunnel {
    /// Fixture invitations reach the server only through the tunnel.
    pub only: bool,
    start: watch::Sender<bool>,
    endpoint: watch::Receiver<Option<Endpoint>>,
}

impl Tunnel {
    /// Prepares a tunnel to target. As in Go, the sidecar starts at once only when this
    /// server has a tunnel identity already, so existing pairings keep working; otherwise
    /// it waits for the first ticket request.
    pub(crate) fn open(
        data: &Path,
        binary: Binary,
        target: SocketAddr,
    ) -> io::Result<(Self, Sidecar)> {
        let only = matches!(binary, Binary::Fixed(_));
        let binary = match binary {
            Binary::Fixed(path) => {
                let path = crate::sys::canonicalize(&path)?;
                if !path.is_file() {
                    return Err(io::Error::other("tunnel sidecar is not a regular file"));
                }
                Binary::Fixed(path)
            }
            Binary::Find => Binary::Find,
        };
        let dir = data.join("tunnel");
        let (start, wake) = watch::channel(dir.join("secret").exists());
        let (published, endpoint) = watch::channel(None);
        Ok((
            Self {
                only,
                start,
                endpoint,
            },
            Sidecar {
                dir,
                binary,
                target,
                wake,
                published,
            },
        ))
    }

    /// Starts the sidecar if needed and waits briefly for its ticket.
    pub(crate) async fn ticket(&self) -> Option<Endpoint> {
        self.start
            .send_if_modified(|started| !std::mem::replace(started, true));
        let mut current = self.endpoint.clone();
        timeout(Duration::from_secs(15), current.wait_for(Option::is_some))
            .await
            .ok()?
            .ok()?
            .clone()
    }
}

pub(crate) struct Sidecar {
    dir: PathBuf,
    binary: Binary,
    target: SocketAddr,
    wake: watch::Receiver<bool>,
    published: watch::Sender<Option<Endpoint>>,
}

impl Sidecar {
    pub(crate) async fn run(mut self, mut stop: watch::Receiver<bool>) {
        tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => return,
            _ = self.wake.wait_for(|started| *started) => {}
        }
        let mut delay = Duration::from_secs(2);
        while !*stop.borrow() {
            let started = tokio::time::Instant::now();
            let result = self.once(&mut stop).await;
            self.published.send_replace(None);
            if *stop.borrow() {
                return;
            }
            let error = match result {
                Ok(()) => "the sidecar exited".to_owned(),
                Err(err) => err.to_string(),
            };
            eprintln!("level=WARN msg=\"tunnel unavailable\" error={error:?}");
            if started.elapsed() > Duration::from_secs(60) {
                delay = Duration::from_secs(2);
            }
            tokio::select! {
                _ = stop.changed() => return,
                _ = sleep(delay) => {}
            }
            delay = (delay * 2).min(Duration::from_secs(60));
        }
    }

    async fn once(&self, stop: &mut watch::Receiver<bool>) -> io::Result<()> {
        let binary = tokio::select! {
            _ = stop.changed() => return Ok(()),
            binary = self.binary() => binary?,
        };
        let secret = secret(&self.dir)?;
        let origin = origin(&secret)?;
        let mut command = Command::new(&binary);
        command
            .arg("listen-tcp")
            .arg("--host")
            .arg(self.target.to_string())
            .env_clear()
            .env("IROH_SECRET", secret.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Windows networking needs SystemRoot to load its libraries.
        #[cfg(windows)]
        for name in ["SystemRoot", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let mut child = command.spawn()?;
        let mut lines = BufReader::new(
            child
                .stderr
                .take()
                .ok_or_else(|| io::Error::other("missing sidecar output"))?,
        )
        .lines();
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => return child.kill().await,
                result = child.wait() => return result.map(|_| ()),
                line = lines.next_line() => {
                    let Some(line) = line? else { return child.kill().await };
                    // dumbpipe writes its private key to stderr too; never forward its output.
                    if let Some(ticket) = parse_ticket(&line) {
                        self.published.send_replace(Some(Endpoint {
                            origin: origin.clone(),
                            ticket: ticket.to_owned(),
                        }));
                        eprintln!("level=INFO msg=\"tunnel ready\"");
                    }
                }
            }
        }
    }

    async fn binary(&self) -> io::Result<PathBuf> {
        if let Binary::Fixed(path) = &self.binary {
            return Ok(path.clone());
        }
        if let Some(path) = std::env::var_os("POLYMUX_DUMBPIPE").filter(|path| !path.is_empty()) {
            return Ok(PathBuf::from(path));
        }
        if let Some(path) = crate::acp::registry::look("dumbpipe") {
            return Ok(path);
        }
        let path = self.dir.join(format!(
            "dumbpipe-{VERSION}{}",
            std::env::consts::EXE_SUFFIX
        ));
        if !path.exists() {
            download(&path).await?;
        }
        Ok(path)
    }
}

fn parse_ticket(line: &str) -> Option<&str> {
    line.split_whitespace().find(|word| {
        (41..=4096).contains(&word.len())
            && word.starts_with("endpoint")
            && word.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// The host name the app derives from a ticket: the first 8 bytes of the endpoint id.
fn origin(secret: &str) -> io::Result<String> {
    let mut seed = Zeroizing::new([0u8; 32]);
    for (index, byte) in seed.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&secret[index * 2..index * 2 + 2], 16)
            .map_err(|_| io::Error::other("invalid tunnel secret"))?;
    }
    let key = Ed25519KeyPair::from_seed_unchecked(seed.as_slice())
        .map_err(|_| io::Error::other("invalid tunnel secret"))?;
    let id: String = key.public_key().as_ref()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(format!("http://{id}.tunnel.invalid"))
}

async fn download(path: &Path) -> io::Result<()> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match (os, std::env::consts::ARCH) {
        // dumbpipe has no Windows ARM64 build; Windows 11 on ARM runs the x64 one.
        ("windows", "aarch64") => "x86_64",
        (_, arch) => arch,
    };
    let platform = format!("{os}-{arch}");
    let want = CHECKSUMS
        .iter()
        .find(|(name, _)| *name == platform)
        .map(|(_, sum)| *sum)
        .ok_or_else(|| io::Error::other(format!("no tunnel build for {platform}")))?;
    let kind = if os == "windows" { "zip" } else { "tar.gz" };
    let url = format!(
        "https://github.com/n0-computer/dumbpipe/releases/download/v{VERSION}/dumbpipe-v{VERSION}-{platform}.{kind}"
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(io::Error::other)?;
    let mut response = client.get(url).send().await.map_err(io::Error::other)?;
    if !response.status().is_success() {
        return Err(io::Error::other(format!(
            "tunnel download returned HTTP {}",
            response.status().as_u16()
        )));
    }
    let mut archive = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(io::Error::other)? {
        if (archive.len() + chunk.len()) as u64 > ARCHIVE_LIMIT {
            return Err(io::Error::other("tunnel download is too large"));
        }
        archive.extend_from_slice(&chunk);
    }
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || install(&archive, want, &path))
        .await
        .map_err(io::Error::other)?
}

/// Extracts the archive only when it matches the pinned checksum.
fn install(archive: &[u8], want: &str, path: &Path) -> io::Result<()> {
    let sum: String = Sha256::digest(archive)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if sum != want {
        return Err(io::Error::other("tunnel download failed its checksum"));
    }
    // Windows releases are zip files; the others are gzipped tar.
    if archive.starts_with(b"PK\x03\x04") {
        let mut zip = zip::ZipArchive::new(io::Cursor::new(archive)).map_err(io::Error::other)?;
        for index in 0..zip.len() {
            let entry = zip.by_index(index).map_err(io::Error::other)?;
            if entry.is_file()
                && entry
                    .enclosed_name()
                    .is_some_and(|name| name.file_name() == Some(PROGRAM.as_ref()))
            {
                return place(entry, path);
            }
        }
    } else {
        let mut entries = tar::Archive::new(flate2::read::GzDecoder::new(archive));
        for entry in entries.entries()? {
            let entry = entry?;
            if entry.header().entry_type() == tar::EntryType::Regular
                && entry.path()?.file_name() == Some(PROGRAM.as_ref())
            {
                return place(entry, path);
            }
        }
    }
    Err(io::Error::other("tunnel archive has no dumbpipe binary"))
}

/// Writes the program beside its final name, then renames it into place.
fn place(entry: impl Read, path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let mut partial = path.as_os_str().to_owned();
    partial.push(".partial");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(&partial)?;
    io::copy(&mut entry.take(ARCHIVE_LIMIT), &mut file)?;
    file.sync_all()?;
    drop(file);
    fs::rename(partial, path)
}

fn secret(dir: &Path) -> io::Result<Zeroizing<String>> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let info = fs::symlink_metadata(dir)?;
    if !info.is_dir() || crate::sys::mode(&info) & 0o077 != 0 {
        return Err(io::Error::other(
            "tunnel directory must be private and not a symlink",
        ));
    }
    let path = dir.join("secret");
    let open = crate::sys::open(
        OpenOptions::new().read(true),
        &path,
        crate::sys::O_NOFOLLOW | crate::sys::O_NONBLOCK,
    );
    let mut value = Zeroizing::new(String::new());
    match open {
        Ok(file) => {
            let info = file.metadata()?;
            if !info.is_file() || crate::sys::mode(&info) & 0o077 != 0 {
                return Err(io::Error::other(
                    "tunnel secret must be a private regular file",
                ));
            }
            file.take(66).read_to_string(&mut value)?;
            let valid = value.strip_suffix('\n').unwrap_or(value.as_str());
            if valid.len() != 64 || !valid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(io::Error::other(
                    "invalid tunnel secret; refusing to replace identity",
                ));
            }
            value.truncate(64);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut bytes = Zeroizing::new([0u8; 32]);
            SystemRandom::new()
                .fill(bytes.as_mut())
                .map_err(|_| io::Error::other("tunnel randomness unavailable"))?;
            *value = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            writeln!(file, "{}", value.as_str())?;
            file.sync_all()?;
        }
        Err(err) => return Err(err),
    }
    Ok(value)
}

#[cfg(test)]
mod install_tests {
    use super::*;

    fn digest(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn zipped(name: &str, body: &[u8]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file(name, options).unwrap();
        writer.write_all(body).unwrap();
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn a_zip_release_installs_only_when_it_matches_the_pin() {
        let dir = std::env::temp_dir().join(format!(
            "polymux-tunnel-zip-{}-{}",
            std::process::id(),
            polymux_store::new_id()
        ));
        let path = dir.join(format!(
            "tunnel/dumbpipe-0.40.0{}",
            std::env::consts::EXE_SUFFIX
        ));
        let bytes = zipped(PROGRAM, b"binary");
        assert!(install(&bytes, &"0".repeat(64), &path).is_err());
        assert!(!path.exists());
        install(&bytes, &digest(&bytes), &path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"binary");
        let other = zipped("README.md", b"notes");
        let missing = dir.join("tunnel/other");
        assert!(install(&other, &digest(&other), &missing).is_err());
        assert!(!missing.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const TICKET: &str = "endpointaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "polymux-tunnel-{name}-{}-{}",
            std::process::id(),
            polymux_store::new_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A stand-in dumbpipe that records each start and its pid, then prints a ticket.
    fn fake(dir: &Path) -> PathBuf {
        let path = dir.join("dumbpipe");
        let starts = dir.join("starts");
        fs::write(
            &path.with_extension("src"),
            format!(
                "#!/bin/sh\necho $$ >> '{}'\necho \"connect with: dumbpipe connect-tcp {TICKET}\" >&2\nexec /bin/sleep 60\n",
                starts.display()
            ),
        )
        .unwrap();
        // cp writes the program, so this process never holds it open for writing: a child
        // another test forks meanwhile would inherit that descriptor, and Linux refuses to
        // run a file open for writing (ETXTBSY).
        let copied = std::process::Command::new("/bin/cp")
            .arg(path.with_extension("src"))
            .arg(&path)
            .status();
        assert!(copied.is_ok_and(|status| status.success()), "cp path");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn starts(dir: &Path) -> Vec<i32> {
        fs::read_to_string(dir.join("starts"))
            .unwrap_or_default()
            .lines()
            .map(|pid| pid.parse().unwrap())
            .collect()
    }

    fn alive(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn target() -> SocketAddr {
        "127.0.0.1:9".parse().unwrap()
    }

    #[tokio::test]
    async fn without_an_identity_the_sidecar_waits_for_a_ticket_request() {
        let dir = scratch("lazy");
        let (tunnel, sidecar) = Tunnel::open(&dir, Binary::Fixed(fake(&dir)), target()).unwrap();
        let (stop, stopped) = watch::channel(false);
        let run = tokio::spawn(sidecar.run(stopped));
        sleep(Duration::from_millis(500)).await;
        assert!(starts(&dir).is_empty(), "started before any ticket request");
        assert!(!dir.join("tunnel/secret").exists());
        let endpoint = tunnel.ticket().await.expect("ticket after a request");
        assert_eq!(endpoint.ticket, TICKET);
        assert!(endpoint.origin.ends_with(".tunnel.invalid"));
        assert_eq!(starts(&dir).len(), 1);
        stop.send_replace(true);
        run.await.unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_existing_identity_starts_at_once_and_stops_with_the_server() {
        let dir = scratch("eager");
        secret(&dir.join("tunnel")).unwrap();
        let (_tunnel, sidecar) = Tunnel::open(&dir, Binary::Fixed(fake(&dir)), target()).unwrap();
        let (stop, stopped) = watch::channel(false);
        let run = tokio::spawn(sidecar.run(stopped));
        let mut waited = 0;
        while starts(&dir).is_empty() && waited < 50 {
            sleep(Duration::from_millis(100)).await;
            waited += 1;
        }
        let pid = *starts(&dir)
            .first()
            .expect("started without a ticket request");
        assert!(alive(pid));
        stop.send_replace(true);
        run.await.unwrap();
        sleep(Duration::from_millis(100)).await;
        assert!(!alive(pid), "sidecar outlived the server");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_identity_survives_a_restart() {
        let dir = scratch("identity").join("tunnel");
        let first = secret(&dir).unwrap();
        let written = fs::read(dir.join("secret")).unwrap();
        let second = secret(&dir).unwrap();
        assert_eq!(first, second);
        assert_eq!(fs::read(dir.join("secret")).unwrap(), written);
        assert_eq!(origin(&first).unwrap(), origin(&second).unwrap());
        assert_eq!(
            fs::metadata(dir.join("secret"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_damaged_identity_is_never_replaced() {
        let dir = scratch("damaged").join("tunnel");
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        fs::write(dir.join("secret"), "short\n").unwrap();
        fs::set_permissions(dir.join("secret"), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(secret(&dir).is_err());
        assert_eq!(fs::read_to_string(dir.join("secret")).unwrap(), "short\n");
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    fn archive(body: &[u8]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, "dumbpipe-v0.40.0/dumbpipe", body)
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn a_download_installs_only_when_it_matches_the_pin() {
        let dir = scratch("install");
        let path = dir.join("tunnel/dumbpipe-0.40.0");
        let bytes = archive(b"binary");
        let sum: String = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert!(install(&bytes, &"0".repeat(64), &path).is_err());
        assert!(!path.exists());
        install(&bytes, &sum, &path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"binary");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
