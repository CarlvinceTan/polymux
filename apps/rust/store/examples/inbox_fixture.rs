use polymux_store::{JournalError, Store};
use serde::{Deserialize, Serialize};
use std::{env, io, path::Path};

#[derive(Deserialize)]
struct Step {
    mode: String,
    id: String,
    thread: String,
    agent: String,
    trigger: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = env::args_os().nth(1).ok_or("expected database")?;
    let store = Store::open_existing(Path::new(&file))?;
    let steps: Vec<Step> = serde_json::from_reader(io::stdin().lock())?;
    let result = steps
        .into_iter()
        .map(|step| match step.mode.as_str() {
            "job" => claim(store.job(&step.thread)),
            "child" => claim(store.child_job(&step.thread)),
            "work" => output(store.work(&step.id)),
            "new" => output(store.new_run(&step.id, &step.thread, &step.agent, &step.trigger)),
            _ => Err("unknown inbox operation".into()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

fn claim(result: rusqlite::Result<String>) -> Result<String, Box<dyn std::error::Error>> {
    match result {
        Ok(id) => Ok(id),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok("missing".to_owned()),
        Err(rusqlite::Error::SqliteFailure(..)) => Ok("sql-error".to_owned()),
        Err(error) => Err(error.into()),
    }
}

fn output<T: Serialize>(
    result: Result<T, JournalError>,
) -> Result<String, Box<dyn std::error::Error>> {
    match result {
        Ok(value) => {
            polymux_settings::to_json(&value).ok_or_else(|| "cannot encode inbox result".into())
        }
        Err(JournalError::Database(rusqlite::Error::QueryReturnedNoRows)) => {
            Ok("missing".to_owned())
        }
        Err(JournalError::Decode(_)) => Ok("decode".to_owned()),
        Err(error) => Err(error.into()),
    }
}
