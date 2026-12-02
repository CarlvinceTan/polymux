use polymux_store::migrate_groups;
use std::{env, error::Error, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let file = env::args_os()
        .nth(1)
        .ok_or("usage: upgrade_fixture DATABASE")?;
    migrate_groups(Path::new(&file))?;
    Ok(())
}
