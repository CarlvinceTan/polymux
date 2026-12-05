// Ports apps/server/cmd/polymux/pair.go: ask the running server for an invite
// and print the link the app scans.
use super::{Kind, Result, enabled, fail, flag, parse_flags, read_token};
use serde::Deserialize;
use std::{ffi::OsString, path::Path, time::Duration};

const USAGE: &str = "usage: polymux pair [--url URL] [--token-file PATH] [--no-qr]";
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Deserialize)]
struct Invite {
    #[serde(default)]
    url: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    ticket: String,
}

pub(crate) async fn run(args: impl Iterator<Item = OsString>) -> Result<()> {
    let flags = parse_flags(
        args,
        &[
            ("url", Kind::Value),
            ("token-file", Kind::Value),
            ("no-qr", Kind::Bool),
        ],
    )
    .map_err(|_| fail(USAGE))?;
    let address = flag(&flags, "url")
        .unwrap_or_default()
        .trim_end_matches('/');
    let address = if address.is_empty() {
        "http://127.0.0.1:7337"
    } else {
        address
    };
    let token = read_token(flag(&flags, "token-file").map(Path::new))?;
    let invite = fetch(address, &token).await?;
    let link = connect_link(&invite);
    println!("Pairing link:");
    println!("{link}");
    if !enabled(&flags, "no-qr") {
        println!();
    }
    println!();
    println!("Scan with Polymux, or copy the link into Settings > Connections > Add device.");
    Ok(())
}

async fn fetch(base: &str, token: &str) -> Result<Invite> {
    let client = reqwest::Client::builder().timeout(TIMEOUT).build()?;
    let reply = client
        .get(format!("{base}/network/invite"))
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .await
        .map_err(|err| fail(format!("reach {base}: {err}")))?;
    if reply.status() != reqwest::StatusCode::OK {
        return Err(fail(format!(
            "pairing request returned HTTP {}",
            reply.status().as_u16()
        )));
    }
    let invite: Invite = serde_json::from_slice(&reply.bytes().await?)?;
    if invite.url.is_empty() || invite.token.is_empty() {
        return Err(fail("server returned an incomplete pairing link"));
    }
    Ok(invite)
}

/// Go's connectLink: a `polymux://connect` link with the invite in its query.
fn connect_link(invite: &Invite) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    if !invite.ticket.is_empty() {
        query.append_pair("ticket", &invite.ticket);
    }
    query.append_pair("token", &invite.token);
    query.append_pair("url", &invite.url);
    format!("polymux://connect?{}", query.finish())
}
