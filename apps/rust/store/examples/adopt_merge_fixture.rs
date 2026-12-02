use polymux_store::{adopt_merge_folders, merge_folders};
use serde_json::json;
use std::{env, path::Path};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let source = args.next().ok_or("expected incoming data folder")?;
    let destination = args.next().ok_or("expected destination data folder")?;
    let error = adopt_merge_folders(Path::new(&source), Path::new(&destination)).err();
    println!(
        "{}",
        json!({
            "folders": merge_folders(),
            "failed": error.is_some(),
            "code": error.and_then(|error| error.raw_os_error()),
        })
    );
    Ok(())
}
