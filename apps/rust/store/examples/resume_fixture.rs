use polymux_store::{JournalError, Run, Store};
use std::{env, io, path::Path};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = env::args_os().nth(1).ok_or("expected database")?;
    let store = Store::open_read_only(Path::new(&file))?;
    let runs: Vec<Run> = serde_json::from_reader(io::stdin().lock())?;
    let ready: Vec<_> = runs.iter().map(|run| store.resume_ready(run)).collect();
    let summary = match store.resuming_runs() {
        Ok(ids) => serde_json::to_value(ids)?,
        Err(JournalError::Decode(_)) => serde_json::json!("decode"),
        Err(error) => return Err(error.into()),
    };
    println!("{}", serde_json::to_string(&(ready, summary))?);
    Ok(())
}
