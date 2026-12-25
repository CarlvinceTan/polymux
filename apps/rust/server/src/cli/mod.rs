// Ports the `cmd/polymux` command table and the subcommands that do not need a
// running server.
pub(super) mod app;
#[cfg(unix)]
mod archive;
#[cfg(unix)]
pub(super) mod migrate;
pub(super) mod move_cmd;
pub(super) mod pair;
#[cfg(unix)]
pub(super) mod permissions;

use std::{
    env,
    error::Error,
    ffi::OsString,
    fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
};

pub(super) type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub(super) const USAGE: &str = "usage: polymux serve [server flags] | app download | pair [--url URL] [--no-qr] | drain [--status | --id ID [--cancel]] | host install|remove|update|forget | permissions [grant] | move --to SERVER_ID | export FILE | import FILE [--force] | version";

pub(super) fn help() {
    println!("{USAGE}");
}

pub(super) fn fail(message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
    message.into().into()
}

/// Formats an I/O failure the way Go's *PathError reads, so scripts that match
/// the CLI's stderr keep working.
pub(super) fn path_error(op: &str, path: &Path, err: &io::Error) -> String {
    let reason = match err.kind() {
        io::ErrorKind::NotFound => "no such file or directory",
        io::ErrorKind::AlreadyExists => "file exists",
        io::ErrorKind::PermissionDenied => "permission denied",
        io::ErrorKind::NotADirectory => "not a directory",
        io::ErrorKind::IsADirectory => "is a directory",
        _ => return format!("{op} {}: {err}", path.display()),
    };
    format!("{op} {}: {reason}", path.display())
}

/// Go's dataDir: the environment override, else the install's own data folder.
pub(super) fn data_dir() -> Result<PathBuf> {
    if let Some(value) = env::var_os("POLYMUX_DATA_DIR").filter(|value| !value.is_empty()) {
        return Ok(value.into());
    }
    Ok(home()?.join(".polymux").join("data"))
}

pub(super) fn home() -> Result<PathBuf> {
    env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| fail("$HOME is not defined"))
}

/// Go's readToken: the --token-file flag, POLYMUX_TOKEN_FILE, else this install's.
pub(super) fn read_token(path: Option<&Path>) -> Result<String> {
    let path = match path.filter(|path| !path.as_os_str().is_empty()) {
        Some(path) => path.to_path_buf(),
        None => match env::var_os("POLYMUX_TOKEN_FILE").filter(|value| !value.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => home()?.join(".polymux/data/devices/local-token"),
        },
    };
    let data = fs::read(&path).map_err(|err| {
        fail(format!(
            "read owner token: {}",
            path_error("open", &path, &err)
        ))
    })?;
    let token = String::from_utf8_lossy(&data).trim().to_owned();
    if token.is_empty() {
        return Err(fail("owner token is empty"));
    }
    Ok(token)
}

/// Go's hostAddress: where the launchd job, or a foreground server, listens.
pub(super) fn host_address() -> String {
    match env::var("POLYMUX_LISTEN") {
        Ok(listen) if !listen.is_empty() => format!("http://{listen}"),
        _ => "http://127.0.0.1:7337".to_owned(),
    }
}

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Bool,
    Value,
}

/// Parses Go's flag syntax for the listed flags: `-name`, `--name`, `-name=value`.
/// Like Go's flag package, parsing stops at the first argument that is not a flag.
pub(super) fn parse_flags(
    args: impl Iterator<Item = OsString>,
    spec: &[(&str, Kind)],
) -> std::result::Result<Vec<(String, String)>, String> {
    let mut values = Vec::new();
    let mut args = args;
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else {
            return Err(format!("invalid argument {:?}", arg.to_string_lossy()));
        };
        if text == "--" {
            break;
        }
        let Some(flag) = text.strip_prefix('-') else {
            break;
        };
        let flag = flag.strip_prefix('-').unwrap_or(flag);
        if flag.is_empty() {
            break;
        }
        let (name, inline) = flag
            .split_once('=')
            .map_or((flag, None), |(name, value)| (name, Some(value)));
        let Some((name, kind)) = spec.iter().find(|(wanted, _)| *wanted == name) else {
            return Err(format!("flag provided but not defined: -{name}"));
        };
        match kind {
            Kind::Bool => {
                let enabled = match inline {
                    None | Some("true" | "1") => true,
                    Some("false" | "0") => false,
                    Some(value) => {
                        return Err(format!(
                            "invalid boolean value {value:?} for -{name}: strconv.ParseBool: parsing {value:?}: invalid syntax"
                        ));
                    }
                };
                values.push(((*name).to_owned(), enabled.to_string()));
            }
            Kind::Value => {
                let value = match inline {
                    Some(value) => value.to_owned(),
                    None => {
                        let value = args
                            .next()
                            .ok_or_else(|| format!("flag needs an argument: -{name}"))?;
                        value.into_string().map_err(|arg| {
                            format!("invalid argument {:?}", arg.to_string_lossy())
                        })?
                    }
                };
                values.push(((*name).to_owned(), value));
            }
        }
    }
    Ok(values)
}

pub(super) fn flag<'a>(flags: &'a [(String, String)], name: &str) -> Option<&'a str> {
    flags
        .iter()
        .rev()
        .find(|(flag, _)| flag == name)
        .map(|(_, value)| value.as_str())
}

pub(super) fn enabled(flags: &[(String, String)], name: &str) -> bool {
    flag(flags, name) == Some("true")
}

/// Reads one line from stdin, as Go's `fmt.Scanln` does for a y/N prompt.
pub(super) fn read_answer() -> String {
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().lock().read_line(&mut line);
    line.trim().to_owned()
}
