use polymux_store::{Agent, JournalError, Store};
use serde::Deserialize;
use std::{env, io, path::Path, time::Duration};

#[derive(Deserialize)]
struct Input {
    agent: Agent,
    definition: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = env::args_os().nth(1).ok_or("expected database")?;
    let mut store = Store::open_existing(Path::new(&file))?;
    let input: Input = serde_json::from_reader(io::stdin().lock())?;
    let id = serde_json::to_value(&input.agent)?["id"]
        .as_str()
        .ok_or("expected agent ID")?
        .to_owned();
    let wakes = [
        store.job_queued(&id),
        store.thread_changed(&id),
        store.thread_changed(""),
    ];
    let result = match store.create_definition(input.agent, &input.definition) {
        Ok(()) => "created",
        Err(JournalError::Decode(_)) => "invalid",
        Err(JournalError::Database(rusqlite::Error::QueryReturnedNoRows)) => "deleted",
        Err(JournalError::Database(rusqlite::Error::SqliteFailure(code, _))) => {
            match code.extended_code {
                rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY => "duplicate",
                rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER => "rollback",
                _ => return Err(format!("unexpected SQLite error: {code:?}").into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    assert!(
        wakes
            .iter()
            .all(|wake| wake.wait(Duration::ZERO) == (result == "created"))
    );
    println!("{result}");
    Ok(())
}
