use polymux_store::{JournalError, Message, Run, Store};
use std::{env, io, path::Path, time::Duration};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let file = args.next().ok_or("expected database")?;
    if let Some(mode) = args.next() {
        if mode == "startup" {
            let mut store = Store::open(Path::new(&file))?;
            let events = store.thread_changed("a");
            let second = store.thread_changed("a");
            let jobs = store.job_queued("a");
            let idle = store.thread_changed("idle");
            let observer = std::thread::spawn(move || {
                [
                    events.wait(Duration::from_secs(5)),
                    second.wait(Duration::from_secs(5)),
                    jobs.wait(Duration::from_secs(5)),
                ]
            });
            store.recover()?;
            let wakes = observer.join().map_err(|_| "startup observer panicked")?;
            let events = store.event_records("a", 5, 100)?;
            let job = store.job("a")?;
            println!(
                "{}",
                serde_json::to_string(&(wakes, idle.wait(Duration::ZERO), events, job))?
            );
            return Ok(());
        }
        let mut store = Store::open_existing(Path::new(&file))?;
        let watches = if mode == "receipt-wakes" {
            let thread = args.next().ok_or("expected watched thread")?;
            let thread = thread.to_str().ok_or("invalid watched thread")?;
            Some((store.thread_changed(thread), store.job_queued(thread)))
        } else {
            None
        };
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
        } else if mode == "receipt" || mode == "receipt-wakes" {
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
                if code.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER =>
            {
                println!("trigger");
            }
            Err(error) => return Err(error.into()),
        }
        if let Some((events, jobs)) = watches {
            println!(
                "{}",
                serde_json::to_string(&[events.wait(Duration::ZERO), jobs.wait(Duration::ZERO)])?
            );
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
