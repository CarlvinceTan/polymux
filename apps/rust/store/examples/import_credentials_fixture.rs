use polymux_store::{Credential, CredentialError, CredentialStore, Store};
use std::{env, path::Path};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let source = args.next().ok_or("expected source data folder")?;
    let target = args.next().ok_or("expected destination data folder")?;
    let source = Path::new(&source);
    let target = Path::new(&target);
    let from = Store::open_existing(&source.join("polymux.db"))?;
    let imports = CredentialStore::read_imports(&from, &source.join("credentials"))?;
    let to = Store::open_existing(&target.join("polymux.db"))?;
    let mut vault = CredentialStore::open(&to, &target.join("credentials"))?;
    vault.save(
        &to,
        "b",
        Credential {
            name: "shared".to_owned(),
            value: "destination-memory".to_owned(),
            ephemeral: true,
            ..Default::default()
        },
    )?;
    if !matches!(
        vault.get(&from, "b", "shared"),
        Err(CredentialError::WrongStore)
    ) || !vault.list(&from, "b").is_empty()
    {
        return Err("destination credentials were accessible through the source database".into());
    }
    let result = vault.apply_imports(&to, imports);
    if !matches!(result, Err(CredentialError::Import(errors)) if errors.len() == 1
        && errors[0].to_string().contains("fixture write unavailable"))
    {
        return Err("credential import did not report the isolated write failure".into());
    }
    if vault.get(&to, "b", "shared")?.value != "destination-memory" {
        return Err("credential import replaced a live destination credential".into());
    }
    println!("credential import fixture passed");
    Ok(())
}
