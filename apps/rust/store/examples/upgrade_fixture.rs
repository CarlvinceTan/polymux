use polymux_store::{Store, migrate_schema, upgrade_legacy};
use std::{env, error::Error, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let first = args
        .next()
        .ok_or("usage: upgrade_fixture [--schema] DATABASE")?;
    if first == "--repair-cards" {
        let file = args
            .next()
            .ok_or("expected a database after --repair-cards")?;
        Store::open_existing(Path::new(&file))?.repair_cards()?;
    } else if first == "--schema" {
        let file = args.next().ok_or("expected a database after --schema")?;
        migrate_schema(Path::new(&file))?;
    } else {
        upgrade_legacy(Path::new(&first))?;
    }
    Ok(())
}
