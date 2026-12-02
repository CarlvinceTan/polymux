use polymux_store::{Attachment, AttachmentError, Store};
use serde::Deserialize;
use serde_json::json;
use std::{env, io, path::Path};

#[derive(Deserialize)]
struct Operation {
    record: Attachment,
    path: Option<String>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let mode = args.next().ok_or("expected write or read")?;
    let file = args.next().ok_or("expected database path")?;
    let file = Path::new(&file);
    if mode == "write" {
        let store = Store::open_existing(file)?;
        for op in serde_json::from_reader::<_, Vec<Operation>>(io::stdin().lock())? {
            if let Some(path) = op.path {
                store.save_attachment(&op.record, &path)?;
            } else {
                store.update_attachment(&op.record)?;
            }
            let (stored, _) = store.attachment(&op.record.id)?;
            if polymux_settings::to_json(&stored) != polymux_settings::to_json(&op.record) {
                return Err(
                    format!("attachment {} did not change after write", op.record.id).into(),
                );
            }
        }
        let mut missing = Attachment {
            id: "missing".to_owned(),
            ..Default::default()
        };
        if !is_missing(store.update_attachment(&missing)) {
            return Err("missing attachment update did not report no rows".into());
        }
        missing.width = Some(f64::INFINITY);
        if !matches!(
            store.save_attachment(&missing, "not-written"),
            Err(AttachmentError::Encode)
        ) {
            return Err("nonfinite dimension accepted".into());
        }
        missing.id = "card".to_owned();
        if !matches!(
            store.update_attachment(&missing),
            Err(AttachmentError::Encode)
        ) {
            return Err("nonfinite update accepted".into());
        }
    } else if mode != "read" {
        return Err("expected write or read".into());
    }

    let store = Store::open_read_only(file)?;
    if !is_missing(store.attachment("missing"))
        || !matches!(store.attachment("bad"), Err(AttachmentError::Decode(_)))
    {
        return Err("missing or invalid attachment did not report its own error".into());
    }
    let read = |id| -> Result<_, Box<dyn std::error::Error>> {
        let (record, path) = store.attachment(id)?;
        Ok([
            path,
            polymux_settings::to_json(&record).ok_or("encode readback")?,
        ])
    };
    println!(
        "{}",
        json!([read("card")?, read("legacy")?, read("empty")?])
    );
    Ok(())
}

fn is_missing<T>(result: Result<T, AttachmentError>) -> bool {
    matches!(
        result,
        Err(AttachmentError::Database(
            rusqlite::Error::QueryReturnedNoRows
        ))
    )
}
