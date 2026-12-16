use polymux_store::{JournalError, Store};
use serde::{Deserialize, Serialize};
use std::{env, io, path::Path};

#[derive(Deserialize)]
struct Query {
    mode: String,
    id: String,
    before: i64,
    limit: i64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = env::args_os().nth(1).ok_or("expected database")?;
    let store = Store::open_read_only(Path::new(&file))?;
    let queries: Vec<Query> = serde_json::from_reader(io::stdin().lock())?;
    let results = queries
        .into_iter()
        .map(|query| match query.mode.as_str() {
            "run" => output(store.run(&query.id)),
            "runs" => output(store.runs(&query.id)),
            "all" => output(store.thread_runs(&query.id)),
            "page" => output(store.page_runs(&query.id, query.before, query.limit)),
            _ => Err("unknown query mode".into()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    println!("{}", serde_json::to_string(&results)?);
    Ok(())
}

fn output<T: Serialize>(
    result: Result<T, JournalError>,
) -> Result<String, Box<dyn std::error::Error>> {
    match result {
        Ok(value) => {
            polymux_settings::to_json(&value).ok_or_else(|| "cannot encode run records".into())
        }
        Err(JournalError::Database(rusqlite::Error::QueryReturnedNoRows)) => {
            Ok("missing".to_owned())
        }
        Err(JournalError::Decode(_)) => Ok("decode".to_owned()),
        Err(error) => Err(error.into()),
    }
}
