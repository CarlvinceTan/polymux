use polymux_store::upgrade_legacy;
use std::{env, error::Error, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let file = env::args_os()
        .nth(1)
        .ok_or("usage: upgrade_fixture DATABASE")?;
    upgrade_legacy(Path::new(&file))?;
    Ok(())
}
