//! Fill and the passkey ceremony drive a real Chromium over its debugging port, the same
//! way Go's packages/vault does. Like Go's `integration`-tagged browser test it runs only
//! when asked: set POLYMUX_CHROME to a Chromium or Chrome binary. TestRustServeVaultTools
//! compares the protocol traffic with Go's.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use polymux_vault::{FileKeys, Item, Store};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const PAGE: &str = r#"<!doctype html><title>Sign in</title>
<form><input id="u" name="username" autocomplete="username"><input id="p" type="password"></form>
<script>
for (const id of ['u', 'p']) {
  document.getElementById(id).addEventListener('input', event =>
    fetch('/seen?' + id + '=' + encodeURIComponent(event.target.value)));
}
let busy = false, done = false;
setInterval(async () => {
  if (busy || done || (await (await fetch('/armed')).text()) !== '1') return;
  busy = true;
  try {
    await navigator.credentials.get({publicKey: {challenge: new Uint8Array(32), rpId: 'localhost', timeout: 5000}});
    done = true;
    fetch('/seen?assert=ok');
  } catch (error) {
    fetch('/seen?error=' + error.name);
  }
  busy = false;
}, 300);
</script>"#;

fn chromium() -> Option<PathBuf> {
    std::env::var_os("POLYMUX_CHROME")
        .map(PathBuf::from)
        .filter(|path| path.exists())
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[derive(Default)]
struct Seen {
    lines: Vec<String>,
    armed: bool,
}

/// A page server on 127.0.0.1 that records what the page reports.
fn serve(seen: Arc<Mutex<Seen>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let seen = seen.clone();
            std::thread::spawn(move || {
                let mut stream = stream;
                let mut buffer = [0u8; 4096];
                let Ok(read) = stream.read(&mut buffer) else {
                    return;
                };
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or("/").to_owned();
                let (kind, body) = if let Some(query) = path.strip_prefix("/seen?") {
                    seen.lock().unwrap().lines.push(query.to_owned());
                    ("text/plain", String::new())
                } else if path == "/armed" {
                    let armed = seen.lock().unwrap().armed;
                    ("text/plain", if armed { "1" } else { "0" }.to_owned())
                } else {
                    ("text/html", PAGE.to_owned())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    port
}

struct Browser {
    child: Child,
    profile: PathBuf,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

fn launch(binary: &Path, debugging: u16, page: &str) -> Browser {
    let profile = std::env::temp_dir().join(format!("polymux-vault-chrome-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&profile);
    let child = Command::new(binary)
        .args([
            "--headless=new",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-gpu",
            "--mute-audio",
            "--disable-background-networking",
            "--disable-sync",
            "--disable-extensions",
            "--use-mock-keychain",
            "--password-store=basic",
        ])
        .arg(format!("--remote-debugging-port={debugging}"))
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(page)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("launch Chromium");
    Browser { child, profile }
}

async fn wait_for_page(debugging: u16, origin: &str) {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        if let Ok(reply) = client
            .get(format!("http://127.0.0.1:{debugging}/json/list"))
            .send()
            .await
            && let Ok(text) = reply.text().await
            && text.contains(&format!("{origin}/"))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("Chromium never opened the page");
}

fn passkey_pem() -> String {
    let rng = ring::rand::SystemRandom::new();
    let der = ring::signature::EcdsaKeyPair::generate_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
        &rng,
    )
    .unwrap();
    let body = STANDARD.encode(der.as_ref());
    let lines: Vec<&str> = body
        .as_bytes()
        .chunks(64)
        .map(|chunk| std::str::from_utf8(chunk).unwrap())
        .collect();
    format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        lines.join("\n")
    )
}

fn login(origin: &str) -> Item {
    Item {
        id: "a".repeat(32),
        kind: "login".into(),
        title: "Local".into(),
        url: origin.into(),
        fields: Some(BTreeMap::from([
            ("username".into(), "ann".into()),
            ("password".into(), "hunter2".into()),
        ])),
        codes: Some(vec![]),
        revision: 0,
        origins: None,
    }
}

fn key(origin: &str) -> Item {
    Item {
        id: "c".repeat(32),
        kind: "passkey".into(),
        title: "Key".into(),
        url: origin.into(),
        fields: Some(BTreeMap::from([
            ("rpID".into(), "localhost".into()),
            ("credentialID".into(), "AQID".into()),
            ("userHandle".into(), "BAUG".into()),
            ("privateKey".into(), passkey_pem()),
            ("username".into(), "ann".into()),
            ("signCount".into(), "0".into()),
        ])),
        codes: Some(vec![]),
        revision: 0,
        origins: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_browser_is_filled_and_uses_a_passkey() {
    let Some(binary) = chromium() else {
        eprintln!("skipped: set POLYMUX_CHROME to a Chromium binary");
        return;
    };
    let seen = Arc::new(Mutex::new(Seen::default()));
    let port = serve(seen.clone());
    let origin = format!("http://localhost:{port}");
    let debugging = free_port();
    let _browser = launch(&binary, debugging, &format!("{origin}/"));
    wait_for_page(debugging, &origin).await;

    let dir = std::env::temp_dir().join(format!("polymux-vault-browser-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut store = Store::new(
        dir.join("vault"),
        Box::new(FileKeys {
            dir: dir.join("keys"),
            protection: "owner-only file",
        }),
    );
    store.save(login(&origin)).unwrap();
    let passkey = store.save(key(&origin)).unwrap();
    store
        .set_browser(&format!("http://127.0.0.1:{debugging}"))
        .unwrap();

    let plan = store.fill_plan(&"a".repeat(32), vec![]).unwrap();
    let store = Mutex::new(store);
    let filled = polymux_vault::fill(&plan, "", |origin, fields| {
        store
            .lock()
            .unwrap()
            .values(&plan.id, origin, fields)
            .map_err(|_| polymux_vault::Error::Invalid)
    })
    .await
    .unwrap();
    assert_eq!(filled, 2);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let lines = seen.lock().unwrap().lines.join("&");
    assert!(lines.contains("p=hunter2"), "{lines}");
    assert!(lines.contains("u=ann"), "{lines}");

    let plan = store.lock().unwrap().passkey_plan(&passkey.id).unwrap();
    let (_hold, cancel) = tokio::sync::watch::channel(false);
    let ready = Arc::new(Mutex::new(false));
    let armed = seen.clone();
    let started = ready.clone();
    let ceremony = polymux_vault::passkey(
        plan,
        "",
        move || {
            *started.lock().unwrap() = true;
            armed.lock().unwrap().armed = true;
        },
        cancel,
        |item, count| store.lock().unwrap().save_counter(item, count),
    );
    tokio::time::timeout(Duration::from_secs(30), ceremony)
        .await
        .expect("the page never used the passkey")
        .unwrap();
    assert!(*ready.lock().unwrap());
    let lines = seen.lock().unwrap().lines.join("&");
    assert!(lines.contains("assert=ok"), "{lines}");
    let saved = store.lock().unwrap().get(&passkey.id).unwrap();
    assert_eq!(saved.field("signCount"), "1");
    let _ = std::fs::remove_dir_all(&dir);
}
