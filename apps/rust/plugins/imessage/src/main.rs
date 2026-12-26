//! polymux-imessage carries a bot's chats over iMessage on the server's Mac. It reads new messages from Messages'
//! `chat.db` for the handles in `allowlist.json` only, passes them to Polymux through the restricted channel client,
//! and sends the bots' replies with AppleScript, never as SMS, at a person's pace and within a daily cap.
//!
//! Flags, for tests: `--db <chat.db>`, `--macos <major>`, `--poll <ms>`. A debug build runs the program
//! `POLYMUX_IMESSAGE_OSASCRIPT` names in place of `osascript`. `probe [--db <chat.db>]` checks the schema and exits.

mod client;
mod config;
mod macos;
mod outbox;
mod probe;
mod reader;
mod send;
mod service;
mod typedstream;

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod reader_tests;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::process::ExitCode;

pub struct Options {
    pub db: PathBuf,
    pub major: Option<u32>,
    pub poll: u64,
}

fn options(args: &[String]) -> Result<Options, String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let mut options = Options { db: home.join("Library/Messages/chat.db"), major: None, poll: 2_000 };
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--db" => options.db = PathBuf::from(value),
            "--macos" => options.major = Some(value.parse().map_err(|_| "--macos takes a number")?),
            "--poll" => options.poll = value.parse().map_err(|_| "--poll takes milliseconds")?,
            _ => return Err(format!("unknown flag {flag}")),
        }
    }
    Ok(options)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "probe") {
        return match options(&args[1..]) {
            Ok(options) => {
                let (report, ok) = probe::run(&options.db);
                println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
                if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
            }
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    let result = match options(&args) {
        Ok(options) => service::run(options).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            polymux_plugin_kit::log("ERROR", "polymux-imessage stopped", &[("error", &error)]);
            ExitCode::FAILURE
        }
    }
}
