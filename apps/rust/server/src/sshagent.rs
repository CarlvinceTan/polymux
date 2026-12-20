//! Go's `internal/sshagent`: a bot's saved SSH keys served to its commands over
//! a private unix socket. A command can sign with a key but never read it, so
//! keys stay black boxes.
//!
//! The wire protocol is `draft-miller-ssh-agent`: a four-byte big-endian length,
//! a one-byte message number, then the payload.

use base64::Engine as _;
use std::{
    collections::HashMap,
    fs,
    io::{self, Write as _},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{Arc, Mutex},
};
mod material;

use material::Material;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};

/// A key a bot saved: its private key and the name it is offered under.
#[derive(Clone)]
pub(crate) struct AgentKey {
    material: Material,
    comment: String,
}

impl AgentKey {
    /// The public key as SSH writes it: the algorithm, then the key bytes.
    fn blob(&self) -> Vec<u8> {
        self.material.blob()
    }

    /// Go names an offered key after the saved secret, not its own file comment.
    pub(crate) fn named(mut self, comment: &str) -> Self {
        self.comment = comment.to_owned();
        self
    }
}

/// The keys saved for owner. It runs per connection, so a newly saved key works
/// on the next command.
pub(crate) type Keys = Arc<dyn Fn(&str) -> Vec<AgentKey> + Send + Sync>;

const FAILURE: u8 = 5;
const REQUEST_IDENTITIES: u8 = 11;
const IDENTITIES_ANSWER: u8 = 12;
const SIGN_REQUEST: u8 = 13;
const SIGN_RESPONSE: u8 = 14;
/// Changes that belong to the host's own agent: add (plain and constrained),
/// remove, remove all, lock and unlock. Extensions are not forwarded; Go's agent
/// answers them with failure too.
const MUTATING: [u8; 6] = [17, 18, 19, 22, 23, 25];
/// One message can carry a few keys; anything larger is not a real request.
const LIMIT: usize = 256 * 1024;

pub(crate) struct Agent {
    dir: PathBuf,
    keys: Keys,
    /// The host agent a command would otherwise reach, kept alongside the bot's keys.
    parent: Option<String>,
    live: Mutex<Live>,
}

#[derive(Default)]
struct Live {
    sockets: HashMap<String, PathBuf>,
    next: usize,
    closed: bool,
}

impl Agent {
    /// Prepares a private directory for agent sockets.
    pub(crate) fn start(keys: Keys) -> io::Result<Self> {
        let parent = std::env::var("SSH_AUTH_SOCK")
            .ok()
            .filter(|path| !path.is_empty());
        Ok(Self {
            // A unix socket path is short, so sockets live in a temporary
            // directory rather than under the server's data directory.
            dir: temp_dir()?,
            keys,
            parent,
            live: Mutex::new(Live::default()),
        })
    }

    /// The environment that reaches a bot's keys. A bot with no keys keeps the
    /// environment it would otherwise have, so nothing is taken away.
    pub(crate) fn env(&self, owner: &str) -> Option<HashMap<String, String>> {
        if (self.keys)(owner).is_empty() {
            return None;
        }
        let path = self.listen(owner).ok()?;
        Some(HashMap::from([("SSH_AUTH_SOCK".to_owned(), path)]))
    }

    fn listen(&self, owner: &str) -> Result<String, ()> {
        if !valid_owner(owner) {
            return Err(());
        }
        let mut live = self.live.lock().unwrap();
        if live.closed {
            return Err(());
        }
        if let Some(path) = live.sockets.get(owner) {
            return Ok(path.to_string_lossy().into_owned());
        }
        let path = self.dir.join(format!("{}.sock", live.next));
        live.next += 1;
        let listener = std::os::unix::net::UnixListener::bind(&path).map_err(|_| ())?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|_| ())?;
        listener.set_nonblocking(true).map_err(|_| ())?;
        let listener = UnixListener::from_std(listener).map_err(|_| ())?;
        live.sockets.insert(owner.to_owned(), path.clone());
        drop(live);
        let agent = Serve {
            keys: Arc::clone(&self.keys),
            parent: self.parent.clone(),
            owner: owner.to_owned(),
            own: path.clone(),
        };
        tokio::spawn(async move { agent.run(listener).await });
        Ok(path.to_string_lossy().into_owned())
    }

    /// Removes every socket it made.
    pub(crate) fn close(&self) -> io::Result<()> {
        {
            let mut live = self.live.lock().unwrap();
            live.closed = true;
            live.sockets.clear();
        }
        let _ = fs::remove_dir_all(&self.dir);
        Ok(())
    }
}

/// Removes the sockets when the server drops the agent.
impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// One owner's socket and the keys it serves.
struct Serve {
    keys: Keys,
    parent: Option<String>,
    owner: String,
    own: PathBuf,
}

impl Serve {
    async fn run(self, listener: UnixListener) {
        while let Ok((stream, _)) = listener.accept().await {
            let keys = (self.keys)(&self.owner);
            let parent = self
                .parent
                .clone()
                .filter(|path| PathBuf::from(path) != self.own);
            tokio::spawn(async move {
                let _ = converse(stream, keys, parent).await;
            });
        }
    }
}

/// Answers one connection until it closes.
async fn converse(
    mut stream: UnixStream,
    keys: Vec<AgentKey>,
    parent: Option<String>,
) -> io::Result<()> {
    loop {
        let Some((kind, payload)) = read_message(&mut stream).await else {
            return Ok(());
        };
        let reply = match kind {
            REQUEST_IDENTITIES => Some((IDENTITIES_ANSWER, identities(&keys, parent.as_deref()))),
            SIGN_REQUEST => Some(sign(&keys, parent.as_deref(), &payload)),
            kind if MUTATING.contains(&kind) => match parent.as_deref() {
                Some(parent) => forward(parent, kind, &payload),
                None => None,
            },
            _ => None,
        };
        match reply {
            Some((kind, payload)) => write_message(&mut stream, kind, &payload).await?,
            None => write_message(&mut stream, FAILURE, &[]).await?,
        }
    }
}

/// The bot's own keys first, then any the host agent already had.
fn identities(keys: &[AgentKey], parent: Option<&str>) -> Vec<u8> {
    let mut entries: Vec<Vec<u8>> = keys
        .iter()
        .map(|key| {
            let mut entry = Vec::new();
            put_string(&mut entry, &key.blob());
            put_string(&mut entry, key.comment.as_bytes());
            entry
        })
        .collect();
    if let Some(parent) = parent
        && let Some((IDENTITIES_ANSWER, answer)) = forward(parent, REQUEST_IDENTITIES, &[])
    {
        let mut cursor = Cursor::new(&answer);
        if let Some(count) = cursor.u32() {
            for _ in 0..count {
                // Each entry is a key blob followed by its comment.
                let start = cursor.at;
                let (Some(_), Some(_)) = (cursor.string(), cursor.string()) else {
                    break;
                };
                entries.push(answer[start..cursor.at].to_vec());
            }
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for entry in entries {
        out.extend_from_slice(&entry);
    }
    out
}

/// Signs with the bot's own key, or asks the host agent for one it does not hold.
fn sign(keys: &[AgentKey], parent: Option<&str>, request: &[u8]) -> (u8, Vec<u8>) {
    let mut cursor = Cursor::new(request);
    let (Some(blob), Some(data), Some(flags)) = (cursor.string(), cursor.string(), cursor.u32())
    else {
        return (FAILURE, Vec::new());
    };
    // As in Go, a key that cannot give the signature asked for falls through to the host agent.
    if let Some(signed) = keys
        .iter()
        .find(|key| key.blob() == blob)
        .and_then(|key| key.material.sign(data, flags))
    {
        let mut reply = Vec::new();
        put_string(&mut reply, &signed);
        return (SIGN_RESPONSE, reply);
    }
    match parent.and_then(|parent| forward(parent, SIGN_REQUEST, request)) {
        Some(reply) => reply,
        None => (FAILURE, Vec::new()),
    }
}

/// Asks the host agent, returning nothing when it is unreachable.
fn forward(parent: &str, kind: u8, payload: &[u8]) -> Option<(u8, Vec<u8>)> {
    use std::io::Read as _;
    let socket = std::os::unix::net::UnixStream::connect(parent).ok()?;
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok()?;
    socket
        .set_write_timeout(Some(std::time::Duration::from_secs(5)))
        .ok()?;
    let mut socket = socket;
    let mut message = Vec::new();
    message.extend_from_slice(&((payload.len() + 1) as u32).to_be_bytes());
    message.push(kind);
    message.extend_from_slice(payload);
    socket.write_all(&message).ok()?;
    let mut length = [0u8; 4];
    socket.read_exact(&mut length).ok()?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > LIMIT {
        return None;
    }
    let mut reply = vec![0u8; length];
    socket.read_exact(&mut reply).ok()?;
    Some((reply[0], reply[1..].to_vec()))
}

async fn read_message(stream: &mut UnixStream) -> Option<(u8, Vec<u8>)> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length).await.ok()?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > LIMIT {
        return None;
    }
    let mut message = vec![0u8; length];
    stream.read_exact(&mut message).await.ok()?;
    Some((message[0], message[1..].to_vec()))
}

async fn write_message(stream: &mut UnixStream, kind: u8, payload: &[u8]) -> io::Result<()> {
    let mut message = Vec::with_capacity(payload.len() + 5);
    message.extend_from_slice(&((payload.len() + 1) as u32).to_be_bytes());
    message.push(kind);
    message.extend_from_slice(payload);
    stream.write_all(&message).await
}

fn put_string(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value);
}

/// Reads SSH's length-prefixed fields.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn u32(&mut self) -> Option<u32> {
        let end = self.at.checked_add(4)?;
        let value = u32::from_be_bytes(self.bytes.get(self.at..end)?.try_into().ok()?);
        self.at = end;
        Some(value)
    }

    fn string(&mut self) -> Option<&'a [u8]> {
        let length = self.u32()? as usize;
        let end = self.at.checked_add(length)?;
        let value = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(value)
    }
}

/// Parses an unencrypted OpenSSH or PEM private key (Ed25519, RSA or ECDSA).
/// Encrypted and other keys are skipped, as Go's agent skips them.
pub(crate) fn parse_private_key(text: &str) -> Option<AgentKey> {
    let (material, comment) = material::parse(text)?;
    Some(AgentKey { material, comment })
}

/// Go's owner-name rule: no path characters can reach the socket path.
fn valid_owner(owner: &str) -> bool {
    (1..=64).contains(&owner.len())
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// A private directory for the sockets, short enough for a unix socket path.
fn temp_dir() -> io::Result<PathBuf> {
    let mut raw = [0u8; 8];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut raw)
        .map_err(|_| io::Error::other("socket randomness unavailable"))?;
    let name = format!("polymux-ssh-{}", hex(&raw));
    let mut base = std::env::temp_dir();
    if base.to_string_lossy().len() > 60 {
        base = PathBuf::from("/tmp");
    }
    let dir = base.join(name);
    fs::create_dir(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

fn hex(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for byte in raw {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
    use std::sync::Arc;

    /// A fresh Ed25519 key, as if the bot had saved one.
    fn key(comment: &str) -> AgentKey {
        let mut seed = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut seed).unwrap();
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        AgentKey {
            material: Material::Ed25519 {
                seed,
                public: pair.public_key().as_ref().try_into().unwrap(),
            },
            comment: comment.to_owned(),
        }
    }

    fn agent(keys: Vec<AgentKey>) -> Agent {
        // A host agent must never leak into these tests.
        // SAFETY: tests in this module do not read the environment concurrently.
        unsafe { std::env::remove_var("SSH_AUTH_SOCK") };
        let keys = Arc::new(move |_: &str| keys.clone());
        Agent::start(keys).expect("agent")
    }

    async fn connect(agent: &Agent, owner: &str) -> (UnixStream, PathBuf) {
        let path = agent.env(owner).expect("socket")["SSH_AUTH_SOCK"].clone();
        let stream = UnixStream::connect(&path).await.expect("connect");
        (stream, PathBuf::from(path))
    }

    async fn ask(stream: &mut UnixStream, kind: u8, payload: &[u8]) -> Option<(u8, Vec<u8>)> {
        write_message(stream, kind, payload).await.ok()?;
        read_message(stream).await
    }

    #[tokio::test]
    async fn signs_without_revealing_the_key() {
        let saved = key("deploy");
        let agent = agent(vec![saved.clone()]);
        let (mut stream, path) = connect(&agent, "assistant").await;
        let (kind, payload) = ask(&mut stream, REQUEST_IDENTITIES, &[])
            .await
            .expect("identities");
        assert_eq!(kind, IDENTITIES_ANSWER);
        let mut cursor = Cursor::new(&payload);
        assert_eq!(cursor.u32(), Some(1));
        assert_eq!(cursor.string(), Some(saved.blob().as_slice()));
        assert_eq!(cursor.string(), Some(b"deploy".as_slice()));

        let data = b"polymux signs without showing the key";
        let mut request = Vec::new();
        put_string(&mut request, &saved.blob());
        put_string(&mut request, data);
        put_string(&mut request, &[]);
        let (kind, payload) = ask(&mut stream, SIGN_REQUEST, &request)
            .await
            .expect("signature");
        assert_eq!(kind, SIGN_RESPONSE);
        let mut cursor = Cursor::new(&payload);
        let signed = cursor.string().expect("signature blob");
        let mut cursor = Cursor::new(signed);
        assert_eq!(cursor.string(), Some(b"ssh-ed25519".as_slice()));
        let signature = cursor.string().expect("signature");
        UnparsedPublicKey::new(&ED25519, ed_public(&saved))
            .verify(data, signature)
            .expect("the signature verifies");

        let mode = fs::metadata(&path).expect("socket").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the socket is not private");
    }

    #[tokio::test]
    async fn a_bot_without_keys_keeps_its_environment() {
        let saved = key("one");
        let keys: Keys = Arc::new(move |owner: &str| {
            if owner == "assistant" {
                vec![saved.clone()]
            } else {
                Vec::new()
            }
        });
        // SAFETY: see `agent`.
        unsafe { std::env::remove_var("SSH_AUTH_SOCK") };
        let agent = Agent::start(keys).expect("agent");
        assert!(
            agent.env("other").is_none(),
            "a bot without keys was given an agent"
        );
        assert!(agent.env("assistant").is_some());
    }

    #[tokio::test]
    async fn each_connection_reads_its_keys() {
        let saved = Arc::new(Mutex::new(vec![key("first")]));
        let second = key("second");
        let keys: Keys = {
            let saved = Arc::clone(&saved);
            Arc::new(move |_: &str| saved.lock().unwrap().clone())
        };
        // SAFETY: see `agent`.
        unsafe { std::env::remove_var("SSH_AUTH_SOCK") };
        let agent = Agent::start(keys).expect("agent");
        let (mut stream, _) = connect(&agent, "assistant").await;
        let (_, payload) = ask(&mut stream, REQUEST_IDENTITIES, &[])
            .await
            .expect("identities");
        assert_eq!(Cursor::new(&payload).u32(), Some(1));
        drop(stream);
        // A newly saved key works on the next command, without a new socket.
        saved.lock().unwrap().push(second);
        let (mut stream, _) = connect(&agent, "assistant").await;
        let (_, payload) = ask(&mut stream, REQUEST_IDENTITIES, &[])
            .await
            .expect("identities");
        assert_eq!(Cursor::new(&payload).u32(), Some(2));
    }

    #[tokio::test]
    async fn changing_keys_fails_without_a_host_agent() {
        let agent = agent(vec![key("one")]);
        let (mut stream, _) = connect(&agent, "assistant").await;
        // SSH_AGENTC_ADD_IDENTITY, REMOVE_IDENTITY and LOCK all belong to the host agent.
        for kind in [17u8, 18, 19, 22, 23] {
            let (answer, _) = ask(&mut stream, kind, &[]).await.expect("answer");
            assert_eq!(answer, FAILURE, "opcode {kind} was not refused");
        }
        let (answer, _) = ask(&mut stream, 99, &[]).await.expect("answer");
        assert_eq!(answer, FAILURE);
    }

    #[tokio::test]
    async fn close_removes_the_sockets() {
        let agent = agent(vec![key("one")]);
        let path = agent.env("assistant").expect("socket")["SSH_AUTH_SOCK"].clone();
        assert!(PathBuf::from(&path).exists());
        agent.close().expect("close");
        assert!(!PathBuf::from(&path).exists());
        assert!(
            agent.env("assistant").is_none(),
            "a closed agent still listens"
        );
    }

    fn ed_public(key: &AgentKey) -> [u8; 32] {
        let Material::Ed25519 { public, .. } = &key.material else {
            panic!("not an Ed25519 key")
        };
        *public
    }

    /// Keys written by ssh-keygen and OpenSSL, with the public key ssh-keygen derived.
    fn fixture(name: &str) -> (String, Option<Vec<u8>>) {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/sshagent/fixtures/");
        let private = fs::read_to_string(format!("{dir}{name}")).expect("fixture");
        let public = fs::read_to_string(format!("{dir}{name}.pub"))
            .ok()
            .map(|text| {
                let body = text.split_whitespace().nth(1).expect("public key");
                base64::engine::general_purpose::STANDARD
                    .decode(body)
                    .expect("base64")
            });
        (private, public)
    }

    /// The two mpints of an ECDSA signature, as fixed-width big-endian halves.
    fn halves(signature: &[u8], width: usize) -> Vec<u8> {
        let mut cursor = Cursor::new(signature);
        let mut out = Vec::new();
        for _ in 0..2 {
            let value = cursor.string().expect("mpint");
            let value = &value[value.iter().position(|b| *b != 0).unwrap_or(value.len())..];
            out.extend(std::iter::repeat_n(0, width - value.len()));
            out.extend_from_slice(value);
        }
        out
    }

    fn verify(material: &Material, data: &[u8], flags: u32) {
        let public = material.blob();
        let mut cursor = Cursor::new(&public);
        cursor.string().expect("algorithm");
        let signed = material.sign(data, flags).expect("signature");
        let mut cursor = Cursor::new(&signed);
        let algorithm = cursor.string().expect("algorithm").to_vec();
        let signature = cursor.string().expect("signature").to_vec();
        let mut key = Cursor::new(&public);
        key.string().unwrap();
        match material {
            Material::Ed25519 { public, .. } => {
                assert_eq!(algorithm, b"ssh-ed25519");
                UnparsedPublicKey::new(&ED25519, public)
                    .verify(data, &signature)
                    .expect("ed25519 verifies");
            }
            Material::Rsa(_) => {
                use rsa::{BoxedUint, Pkcs1v15Sign, PublicKey};
                use sha2::Digest as _;
                let e = BoxedUint::from_be_slice_vartime(key.string().unwrap());
                let n = BoxedUint::from_be_slice_vartime(key.string().unwrap());
                let public = PublicKey::new(n, e).unwrap();
                match flags {
                    0 => {
                        assert_eq!(algorithm, b"ssh-rsa");
                        public.verify(
                            Pkcs1v15Sign::new::<sha1::Sha1>(),
                            &sha1::Sha1::digest(data),
                            &signature,
                        )
                    }
                    2 => {
                        assert_eq!(algorithm, b"rsa-sha2-256");
                        public.verify(
                            Pkcs1v15Sign::new::<sha2::Sha256>(),
                            &sha2::Sha256::digest(data),
                            &signature,
                        )
                    }
                    _ => {
                        assert_eq!(algorithm, b"rsa-sha2-512");
                        public.verify(
                            Pkcs1v15Sign::new::<sha2::Sha512>(),
                            &sha2::Sha512::digest(data),
                            &signature,
                        )
                    }
                }
                .expect("rsa verifies");
            }
            Material::P256(_) => {
                use p256::ecdsa::signature::Verifier as _;
                key.string().unwrap();
                let point = key.string().unwrap();
                let verifier = p256::ecdsa::VerifyingKey::from_sec1_bytes(point).unwrap();
                let signature =
                    p256::ecdsa::Signature::from_slice(&halves(&signature, 32)).unwrap();
                verifier.verify(data, &signature).expect("p256 verifies");
            }
            Material::P384(_) => {
                use p384::ecdsa::signature::Verifier as _;
                key.string().unwrap();
                let point = key.string().unwrap();
                let verifier = p384::ecdsa::VerifyingKey::from_sec1_bytes(point).unwrap();
                let signature =
                    p384::ecdsa::Signature::from_slice(&halves(&signature, 48)).unwrap();
                verifier.verify(data, &signature).expect("p384 verifies");
            }
            Material::P521(_) => {
                use p521::ecdsa::signature::Verifier as _;
                key.string().unwrap();
                let point = key.string().unwrap();
                let verifier = p521::ecdsa::VerifyingKey::from_sec1_bytes(point).unwrap();
                let signature =
                    p521::ecdsa::Signature::from_slice(&halves(&signature, 66)).unwrap();
                verifier.verify(data, &signature).expect("p521 verifies");
            }
        }
    }

    #[test]
    fn parses_and_signs_every_supported_key() {
        let names = [
            "ed-openssh",
            "ed-pkcs8",
            "rsa-openssh",
            "rsa-pkcs1",
            "rsa-pkcs8",
            "p256-openssh",
            "p256-sec1",
            "p256-pkcs8",
            "p384-openssh",
            "p384-sec1",
            "p384-pkcs8",
            "p521-openssh",
            "p521-sec1",
            "p521-pkcs8",
        ];
        for name in names {
            let (private, public) = fixture(name);
            let key = parse_private_key(&private).unwrap_or_else(|| panic!("{name} did not parse"));
            if let Some(public) = public {
                assert_eq!(key.blob(), public, "{name} public key");
            }
            let flags: &[u32] = if name.starts_with("rsa") {
                &[0, 2, 4]
            } else {
                &[0]
            };
            for flag in flags {
                verify(&key.material, b"data to sign", *flag);
            }
            // Only RSA has a choice of signature algorithm; other keys refuse a flag.
            if !name.starts_with("rsa") {
                assert!(
                    key.material.sign(b"x", 2).is_none(),
                    "{name} accepted flags"
                );
            } else {
                assert!(
                    key.material.sign(b"x", 6).is_none(),
                    "{name} accepted both flags"
                );
            }
        }
    }

    #[test]
    fn openssh_comment_names_the_key() {
        let (private, _) = fixture("p256-openssh");
        assert_eq!(parse_private_key(&private).unwrap().comment, "p256-openssh");
    }

    #[test]
    fn skips_locked_and_malformed_keys() {
        // Go's parser refuses DSA keys too (TestRustKeyFixtures), so the agent never offers them.
        for name in [
            "ed-locked",
            "rsa-locked",
            "dsa-pem",
            "dsa-pkcs8",
            "dsa-openssh",
        ] {
            assert!(parse_private_key(&fixture(name).0).is_none(), "{name}");
        }
        for text in [
            "",
            "not a key",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n",
        ] {
            assert!(parse_private_key(text).is_none());
        }
    }
}
