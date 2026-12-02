use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{Ed25519KeyPair, KeyPair},
};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Read, Write},
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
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

pub(crate) struct Tunnel {
    pub origin: String,
    ticket: watch::Receiver<Option<String>>,
}

impl Tunnel {
    pub(crate) fn open(
        data: &Path,
        binary: PathBuf,
        target: SocketAddr,
    ) -> io::Result<(Self, Sidecar)> {
        let binary = binary.canonicalize()?;
        if !binary.is_file() {
            return Err(io::Error::other("tunnel sidecar is not a regular file"));
        }
        let secret = secret(data)?;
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
        let (published, ticket) = watch::channel(None);
        Ok((
            Self {
                origin: format!("http://{id}.tunnel.invalid"),
                ticket,
            },
            Sidecar {
                binary,
                target,
                secret,
                published,
            },
        ))
    }

    pub(crate) async fn ticket(&self) -> Option<String> {
        let mut current = self.ticket.clone();
        timeout(Duration::from_secs(15), current.wait_for(Option::is_some))
            .await
            .ok()?
            .ok()?
            .clone()
    }
}

pub(crate) struct Sidecar {
    binary: PathBuf,
    target: SocketAddr,
    secret: Zeroizing<String>,
    published: watch::Sender<Option<String>>,
}

impl Sidecar {
    pub(crate) async fn run(self, mut stop: watch::Receiver<bool>) {
        let mut delay = Duration::from_secs(2);
        while !*stop.borrow() {
            let started = tokio::time::Instant::now();
            let _ = self.once(&mut stop).await;
            self.published.send_replace(None);
            if *stop.borrow() {
                return;
            }
            eprintln!("level=WARN msg=\"tunnel sidecar exited; retrying\"");
            if started.elapsed() >= Duration::from_secs(60) {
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
        let mut child = Command::new(&self.binary)
            .arg("listen-tcp")
            .arg("--host")
            .arg(self.target.to_string())
            .env_clear()
            .env("IROH_SECRET", self.secret.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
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
                    if let Some(ticket) = line.split_whitespace().find(|word| {
                        (41..=4096).contains(&word.len())
                            && word.starts_with("endpoint")
                            && word.bytes().all(|byte| byte.is_ascii_alphanumeric())
                    }) {
                        self.published.send_replace(Some(ticket.to_owned()));
                    }
                }
            }
        }
    }
}

fn secret(data: &Path) -> io::Result<Zeroizing<String>> {
    let dir = data.join("tunnel");
    match DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let info = fs::symlink_metadata(&dir)?;
    if !info.is_dir() || info.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "tunnel directory must be private and not a symlink",
        ));
    }
    let path = dir.join("secret");
    let open = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path);
    let mut value = Zeroizing::new(String::new());
    match open {
        Ok(file) => {
            let info = file.metadata()?;
            if !info.is_file() || info.permissions().mode() & 0o077 != 0 {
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
