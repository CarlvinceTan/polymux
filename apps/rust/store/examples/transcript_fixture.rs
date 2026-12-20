use polymux_store::Store;
use rusqlite::{Error, ffi::SQLITE_CONSTRAINT_FOREIGNKEY};
use serde_json::json;
use std::{env, path::Path};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let mode = args.next().ok_or("expected write or read")?;
    let file = args.next().ok_or("expected database path")?;
    let file = Path::new(&file);
    if mode == "write" {
        let db = Store::open_existing(file)?;
        db.save_session("a", "new-a.jsonl")?;
        db.save_session("unregistered", "legacy.jsonl")?;
        db.save_group_session("group", "a", "new-group-a.jsonl")?;
        db.save_group_session("group", "b", "shared.jsonl")?;
        match db.save_group_session("group", "missing", "rejected.jsonl") {
            Err(Error::SqliteFailure(err, _))
                if err.extended_code.get() == SQLITE_CONSTRAINT_FOREIGNKEY => {}
            other => return Err(format!("expected foreign key refusal, got {other:?}").into()),
        }
        db.add_cleanup("transcript", "z.jsonl")?;
        db.add_cleanup("group", "z.jsonl")?;
        db.add_cleanup("transcript", "a.jsonl")?;
        db.add_cleanup("transcript", "z.jsonl")?;
        db.cleaned("group", "z.jsonl")?;
        db.cleaned("group", "z.jsonl")?;
    } else if mode != "read" {
        return Err("expected write or read".into());
    }
    let db = Store::open_read_only(file)?;
    if !matches!(db.session("missing"), Err(Error::QueryReturnedNoRows))
        || !matches!(
            db.group_session("group", "missing"),
            Err(Error::QueryReturnedNoRows)
        )
    {
        return Err("missing transcript did not report no rows".into());
    }
    let cleanups: Vec<_> = db
        .cleanups()?
        .into_iter()
        .map(|entry| [entry.kind, entry.target])
        .collect();
    println!(
        "{}",
        json!({
        "direct": db.session("a")?,
        "group": db.group_session("group", "a")?,
        "sharedGroup": db.group_session("group", "b")?,
        "unregistered": db.session("unregistered")?,
        "paths": db.saved_sessions()?,
            "cleanups": cleanups,
        })
    );
    Ok(())
}
