use polymux_store::{JournalError, Run, Store};
use std::{env, io, path::Path};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = env::args_os().nth(1).ok_or("expected database")?;
    let file = Path::new(&file);
    let mut store = Store::open_existing(file)?;
    let runs: Vec<Run> = serde_json::from_reader(io::stdin().lock())?;
    let mut result = Vec::new();
    for run in runs {
        result.push(match store.put_private_run(&run) {
            Ok(()) => "saved",
            Err(JournalError::InvalidRun) => "invalid",
            Err(JournalError::Database(rusqlite::Error::SqliteFailure(code, _)))
                if code.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER =>
            {
                "rollback"
            }
            Err(error) => return Err(error.into()),
        });
    }
    let before = store.submission("unpublished");
    store.save_submission("unpublished", i64::MIN)?;
    let first = store.submission("unpublished");
    store.save_submission("unpublished", i64::MAX)?;
    drop(store);
    let store = Store::open_existing(file)?;
    let reopened = store.submission("unpublished");
    let malformed = store.submission("malformed");
    let numeric_blob = store.submission("numeric-blob");
    let invalid_blob = store.submission("invalid-blob");
    println!(
        "{}",
        serde_json::to_string(&(
            result,
            [
                before,
                first,
                reopened,
                malformed,
                numeric_blob,
                invalid_blob
            ]
        ))?
    );
    Ok(())
}
