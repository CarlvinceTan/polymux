//! Go's `find` and `ls` tools, copied from PiG's coding agent: `ls` lists a
//! directory in ICU root-collation order of its lowercased names, and `find` runs
//! `fd` with Go's own arguments. Both resolve a path against the bot's
//! folder, and a failure is plain text rather than a `<harness>` block.
use super::Result;
use super::output::Rendered;
use super::output::{self, MAX_BYTES};
use super::workspace::{number, resolve};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::path::{Path, PathBuf};

pub(crate) const FIND: &str = "find";
pub(crate) const LS: &str = "ls";

pub(crate) const FIND_JSON: &str = r#"{"name":"find","description":"Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects .gitignore. Output is truncated to 1000 results or 50KB (whichever is hit first).","parameters":{"type":"object","required":["pattern"],"properties":{"pattern":{"type":"string","description":"Glob pattern to match files, e.g. '*.ts', '**/*.json', or 'src/**/*.spec.ts'"},"path":{"type":"string","description":"Directory to search in (default: current directory)"},"limit":{"type":"number","description":"Maximum number of results (default: 1000)"}}}}"#;

pub(crate) const LS_JSON: &str = r#"{"name":"ls","description":"List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles. Output is truncated to 500 entries or 50KB (whichever is hit first).","parameters":{"type":"object","properties":{"path":{"type":"string","description":"Directory to list (default: current directory)"},"limit":{"type":"number","description":"Maximum number of entries to return (default: 500)"}}}}"#;

/// Go's tool-error result: plain text, marked as a failure.
fn failure(text: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(Rendered(text.into()))
}

#[derive(Deserialize)]
struct LsInput {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<f64>,
}

#[derive(Deserialize)]
struct FindInput {
    #[serde(default)]
    path: Option<String>,
    pattern: String,
    #[serde(default)]
    limit: Option<f64>,
}

/// Go's `LsTool.Execute`.
pub(crate) fn ls(cwd: &Path, args: &RawValue) -> Result<String> {
    let input: LsInput = serde_json::from_str(args.get())
        .map_err(|error| failure(format!("ls: invalid params: {error}")))?;
    let target = input
        .path
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| ".".to_owned());
    let dir = resolve(cwd, &target);
    let limit = input.limit.unwrap_or(500.0);
    let shown = dir.display().to_string();
    let Ok(info) = std::fs::metadata(&dir) else {
        return Err(failure(format!("Path not found: {shown}")));
    };
    if !info.is_dir() {
        return Err(failure(format!("Not a directory: {shown}")));
    }
    let entries = std::fs::read_dir(&dir).map_err(|error| {
        failure(format!(
            "Cannot read directory: {}",
            super::workspace::node_error(&error, "scandir", &shown)
        ))
    })?;
    // A name that is not UTF-8 reads as U+FFFD in Node, and the stat that follows
    // misses it, so Go's listing skips it.
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    sort_like_locale_compare(&mut names);
    let mut results = Vec::new();
    let mut reached = false;
    for name in names {
        if results.len() as f64 >= limit {
            reached = true;
            break;
        }
        let Ok(info) = std::fs::metadata(dir.join(&name)) else {
            continue;
        };
        results.push(if info.is_dir() {
            format!("{name}/")
        } else {
            name
        });
    }
    if results.is_empty() {
        return Ok("(empty directory)".to_owned());
    }
    let mut notices = Vec::new();
    if reached {
        notices.push(format!(
            "{} entries limit reached. Use limit={} for more",
            number(limit),
            number(limit * 2.0)
        ));
    }
    Ok(listing(&results.join("\n"), notices))
}

/// Go's byte-limited head truncation and its notice line, shared by both tools.
fn listing(text: &str, mut notices: Vec<String>) -> String {
    let head = output::truncate_head(text, MAX_BYTES, (1usize << 53) - 1);
    if head.truncated {
        notices.push(format!("{} limit reached", output::format_size(MAX_BYTES)));
    }
    if notices.is_empty() {
        return head.content;
    }
    format!("{}\n\n[{}]", head.content, notices.join(". "))
}

/// Go's `sortEntriesLikeLocaleCompare`: lowercase names in ICU root collation, stable.
fn sort_like_locale_compare(names: &mut [String]) {
    use icu_collator::{Collator, CollatorPreferences, options::CollatorOptions};
    let collator =
        Collator::try_new(CollatorPreferences::default(), CollatorOptions::default()).ok();
    let mut keyed: Vec<(String, String)> = names
        .iter()
        .map(|name| (name.to_lowercase(), name.clone()))
        .collect();
    keyed.sort_by(|left, right| match &collator {
        Some(collator) => collator.compare(&left.0, &right.0),
        None => left.0.cmp(&right.0),
    });
    for (slot, (_, name)) in names.iter_mut().zip(keyed) {
        *slot = name;
    }
}

#[cfg(test)]
mod collation {
    use super::sort_like_locale_compare;

    /// The code points of Go's golden order that Rust's ICU4X order puts out of
    /// place: those outside a longest run both orders agree on.
    fn residual() -> Vec<u32> {
        let golden: Vec<u32> = include_str!("ls-order.golden")
            .lines()
            .map(|line| u32::from_str_radix(line, 16).unwrap())
            .collect();
        let rank: std::collections::HashMap<u32, usize> =
            golden.iter().enumerate().map(|(i, c)| (*c, i)).collect();
        let mut names: Vec<String> = golden
            .iter()
            .rev()
            .map(|c| char::from_u32(*c).unwrap().to_string())
            .collect();
        sort_like_locale_compare(&mut names);
        let order: Vec<u32> = names
            .iter()
            .map(|name| name.chars().next().unwrap() as u32)
            .collect();
        // The longest increasing subsequence of Go ranks, in Rust's order.
        let ranks: Vec<usize> = order.iter().map(|c| rank[c]).collect();
        let mut tails: Vec<usize> = Vec::new();
        let mut prev: Vec<Option<usize>> = vec![None; ranks.len()];
        for (i, r) in ranks.iter().enumerate() {
            let at = tails.partition_point(|t| ranks[*t] < *r);
            if at > 0 {
                prev[i] = Some(tails[at - 1]);
            }
            if at == tails.len() {
                tails.push(i);
            } else {
                tails[at] = i;
            }
        }
        let mut keep = vec![false; ranks.len()];
        let mut cursor = tails.last().copied();
        while let Some(i) = cursor {
            keep[i] = true;
            cursor = prev[i];
        }
        let mut out: Vec<u32> = order
            .iter()
            .zip(keep)
            .filter(|(_, kept)| !kept)
            .map(|(c, _)| *c)
            .collect();
        out.sort_unstable();
        out
    }

    /// The residual as `start-end` runs of consecutive code points.
    fn runs(points: &[u32]) -> String {
        let mut out = String::new();
        let mut at = 0;
        while at < points.len() {
            let mut end = at;
            while end + 1 < points.len() && points[end + 1] == points[end] + 1 {
                end += 1;
            }
            if end == at {
                out.push_str(&format!("{:X}\n", points[at]));
            } else {
                out.push_str(&format!("{:X}-{:X}\n", points[at], points[end]));
            }
            at = end + 1;
        }
        out
    }

    /// Names a person would give a file sort exactly as Go's x/text collation
    /// sorts them: ASCII, accented Latin and the usual symbols.
    #[test]
    fn file_names_sort_as_go_sorts_them() {
        let golden: Vec<String> = include_str!("ls-names.golden")
            .lines()
            .map(str::to_owned)
            .collect();
        let mut names: Vec<String> = golden.iter().rev().cloned().collect();
        sort_like_locale_compare(&mut names);
        if let Some(at) = names.iter().zip(&golden).position(|(a, b)| a != b) {
            let count = names.iter().zip(&golden).filter(|(a, b)| a != b).count();
            panic!(
                "{count} names differ; first at {at}: Rust {:?}, Go {:?}",
                &names[at..(at + 4).min(names.len())],
                &golden[at..(at + 4).min(golden.len())]
            );
        }
    }

    /// Single characters are where ICU4X's root collation and x/text part: a
    /// few Latin letters (U+0111, U+0127, U+0142, U+02A3, U+02A6), and a long
    /// tail of combining marks, non-Latin digits and symbols. The exact set is
    /// pinned, so a change on either side shows up here.
    #[test]
    fn single_characters_differ_only_in_the_pinned_set() {
        let found = runs(&residual());
        if std::env::var_os("UPDATE_LS_RESIDUAL").is_some() {
            std::fs::write(
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/src/octet/tools/ls-residual.golden"
                ),
                &found,
            )
            .unwrap();
        }
        assert_eq!(found, include_str!("ls-residual.golden"));
    }
}

/// Go's `FindTool.Execute` over `fd`.
pub(crate) fn find(cwd: &Path, args: &RawValue) -> Result<String> {
    let input: FindInput = serde_json::from_str(args.get())
        .map_err(|error| failure(format!("find: invalid params: {error}")))?;
    let target = input
        .path
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| ".".to_owned());
    let search = resolve(cwd, &target);
    let limit = input.limit.unwrap_or(1000.0);
    let Some(fd) = lookup("fd").or_else(|| lookup("fdfind")) else {
        return Err(failure("fd is not available and could not be downloaded"));
    };
    let mut command = std::process::Command::new(fd);
    command.args(["--glob", "--color=never", "--hidden"]);
    // Inside a repository fd's git-aware default stops parent rules at nested
    // repositories; elsewhere it needs --no-require-git to read .gitignore.
    if !inside_git_repo(&search) {
        command.arg("--no-require-git");
    }
    command.arg("--max-results").arg(number(limit));
    let mut pattern = input.pattern.clone();
    if input.pattern.contains('/') {
        command.arg("--full-path");
        if !input.pattern.starts_with('/')
            && !input.pattern.starts_with("**/")
            && input.pattern != "**"
        {
            pattern = format!("**/{}", input.pattern);
        }
    }
    command.arg("--").arg(&pattern).arg(&search);
    let outcome = command
        .output()
        .map_err(|error| failure(format!("Failed to run fd: {error}")))?;
    let stdout = String::from_utf8_lossy(&outcome.stdout).into_owned();
    let lines = readline_lines(&stdout);
    if !outcome.status.success() && lines.join("\n").is_empty() {
        let message = String::from_utf8_lossy(&outcome.stderr).trim().to_owned();
        return Err(failure(if message.is_empty() {
            format!(
                "fd exited with code {}",
                outcome.status.code().unwrap_or(-1)
            )
        } else {
            message
        }));
    }
    if lines.join("\n").is_empty() {
        return Ok("No files found matching pattern".to_owned());
    }
    let relativized: Vec<String> = lines
        .iter()
        .map(|line| line.trim_end_matches('\r').trim())
        .filter(|line| !line.is_empty())
        .map(|line| relativize(line, &search))
        .collect();
    let mut notices = Vec::new();
    if relativized.len() as f64 >= limit {
        notices.push(format!(
            "{} results limit reached. Use limit={} for more, or refine pattern",
            number(limit),
            number(limit * 2.0)
        ));
    }
    Ok(listing(&relativized.join("\n"), notices))
}

/// Node readline's lines: split on a newline, no event for the text after the last.
fn readline_lines(output: &str) -> Vec<String> {
    if output.is_empty() {
        return Vec::new();
    }
    output
        .strip_suffix('\n')
        .unwrap_or(output)
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect()
}

/// Go's `relativizeFindResultPath`: an absolute result becomes relative to the
/// search root, and a trailing separator (a directory) is kept.
fn relativize(result: &str, search: &Path) -> String {
    let trailing = result.ends_with('/');
    let mut relative = result.to_owned();
    if result.starts_with('/') {
        relative = posix_relative(&search.display().to_string(), result);
    }
    if trailing && !relative.ends_with('/') {
        relative.push('/');
    }
    relative
}

/// Node's `path.posix.relative` over two absolute paths.
fn posix_relative(from: &str, to: &str) -> String {
    let parts = |path: &str| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    out.pop();
                }
                other => out.push(other.to_owned()),
            }
        }
        out
    };
    let (from, to) = (parts(from), parts(to));
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out: Vec<String> = vec!["..".to_owned(); from.len() - common];
    out.extend(to[common..].iter().cloned());
    out.join("/")
}

fn inside_git_repo(search: &Path) -> bool {
    search.ancestors().any(|dir| dir.join(".git").exists())
}

fn lookup(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::metadata(candidate)
                .is_ok_and(|info| info.is_file() && info.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_orders_names_like_icu_root_collation() {
        let mut names: Vec<String> = [
            "Zeta", "alpha", "Beta", "_under", "-dash", "10", "9", "éclair", "eclair",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect();
        sort_like_locale_compare(&mut names);
        assert_eq!(
            names,
            [
                "_under", "-dash", "10", "9", "alpha", "Beta", "eclair", "éclair", "Zeta"
            ]
        );
    }

    #[test]
    fn results_are_relative_to_the_search_root() {
        let root = Path::new("/work/tree");
        assert_eq!(relativize("/work/tree/sub/a.txt", root), "sub/a.txt");
        assert_eq!(relativize("/work/tree/sub/", root), "sub/");
        assert_eq!(relativize("/work/other/a.txt", root), "../other/a.txt");
        assert_eq!(relativize("plain.txt", root), "plain.txt");
    }

    #[test]
    fn a_listing_notes_each_limit_it_reached() {
        let text = listing(
            "a\nb",
            vec!["2 entries limit reached. Use limit=4 for more".to_owned()],
        );
        assert_eq!(
            text,
            "a\nb\n\n[2 entries limit reached. Use limit=4 for more]"
        );
        let long = "x".repeat(MAX_BYTES + 1);
        assert_eq!(listing(&long, Vec::new()), "\n\n[50.0KB limit reached]");
    }
}
