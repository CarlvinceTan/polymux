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
        print!("{}", qr(&link));
    }
    println!();
    println!("Scan with Polymux, or copy the link into Settings > Connections > Add device.");
    Ok(())
}

/// Go's `qrterminal.GenerateHalfBlock` at error correction level L: four quiet
/// modules, then two module rows per text line, dark stacked as a full block.
fn qr(link: &str) -> String {
    const QUIET: usize = 4;
    let Ok(code) = qrcode::QrCode::with_error_correction_level(link.as_bytes(), qrcode::EcLevel::L)
    else {
        return String::new();
    };
    let colors = code.to_colors();
    let side = code.width();
    let border = QUIET * 2 + side;
    let dark = |x: usize, y: usize| -> bool {
        if x < QUIET || y < QUIET || x >= QUIET + side || y >= QUIET + side {
            return false;
        }
        colors[(y - QUIET) * side + (x - QUIET)] == qrcode::Color::Dark
    };
    let mut out = String::new();
    for row in (0..border).step_by(2) {
        for column in 0..border {
            let top = dark(column, row);
            // The last line pairs a row with the blank line below the code.
            let bottom = row + 1 < border && dark(column, row + 1);
            out.push(match (top, bottom) {
                (true, true) => '\u{2588}',
                (true, false) => '\u{2580}',
                (false, true) => '\u{2584}',
                (false, false) => ' ',
            });
        }
        out.push('\n');
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The printed code must still scan: rebuild the module grid from the
    /// half-block text and decode it back to the link.
    #[test]
    fn the_printed_code_decodes() {
        let link = "polymux://connect?token=abc123&url=http%3A%2F%2F192.168.1.9%3A7337";
        let printed = qr(link);
        let lines: Vec<&str> = printed.lines().collect();
        assert!(!lines.is_empty(), "no code printed");
        let side = lines[0].chars().count();
        assert_eq!(side, code_side(link), "one character per module column");
        assert!(side > 0);

        // Two module rows per line; a dark module is 1, a light one 0.
        let scale = 4;
        let mut pixels = vec![255u8; side * scale * side * scale * 2];
        for (line, text) in lines.iter().enumerate() {
            for (column, glyph) in text.chars().enumerate() {
                let (top, bottom) = match glyph {
                    '\u{2588}' => (1u8, 1u8),
                    '\u{2580}' => (1, 0),
                    '\u{2584}' => (0, 1),
                    _ => (0, 0),
                };
                for (row, dark) in [(line * 2, top), (line * 2 + 1, bottom)] {
                    if dark == 0 {
                        continue;
                    }
                    for y in row * scale..(row + 1) * scale {
                        for x in column * scale..(column + 1) * scale {
                            pixels[y * side * scale + x] = 0;
                        }
                    }
                }
            }
        }
        let height = 2 * lines.len();
        let mut prepared =
            rqrr::PreparedImage::prepare_from_greyscale(side * scale, height * scale, |x, y| {
                pixels[y * side * scale + x]
            });
        let codes = prepared.detect_grids();
        assert_eq!(codes.len(), 1, "the printed code has one grid");
        let (_, decoded) = codes[0].decode().expect("the printed code decodes");
        assert_eq!(decoded, link);
    }

    /// The full width of the code including its four-module quiet zone.
    fn code_side(link: &str) -> usize {
        let code = qrcode::QrCode::with_error_correction_level(link.as_bytes(), qrcode::EcLevel::L)
            .unwrap();
        code.width() + 8
    }

    #[test]
    fn the_link_carries_the_invite() {
        let invite = Invite {
            url: "http://127.0.0.1:7337".to_owned(),
            token: "a b".to_owned(),
            ticket: String::new(),
        };
        assert_eq!(
            connect_link(&invite),
            "polymux://connect?token=a+b&url=http%3A%2F%2F127.0.0.1%3A7337"
        );
    }
}
