// Ports `polymux move --to SERVER_ID` from apps/server/cmd/polymux/move.go: ask
// the local server to start moving this install to a linked server.
use super::{Kind, Result, fail, flag, host_address, parse_flags, read_token};
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

const USAGE: &str = "usage: polymux move --to SERVER_ID";
const TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) async fn run(args: impl Iterator<Item = OsString>) -> Result<()> {
    let flags = match parse_flags(args, &[("to", Kind::Value)]) {
        Ok(flags) => flags,
        // Go's flag package writes the failure and its flag list before returning.
        Err(error) => {
            eprint!(
                "{error}\nUsage of move:\n  -to string\n    \tID of the linked server to move to\n"
            );
            return Err(fail(error));
        }
    };
    let Some(target) = flag(&flags, "to").filter(|target| !target.is_empty()) else {
        return Err(fail(USAGE));
    };
    let token = read_token(token_path().as_deref())?;
    let address = format!("{}/network/move", host_address());
    let client = reqwest::Client::builder().timeout(TIMEOUT).build()?;
    let reply = client
        .post(&address)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::json!({ "target": target }).to_string())
        .send()
        .await?;
    let status = reply.status();
    let body = reply.text().await.unwrap_or_default();
    if status != reqwest::StatusCode::ACCEPTED {
        let body = body.chars().take(4096).collect::<String>();
        return Err(fail(format!(
            "the server refused the move: {}",
            body.trim()
        )));
    }
    println!("Moving. The server finishes running work first, then stops here.");
    Ok(())
}

/// Go's tokenPath: the owner token of the profile this move starts from.
fn token_path() -> Option<PathBuf> {
    env::var_os("POLYMUX_DATA_DIR")
        .filter(|value| !value.is_empty())
        .map(|dir| Path::new(&dir).join("devices/local-token"))
}
