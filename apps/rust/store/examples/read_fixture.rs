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
        if mode == "acknowledge" {
            return acknowledge(file);
        }
        if mode == "history" {
            return history(file);
        }
        return Err("expected acknowledge or history".into());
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

fn history(file: &Path) -> Result<(), Box<dyn Error>> {
    let store = Store::open_read_only(file)?;
    let steps =
        serde_json::from_reader::<_, Vec<(String, String, String, i64, i64)>>(io::stdin().lock())?;
    let mut results = Vec::with_capacity(steps.len());
    for (agent, thread, query, before, limit) in steps {
        let member = store.member(&agent, &thread)?;
        match store.history(&agent, &thread, &query, before, limit) {
            Ok(items) => results.push(json!((member, items))),
            Err(polymux_store::JournalError::Database(rusqlite::Error::SqliteFailure(_, _))) => {
                results.push(json!((member, "sqlite_error")));
            }
            Err(other) => return Err(other.into()),
        }
    }
    println!("{}", serde_json::to_string(&results)?);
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
