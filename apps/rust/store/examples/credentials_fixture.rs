use polymux_store::{Credential, CredentialError, CredentialStore, Store};
use std::{env, path::Path};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let file = args.next().ok_or("expected database")?;
    let keys = args.next().ok_or("expected credential directory")?;
    let mode = args.next().ok_or("expected mode")?;
    let mut store = Store::open(Path::new(&file))?;
    let mut vault = CredentialStore::open(&store, Path::new(&keys))?;
    if mode == "write" {
        vault.save(&store, "a", rust_credential())?;
    } else if mode == "swap" {
        let go = vault.get(&store, "a", "go-key")?;
        check(go.value == "go-fixture-value<&>", "Go value")?;
        check(
            go.allows("https://git.example") && !go.allows("https://other.example"),
            "Go origin bindings",
        )?;
        for (owner, name) in [
            ("moved-owner", "go-key"),
            ("a", "moved-name"),
            ("a", "tampered"),
        ] {
            check(
                matches!(
                    vault.get(&store, owner, name),
                    Err(CredentialError::Decrypt)
                ),
                "authentication failure",
            )?;
        }
        check(
            matches!(
                vault.get(&store, "a", "truncated"),
                Err(CredentialError::InvalidSealed)
            ),
            "invalid ciphertext",
        )?;
        check(
            matches!(
                vault.get(&store, "a", "bad-json"),
                Err(CredentialError::InvalidSealed)
            ),
            "authenticated invalid JSON",
        )?;
        check(
            matches!(
                vault.get(&store, "a", "wrong-identity"),
                Err(CredentialError::Identity)
            ),
            "wrong identity",
        )?;
        check(
            matches!(
                vault.get(&store, "other", "go-key"),
                Err(CredentialError::Missing)
            ),
            "isolated owner",
        )?;
        check(
            vault
                .list(&store, "a")
                .iter()
                .all(|item| item.value.is_empty() && item.name != "expired"),
            "redacted list omits expired values",
        )?;
        check(
            matches!(
                vault.get(&store, "a", "expired"),
                Err(CredentialError::Missing)
            ),
            "expired read",
        )?;
        vault.save(
            &store,
            "a",
            Credential {
                name: "toggle".to_owned(),
                value: "memory-fixture".to_owned(),
                ephemeral: true,
                ..Default::default()
            },
        )?;
        check(
            vault.get(&store, "a", "toggle")?.value == "memory-fixture",
            "ephemeral replacement",
        )?;
        let mut reopened = CredentialStore::open(&store, Path::new(&keys))?;
        check(
            matches!(
                reopened.get(&store, "a", "toggle"),
                Err(CredentialError::Missing)
            ),
            "removed old persistent row",
        )?;
        vault.save(
            &store,
            "a",
            Credential {
                name: "toggle".to_owned(),
                value: "persisted-fixture".to_owned(),
                ..Default::default()
            },
        )?;
        check(
            vault.get(&store, "a", "toggle")?.value == "persisted-fixture",
            "persistent replacement",
        )?;
        vault.save(
            &store,
            "a",
            Credential {
                name: "volatile".to_owned(),
                value: "memory-fixture".to_owned(),
                ephemeral: true,
                ..Default::default()
            },
        )?;
        store.repair_cards()?;
        check(
            vault.get(&store, "a", "volatile")?.value == "memory-fixture",
            "ephemeral state survives an unrelated store transaction",
        )?;
        vault.save(
            &store,
            "drop-owner",
            Credential {
                name: "memory".to_owned(),
                value: "memory-fixture".to_owned(),
                ephemeral: true,
                ..Default::default()
            },
        )?;
        vault.delete(&store, "drop-owner", "")?;
        check(vault.all(&store, "drop-owner").is_empty(), "owner delete")?;
        vault.save(&store, "a", rust_credential())?;
        let ssh = vault.values(&store, "a", "ssh");
        check(
            ssh.len() == 1 && ssh[0].is_ssh() && ssh[0].value == "rust-fixture-value",
            "SSH selection",
        )?;
    } else if mode == "read-go" {
        check(
            vault.get(&store, "a", "go-key")?.value == "go-fixture-value<&>",
            "read Go writer",
        )?;
    } else if mode == "wrong-key" {
        check(
            matches!(
                vault.get(&store, "a", "go-key"),
                Err(CredentialError::Decrypt)
            ),
            "wrong key authenticated a row",
        )?;
        check(
            vault.list(&store, "a").is_empty(),
            "wrong key listed a credential",
        )?;
    } else if mode != "open" {
        return Err("unknown fixture mode".into());
    }
    println!("credential fixture passed");
    Ok(())
}

fn rust_credential() -> Credential {
    Credential {
        name: "rust-key".to_owned(),
        kind: "ssh".to_owned(),
        origin: "ssh://fixture.example".to_owned(),
        value: "rust-fixture-value".to_owned(),
        ..Default::default()
    }
}

fn check(ok: bool, label: &'static str) -> Result<(), Box<dyn std::error::Error>> {
    if ok { Ok(()) } else { Err(label.into()) }
}
