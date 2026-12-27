//! Microbenches for the proxy bound check and the warm-path secret lookup.
//!
//! The gate dispatch, decision cache, gate round trip and event enqueue benches
//! live in `hotpath.rs` on `exp/hooks`; they join this suite when it integrates.

use polymux_store::{Credential, CredentialStore, Store};
use polymux_vault::{FileKeys, Item, Store as VaultStore};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

fn main() {
    divan::main();
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "polymux-bench-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create bench dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seed_vault(dir: &Path, count: usize) -> VaultStore {
    let keys = FileKeys {
        dir: dir.join("vault-keys"),
        protection: "owner-only file",
    };
    let mut vault = VaultStore::new(dir.join("vault"), Box::new(keys));
    let items: Vec<Item> = (0..count)
        .map(|i| {
            let mut fields = BTreeMap::new();
            fields.insert("username".to_owned(), format!("user{i}@example.com"));
            fields.insert("password".to_owned(), format!("secret-pass-{i}"));
            Item {
                id: format!("item-{i}"),
                kind: "login".to_owned(),
                title: format!("Service {i}"),
                url: format!("https://service-{i}.example.com/login"),
                fields: Some(fields),
                codes: Some(Vec::new()),
                revision: 0,
                origins: Some(Vec::new()),
            }
        })
        .collect();
    vault.import(items, || Ok(())).expect("seed vault");
    vault.list().expect("warm vault list");
    vault
}

/// Seeds on another thread: macOS runs a thread slower for a while after it waits on F_FULLFSYNC, which the
/// measured lookups on this thread would otherwise pick up.
fn seed_credentials(dir: &Path, count: usize) -> (Store, CredentialStore) {
    std::thread::scope(|scope| {
        scope
            .spawn(|| seed_here(dir, count))
            .join()
            .expect("seed credentials")
    })
}

/// Runs a lookup untimed for 200 ms, so the CPU is back at speed after the seeding's flushes when divan measures.
fn warm_up<T>(mut lookup: impl FnMut() -> T) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(200) {
        divan::black_box(lookup());
    }
}

fn seed_here(dir: &Path, count: usize) -> (Store, CredentialStore) {
    let store = Store::open(&dir.join("polymux.db")).expect("open store");
    let mut secrets =
        CredentialStore::open(&store, &dir.join("credentials")).expect("open credentials");
    for i in 0..count {
        secrets
            .save(
                &store,
                "bot00",
                Credential {
                    name: format!("api_{i}"),
                    kind: "api".to_owned(),
                    origin: format!("https://api-{i}.example.com"),
                    header: "Authorization".to_owned(),
                    scheme: "Bearer".to_owned(),
                    value: format!("tok-secret-{i:04}"),
                    ..Default::default()
                },
            )
            .expect("save durable credential");
    }
    secrets
        .save(
            &store,
            "bot00",
            Credential {
                name: "session_token".to_owned(),
                kind: "api".to_owned(),
                origin: "https://session.example.com".to_owned(),
                header: "Authorization".to_owned(),
                scheme: "Bearer".to_owned(),
                ephemeral: true,
                value: "ephemeral-secret-token".to_owned(),
                ..Default::default()
            },
        )
        .expect("save ephemeral credential");
    (store, secrets)
}

/// Mirrors the proxy origin bound check wired in `serve::start_proxy`.
fn proxy_bound(
    state: &Mutex<Store>,
    secrets: &Mutex<CredentialStore>,
    vault: &Mutex<VaultStore>,
    owner: &str,
    origin: &str,
) -> bool {
    let listed = {
        let store = state.lock().unwrap();
        secrets.lock().unwrap().list(&store, owner)
    };
    if listed.iter().any(|credential| credential.allows(origin)) {
        return true;
    }
    vault
        .lock()
        .unwrap()
        .list()
        .is_ok_and(|items| items.iter().any(|item| item.origin == origin))
}

#[divan::bench]
fn proxy_bound_check_credential(bencher: divan::Bencher) {
    let dir = Scratch::new("proxy-cred");
    let (store, secrets) = seed_credentials(dir.path(), 5);
    let vault = seed_vault(dir.path(), 10);
    let state = Mutex::new(store);
    let secrets = Mutex::new(secrets);
    let vault = Mutex::new(vault);
    bencher.bench_local(|| {
        assert!(proxy_bound(
            &state,
            &secrets,
            &vault,
            "bot00",
            divan::black_box("https://api-0.example.com"),
        ));
    });
}

#[divan::bench]
fn proxy_bound_check_vault(bencher: divan::Bencher) {
    let dir = Scratch::new("proxy-vault");
    let (store, secrets) = seed_credentials(dir.path(), 5);
    let vault = seed_vault(dir.path(), 10);
    let state = Mutex::new(store);
    let secrets = Mutex::new(secrets);
    let vault = Mutex::new(vault);
    bencher.bench_local(|| {
        assert!(proxy_bound(
            &state,
            &secrets,
            &vault,
            "bot00",
            divan::black_box("https://service-0.example.com"),
        ));
    });
}

#[divan::bench]
fn proxy_bound_check_miss(bencher: divan::Bencher) {
    let dir = Scratch::new("proxy-miss");
    let (store, secrets) = seed_credentials(dir.path(), 5);
    let vault = seed_vault(dir.path(), 10);
    let state = Mutex::new(store);
    let secrets = Mutex::new(secrets);
    let vault = Mutex::new(vault);
    bencher.bench_local(|| {
        assert!(!proxy_bound(
            &state,
            &secrets,
            &vault,
            "bot00",
            divan::black_box("https://unbound.example.com"),
        ));
    });
}

#[divan::bench]
fn secret_warm_lookup_durable(bencher: divan::Bencher) {
    let dir = Scratch::new("secret-durable");
    let (store, mut secrets) = seed_credentials(dir.path(), 5);
    warm_up(|| {
        secrets
            .get(&store, "bot00", "api_0")
            .expect("get durable secret")
    });
    bencher.bench_local(|| {
        secrets
            .get(&store, "bot00", divan::black_box("api_0"))
            .expect("get durable secret")
    });
}

#[divan::bench]
fn secret_warm_lookup_ephemeral(bencher: divan::Bencher) {
    let dir = Scratch::new("secret-ephemeral");
    let (store, mut secrets) = seed_credentials(dir.path(), 5);
    warm_up(|| {
        secrets
            .get(&store, "bot00", "session_token")
            .expect("get ephemeral secret")
    });
    bencher.bench_local(|| {
        secrets
            .get(&store, "bot00", divan::black_box("session_token"))
            .expect("get ephemeral secret")
    });
}
