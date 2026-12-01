use serde::{Deserialize, Serialize};
use crate::contract::{Block, Detail, Graph, Node, Wire, hex, object};
use crate::log;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::env;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::process::Command;
use tokio::time::{sleep, timeout};

static REMOTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"github\.com[:/]([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(\.git)?$").unwrap()
});

pub(crate) async fn scan(settings: PathBuf, found: Arc<Mutex<Graph>>) {
    loop {
        let (paths, github) = options(&settings);
        let mut next = Graph::default();
        let mut seen = std::collections::HashSet::new();
        for path in paths {
            let Some((repo, slug)) = repository(&path).await else {
                continue;
            };
            if github && !slug.is_empty() {
                let root = format!("github:{slug}");
                next.wires.push(Wire {
                    id: format!("{}>{root}", repo.id),
                    from: repo.id.clone(),
                    to: root,
                    direction: "both".into(),
                    line: "dashed".into(),
                    ..Wire::default()
                });
            }
            next.nodes.push(repo);
            if github && !slug.is_empty() && seen.insert(slug.clone()) {
                next.nodes.extend(hosted(&slug).await);
            }
        }
        {
            let mut current = found.lock().unwrap();
            if current.nodes != next.nodes || current.wires != next.wires {
                next.revision = current.revision.wrapping_add(1);
                *current = next;
            }
        }
        sleep(Duration::from_secs(30)).await;
    }
}

fn options(settings: &Path) -> (Vec<String>, bool) {
    let saved: Value = std::fs::read(settings)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let paths = saved["repositories"]
        .as_str()
        .unwrap_or_default()
        .split([',', '\n'])
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| expand_home(text, true))
        .collect();
    (paths, saved["github"].as_bool().unwrap_or(true))
}

pub(crate) fn expand_home(text: &str, bare: bool) -> String {
    let Ok(home) = env::var("HOME") else {
        return text.to_owned();
    };
    if home.is_empty() {
        return text.to_owned();
    }
    if bare && text == "~" {
        return home;
    }
    if let Some(rest) = text.strip_prefix("~/") {
        let joined = format!("{home}/{rest}");
        return clean_path(&joined);
    }
    text.to_owned()
}

pub(crate) fn clean_path(path: &str) -> String {
    let mut clean = PathBuf::new();
    for part in Path::new(path).components() {
        if part == Component::ParentDir {
            match clean.components().next_back() {
                Some(Component::Normal(_)) => {
                    clean.pop();
                }
                Some(Component::RootDir) => {}
                _ => clean.push(part),
            }
        } else if part != Component::CurDir {
            clean.push(part);
        }
    }
    if clean.as_os_str().is_empty() {
        return ".".into();
    }
    clean.to_string_lossy().into_owned()
}

async fn command(name: &str, args: &[&str], seconds: u64) -> Result<String, String> {
    let output = timeout(
        Duration::from_secs(seconds),
        Command::new(name).args(args).kill_on_drop(true).output(),
    )
    .await
    .map_err(|_| "signal: killed".to_owned())?
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("exec: {name:?}: executable file not found in $PATH")
        } else {
            error.to_string()
        }
    })?;
    if !output.status.success() {
        return Err(output.status.to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn git(path: &str, args: &[&str]) -> String {
    let mut command_args = vec!["-C", path, "-c", "core.fsmonitor=false"];
    command_args.extend_from_slice(args);
    command("git", &command_args, 5).await.unwrap_or_default()
}

async fn repository(path: &str) -> Option<(Node, String)> {
    let commit = git(path, &["rev-parse", "--short", "HEAD"]).await;
    if commit.is_empty() {
        return None;
    }
    let branch = git(path, &["rev-parse", "--abbrev-ref", "HEAD"]).await;
    let status = git(path, &["status", "--porcelain"]).await;
    let short_hash = hex(&Sha256::digest(path.as_bytes()));
    let base = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or("/");
    let mut node = Node {
        id: format!("repo:{}", &short_hash[..12]),
        title: base.into(),
        subtitle: format!("{branch} at {commit}"),
        kind: "repo".into(),
        symbol: "folder".into(),
        parent: "device:server".into(),
        details: vec![
            detail("Path", path),
            detail("Branch", branch),
            detail("Commit", commit),
        ],
        ..Node::default()
    };
    let subject = git(path, &["log", "-1", "--format=%s"]).await;
    if !subject.is_empty() {
        node.details.push(detail("Latest", subject));
    }
    if !status.is_empty() {
        let changed = status.lines().count();
        node.blocks.push(Block {
            kind: "badge".into(),
            text: plural(changed, "change"),
            tint: "orange".into(),
            ..Block::default()
        });
        node.details
            .push(detail("Uncommitted", plural(changed, "file")));
    }
    let counts = git(
        path,
        &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"],
    )
    .await;
    let counts: Vec<_> = counts.split_whitespace().collect();
    if let [behind, ahead] = counts.as_slice() {
        for (count, label) in [(behind, "behind"), (ahead, "ahead")] {
            if let Ok(value) = count.parse::<i64>()
                && value > 0
            {
                node.blocks.push(Block {
                    kind: "badge".into(),
                    text: format!("{value} {label}"),
                    ..Block::default()
                });
            }
        }
    }
    let remote = git(path, &["remote", "get-url", "origin"]).await;
    let slug = REMOTE
        .captures(&remote)
        .map_or_else(String::new, |found| found[1].to_owned());
    Some((node, slug))
}

fn detail(label: &str, value: impl Into<String>) -> Detail {
    Detail {
        label: label.into(),
        value: value.into(),
    }
}

fn plural(count: usize, word: &str) -> String {
    if count == 1 {
        return format!("1 {word}");
    }
    format!("{count} {word}s")
}

object!(Pull {
    number: i64 => "number",
    title: String => "title",
    branch: String => "headRefName",
    draft: bool => "isDraft",
});

object!(Run {
    id: i64 => "databaseId",
    name: String => "name",
    status: String => "status",
    conclusion: String => "conclusion",
    branch: String => "headBranch",
});

async fn hosted(slug: &str) -> Vec<Node> {
    let root = format!("github:{slug}");
    let mut nodes = vec![Node {
        id: root.clone(),
        title: slug.into(),
        kind: "github".into(),
        symbol: "arrow.triangle.branch".into(),
        ..Node::default()
    }];
    let pulls = read_hosted::<Pull>(slug, "pr", "number,title,headRefName,isDraft").await;
    for pull in pulls {
        nodes.push(Node {
            id: format!("{root}#{}", pull.number),
            parent: root.clone(),
            title: pull.title,
            subtitle: format!("Pull request {}", pull.number),
            kind: "pull".into(),
            symbol: "arrow.triangle.pull".into(),
            state: if pull.draft { "idle" } else { "working" }.into(),
            details: vec![detail("Branch", pull.branch)],
            ..Node::default()
        });
    }
    let runs =
        read_hosted::<Run>(slug, "run", "databaseId,name,status,conclusion,headBranch").await;
    for run in runs {
        let state = match (run.status.as_str(), run.conclusion.as_str()) {
            ("completed", "success") => "done",
            ("completed", "cancelled" | "skipped") => "idle",
            ("completed", _) => "failed",
            _ => "working",
        };
        nodes.push(Node {
            id: format!("{root}/run/{}", run.id),
            parent: root.clone(),
            title: run.name,
            subtitle: run.branch,
            kind: "check".into(),
            symbol: "checkmark.circle".into(),
            state: state.into(),
            ..Node::default()
        });
    }
    nodes
}

async fn read_hosted<T: serde::de::DeserializeOwned>(
    slug: &str,
    subject: &str,
    fields: &str,
) -> Vec<T> {
    match command(
        "gh",
        &[
            subject, "list", "--repo", slug, "--limit", "5", "--json", fields,
        ],
        15,
    )
    .await
    {
        Ok(result) => serde_json::from_str(&result).unwrap_or_default(),
        Err(error) => {
            log(
                "WARN",
                "read GitHub",
                &[("repository", slug), ("error", &error)],
            );
            Vec::new()
        }
    }
}
