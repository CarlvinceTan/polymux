use polymux_store::Store;
use serde_json::json;
use std::{env, error::Error, io, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let file = args
        .next()
        .ok_or("usage: read_fixture DATABASE [acknowledge]")?;
    let file = Path::new(&file);
    if let Some(mode) = args.next() {
        if mode != "acknowledge" {
            return Err("expected acknowledge".into());
        }
        return acknowledge(file);
    }
    let store = Store::open_read_only(file)?;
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

fn acknowledge(file: &Path) -> Result<(), Box<dyn Error>> {
    let store = Store::open_existing(file)?;
    let steps = serde_json::from_reader::<_, Vec<(String, i64)>>(io::stdin().lock())?;
    let mut cursors = Vec::with_capacity(steps.len());
    for (id, seq) in steps {
        store.read_through(&id, seq)?;
        let cursor = if store.has_thread(&id)? {
            Some(store.read_cursor(&id)?)
        } else {
            None
        };
        cursors.push(cursor);
    }
    println!("{}", json!(cursors));
    Ok(())
}
