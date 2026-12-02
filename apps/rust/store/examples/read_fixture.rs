use polymux_store::Store;
use serde_json::json;
use std::{env, error::Error, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let file = env::args_os()
        .nth(1)
        .ok_or("usage: read_fixture DATABASE")?;
    let store = Store::open_read_only(Path::new(&file))?;
    println!(
        "{}",
        json!({
            "version": store.version()?,
            "trip": store.messages("grp-trip", 0, 10)?,
            "latest": store.messages("grp-trip", 0, 1)?,
            "page": store.messages("grp-trip", 3, 1)?,
            "empty": store.messages("grp-empty", 0, 10)?,
            "indexed": store.indexed_ids("lighthouse")?,
        })
    );
    Ok(())
}
