use polymux_store::{Attachment, JournalError, Message, MessageEvent, Store};
use serde::Deserialize;
use std::{env, io, path::Path};

#[derive(Deserialize)]
struct Publish {
    attachment: Attachment,
    path: String,
    event: MessageEvent,
    message: Option<Message>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = env::args_os()
        .nth(1)
        .ok_or("usage: publication_fixture DATABASE")?;
    let mut store = Store::open_existing(Path::new(&file))?;
    let steps = serde_json::from_reader::<_, Vec<Publish>>(io::stdin().lock())?;
    let mut results = Vec::with_capacity(steps.len());
    for step in steps {
        let event =
            store.publish_attachment(&step.attachment, &step.path, step.event, step.message);
        let text = match event {
            Ok(event) => polymux_settings::to_json(&event).ok_or("encode event")?,
            Err(JournalError::Conflict(_)) => "conflict".to_owned(),
            Err(JournalError::Cancelled) => "cancelled".to_owned(),
            Err(JournalError::Database(rusqlite::Error::QueryReturnedNoRows)) => {
                "missing".to_owned()
            }
            Err(JournalError::Database(rusqlite::Error::SqliteFailure(error, _)))
                if error.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER =>
            {
                "trigger".to_owned()
            }
            Err(other) => return Err(other.into()),
        };
        results.push(text);
    }
    println!("{}", serde_json::to_string(&results)?);
    Ok(())
}
