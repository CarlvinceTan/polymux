use polymux_store::{JournalError, Message, Run, Store};
use std::{env, io, path::Path};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let file = args.next().ok_or("expected database")?;
    if let Some(mode) = args.next() {
        let mut store = Store::open_existing(Path::new(&file))?;
        let result = if mode == "recover-replies" {
            store.recover_replies()
        } else if mode == "recover-tasks" {
            store.recover_tasks().map_err(JournalError::from)
        } else if mode == "recover-active-runs" {
            store.recover_active_runs()
        } else if mode == "recover-jobs" {
            store.recover_jobs()
        } else if mode == "reconcile-peers" {
            store.reconcile_peers()
        } else if mode == "receipt" {
            let (id, run, message): (String, Run, Message) =
                serde_json::from_reader(io::stdin().lock())?;
            store.receipt(&id, &run, &message)
        } else {
            return Err("unknown resume fixture mode".into());
        };
        match result {
            Ok(()) => println!("recovered"),
            Err(JournalError::Decode(_)) => println!("decode"),
            Err(JournalError::InvalidRun) => println!("conflict"),
            Err(JournalError::Database(rusqlite::Error::SqliteFailure(code, _)))
                if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER =>
            {
                println!("trigger");
            }
            Err(error) => return Err(error.into()),
        }
        return Ok(());
    }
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
