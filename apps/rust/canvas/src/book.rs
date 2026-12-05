use crate::contract::{Graph, Node, Report, Wire, json, object};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

object!(SavedGraph {
    revision: i64 => "revision",
    nodes: Option<Vec<Node>> => "nodes" nullable,
    wires: Option<Vec<Wire>> => "wires" nullable,
});

pub(crate) struct Book {
    path: PathBuf,
    data: SavedGraph,
}

pub(crate) fn make_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

impl Book {
    pub fn open(path: PathBuf) -> Result<Self, String> {
        let data = match fs::read(&path) {
            Ok(bytes) => {
                let mut data: SavedGraph = serde_json::from_slice(&bytes).map_err(|error| {
                    let message = if error.is_eof() {
                        "unexpected end of JSON input".to_owned()
                    } else {
                        error.to_string()
                    };
                    message
                })?;
                let fields: Option<HashMap<String, serde::de::IgnoredAny>> =
                    serde_json::from_slice(&bytes).expect("deserialized graph object");
                if let Some(fields) = fields {
                    if !fields.keys().any(|key| key.eq_ignore_ascii_case("nodes")) {
                        data.nodes = Some(Vec::new());
                    }
                    if !fields.keys().any(|key| key.eq_ignore_ascii_case("wires")) {
                        data.wires = Some(Vec::new());
                    }
                } else {
                    data.nodes = Some(Vec::new());
                    data.wires = Some(Vec::new());
                }
                data
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => SavedGraph {
                nodes: Some(Vec::new()),
                wires: Some(Vec::new()),
                ..SavedGraph::default()
            },
            Err(error) => return Err(file_error("open", &path, error)),
        };
        Ok(Self { path, data })
    }

    pub fn graph(&mut self) -> Graph {
        self.expire();
        Graph {
            revision: self.data.revision,
            nodes: self.data.nodes.clone().unwrap_or_default(),
            wires: self.data.wires.clone().unwrap_or_default(),
        }
    }

    fn expire(&mut self) {
        let now = OffsetDateTime::now_utc();
        let stale = |stamp: &str| {
            OffsetDateTime::parse(stamp, &Rfc3339).is_ok_and(|at| now - at > Duration::days(7))
        };
        if let Some(nodes) = &mut self.data.nodes {
            nodes.retain(|node| !stale(&node.updated_at));
        }
        if let Some(wires) = &mut self.data.wires {
            wires.retain(|wire| !stale(&wire.updated_at));
        }
    }

    pub fn apply(&mut self, mut report: Report, agent: &str, chat: &str) -> Result<(), String> {
        let own_id = format!("agent:{agent}");
        let substitute = |id: &mut String| {
            if id == "me" && !agent.is_empty() {
                id.clone_from(&own_id);
            }
        };
        let now = OffsetDateTime::now_utc();
        let stamp = now.replace_nanosecond(0).unwrap().format(&Rfc3339).unwrap();
        for node in &mut report.nodes {
            substitute(&mut node.id);
            substitute(&mut node.parent);
            valid_node(node)?;
            node.updated_at.clone_from(&stamp);
            if !chat.is_empty() && node.chats.is_empty() {
                node.chats.push(chat.to_owned());
            }
        }
        for wire in &mut report.wires {
            substitute(&mut wire.from);
            substitute(&mut wire.to);
            if wire.from.is_empty()
                || wire.to.is_empty()
                || wire.id.len() > 128
                || wire.label.len() > 500
            {
                return Err("Each wire needs short from and to IDs.".into());
            }
            if wire.id.is_empty() {
                wire.id = format!("{}>{}", wire.from, wire.to);
            }
            wire.updated_at.clone_from(&stamp);
            if !chat.is_empty() && wire.chats.is_empty() {
                wire.chats.push(chat.to_owned());
            }
        }
        for id in &mut report.remove {
            substitute(id);
        }
        let remove: HashSet<_> = report.remove.iter().map(String::as_str).collect();
        replace(
            &mut self.data.nodes,
            report.nodes,
            &remove,
            |node| &node.id,
            2000,
        );
        replace(
            &mut self.data.wires,
            report.wires,
            &remove,
            |wire| &wire.id,
            4000,
        );
        self.data.revision = self.data.revision.wrapping_add(1);
        self.expire();
        self.save()
    }

    fn save(&self) -> Result<(), String> {
        let dir = self
            .path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        make_private_dir(dir).map_err(|error| file_error("mkdir", dir, error))?;
        let temporary = self.path.with_file_name("reports.json.tmp");
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|error| file_error("open", &temporary, error))?
            .write_all(json(&self.data).as_bytes())
            .map_err(|error| file_error("write", &temporary, error))?;
        fs::rename(&temporary, &self.path).map_err(|error| {
            format!(
                "rename {} {}: {}",
                temporary.display(),
                self.path.display(),
                os_error(error)
            )
        })
    }
}

pub(crate) fn os_error(error: io::Error) -> String {
    let text = error.to_string();
    let text = text
        .split_once(" (os error ")
        .map_or(text.as_str(), |(text, _)| text);
    text.chars().next().map_or(String::new(), |first| {
        format!(
            "{}{}",
            first.to_ascii_lowercase(),
            &text[first.len_utf8()..]
        )
    })
}

fn file_error(operation: &str, path: &Path, error: io::Error) -> String {
    format!("{operation} {}: {}", path.display(), os_error(error))
}

fn replace<T>(
    stored: &mut Option<Vec<T>>,
    incoming: Vec<T>,
    remove: &HashSet<&str>,
    id: impl Fn(&T) -> &str,
    limit: usize,
) {
    if let Some(items) = stored {
        items.retain(|item| !remove.contains(id(item)));
    }
    if !incoming.is_empty() {
        let items = stored.get_or_insert_with(Vec::new);
        for item in incoming {
            if let Some(index) = items.iter().position(|existing| id(existing) == id(&item)) {
                items[index] = item;
            } else {
                items.push(item);
            }
        }
    }
    if let Some(items) = stored {
        let excess = items.len().saturating_sub(limit);
        items.drain(..excess);
    }
}

fn valid_node(node: &Node) -> Result<(), String> {
    let id = &node.id;
    if id.is_empty() || id.len() > 128 {
        return Err("Each node needs a short ID.".into());
    }
    if node.title.is_empty()
        || node.title.len() > 500
        || node.subtitle.len() > 500
        || node.preview.len() > 500
    {
        return Err(format!("Node {id} needs a short title."));
    }
    if node.parent == *id {
        return Err(format!("Node {id} can't be its own parent."));
    }
    if node.blocks.len() > 8
        || node.details.len() > 24
        || node.blocks.iter().any(|block| block.text.len() > 500)
        || node
            .details
            .iter()
            .any(|detail| detail.label.len() > 500 || detail.value.len() > 500)
    {
        return Err(format!("Node {id} has too much content."));
    }
    Ok(())
}

pub(crate) fn for_chat(graph: Graph, chat: &str) -> Graph {
    if chat.is_empty() {
        return graph;
    }
    let contains = |chats: &[String]| chats.iter().any(|tag| tag == chat);
    let allowed = |chats: &[String]| chats.is_empty() || contains(chats);
    let mut visible = HashSet::new();
    let mut parents = HashMap::new();
    for node in &graph.nodes {
        if allowed(&node.chats) {
            parents.insert(node.id.clone(), node.parent.clone());
        }
        if contains(&node.chats) {
            visible.insert(node.id.clone());
        }
    }
    for wire in &graph.wires {
        if contains(&wire.chats) {
            visible.insert(wire.from.clone());
            visible.insert(wire.to.clone());
        }
    }
    for id in visible.iter().cloned().collect::<Vec<_>>() {
        let mut next = parents.get(&id).cloned();
        while let Some(parent) = next {
            if parent.is_empty()
                || !parents.contains_key(&parent)
                || !visible.insert(parent.clone())
            {
                break;
            }
            next = parents.get(&parent).cloned();
        }
    }
    let mut nodes = Vec::new();
    for node in &graph.nodes {
        if visible.contains(&node.id) && allowed(&node.chats) {
            nodes.push(node.clone());
        } else {
            visible.remove(&node.id);
        }
    }
    let wires = graph
        .wires
        .into_iter()
        .filter(|wire| {
            visible.contains(&wire.from) && visible.contains(&wire.to) && allowed(&wire.chats)
        })
        .collect();
    Graph {
        revision: graph.revision,
        nodes,
        wires,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{Block, Detail};

    fn book() -> (Book, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let book = Book::open(dir.path().join("reports.json")).unwrap();
        (book, dir)
    }

    #[test]
    fn apply_tags_reports_and_names_me() {
        let (mut book, _dir) = book();
        book.apply(
            Report {
                nodes: vec![
                    Node {
                        id: "me".into(),
                        title: "Myself".into(),
                        ..Node::default()
                    },
                    Node {
                        id: "child".into(),
                        title: "Child".into(),
                        parent: "me".into(),
                        ..Node::default()
                    },
                ],
                wires: vec![Wire {
                    from: "me".into(),
                    to: "child".into(),
                    ..Wire::default()
                }],
                remove: Vec::new(),
            },
            "linus",
            "chat-1",
        )
        .unwrap();
        let graph = book.graph();
        assert_eq!(graph.revision, 1);
        assert_eq!(graph.nodes[0].id, "agent:linus");
        assert_eq!(graph.nodes[1].parent, "agent:linus");
        assert_eq!(graph.nodes[0].chats, ["chat-1"]);
        assert_eq!(graph.wires[0].id, "agent:linus>child");
        assert_eq!(graph.wires[0].chats, ["chat-1"]);
        assert!(graph.nodes[0].updated_at.ends_with('Z'));
        assert_eq!(graph.nodes[0].updated_at.len(), 20);
    }

    #[test]
    fn bad_reports_change_nothing() {
        let (mut book, _dir) = book();
        let before = book.graph();
        let error = book
            .apply(
                Report {
                    nodes: vec![
                        Node {
                            id: "ok".into(),
                            title: "Ok".into(),
                            ..Node::default()
                        },
                        Node {
                            id: "loop".into(),
                            title: "Loop".into(),
                            parent: "loop".into(),
                            ..Node::default()
                        },
                    ],
                    ..Report::default()
                },
                "",
                "",
            )
            .unwrap_err();
        assert_eq!(error, "Node loop can't be its own parent.");
        assert_eq!(book.graph(), before);

        let error = book
            .apply(
                Report {
                    wires: vec![Wire {
                        from: "a".into(),
                        ..Wire::default()
                    }],
                    ..Report::default()
                },
                "",
                "",
            )
            .unwrap_err();
        assert_eq!(error, "Each wire needs short from and to IDs.");
    }

    #[test]
    fn remove_forgets_nodes_and_wires() {
        let (mut book, _dir) = book();
        book.apply(
            Report {
                nodes: vec![
                    Node {
                        id: "a".into(),
                        title: "A".into(),
                        ..Node::default()
                    },
                    Node {
                        id: "b".into(),
                        title: "B".into(),
                        ..Node::default()
                    },
                ],
                wires: vec![Wire {
                    id: "a>b".into(),
                    from: "a".into(),
                    to: "b".into(),
                    ..Wire::default()
                }],
                ..Report::default()
            },
            "",
            "",
        )
        .unwrap();
        book.apply(
            Report {
                remove: vec!["a".into(), "a>b".into()],
                ..Report::default()
            },
            "",
            "",
        )
        .unwrap();
        let graph = book.graph();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].id, "b");
        assert!(graph.wires.is_empty());
        assert_eq!(graph.revision, 2);
    }

    #[test]
    fn replacement_keeps_position_and_limits_apply() {
        let (mut book, _dir) = book();
        book.apply(
            Report {
                nodes: vec![Node {
                    id: "a".into(),
                    title: "A".into(),
                    ..Node::default()
                }],
                ..Report::default()
            },
            "",
            "",
        )
        .unwrap();
        book.apply(
            Report {
                nodes: vec![Node {
                    id: "a".into(),
                    title: "A2".into(),
                    blocks: vec![Block {
                        kind: "text".into(),
                        text: "x".into(),
                        ..Block::default()
                    }],
                    details: vec![Detail {
                        label: "l".into(),
                        value: "v".into(),
                    }],
                    ..Node::default()
                }],
                ..Report::default()
            },
            "",
            "",
        )
        .unwrap();
        let graph = book.graph();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].title, "A2");

        let many = Report {
            nodes: (0..2005)
                .map(|index| Node {
                    id: format!("n{index}"),
                    title: "N".into(),
                    ..Node::default()
                })
                .collect(),
            ..Report::default()
        };
        book.apply(many, "", "").unwrap();
        assert_eq!(book.graph().nodes.len(), 2000);
    }

    #[test]
    fn old_reports_expire() {
        let mut book = Book {
            path: std::path::PathBuf::new(),
            data: SavedGraph {
                revision: 0,
                nodes: Some(vec![
                    Node {
                        id: "old".into(),
                        title: "Old".into(),
                        updated_at: old_stamp(8),
                        ..Node::default()
                    },
                    Node {
                        id: "new".into(),
                        title: "New".into(),
                        updated_at: old_stamp(0),
                        ..Node::default()
                    },
                ]),
                wires: Some(vec![Wire {
                    id: "old>new".into(),
                    from: "old".into(),
                    to: "new".into(),
                    updated_at: old_stamp(8),
                    ..Wire::default()
                }]),
            },
        };
        let graph = book.graph();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].id, "new");
        assert!(graph.wires.is_empty());
        assert_eq!(book.data.nodes.as_ref().unwrap().len(), 1, "expiry is kept");
    }

    fn old_stamp(days: i64) -> String {
        let at = time::OffsetDateTime::now_utc() - Duration::days(days);
        at.format(&Rfc3339).unwrap()
    }

    #[test]
    fn chat_scope_keeps_parents_and_whole_wires() {
        let node = |id: &str, parent: &str, chats: &[&str]| Node {
            id: id.into(),
            title: id.into(),
            parent: parent.into(),
            chats: chats.iter().map(|chat| chat.to_string()).collect(),
            ..Node::default()
        };
        let graph = Graph {
            revision: 4,
            nodes: vec![
                node("root", "", &[]),
                node("one", "root", &["c1"]),
                node("two", "root", &["c2"]),
                node("hidden", "one", &["c2"]),
            ],
            wires: vec![
                Wire {
                    id: "one>two".into(),
                    from: "one".into(),
                    to: "two".into(),
                    chats: vec!["c1".into()],
                    ..Wire::default()
                },
                Wire {
                    id: "two>hidden".into(),
                    from: "two".into(),
                    to: "hidden".into(),
                    chats: vec!["c2".into()],
                    ..Wire::default()
                },
            ],
        };
        let scoped = for_chat(graph, "c1");
        assert_eq!(scoped.revision, 4);
        let ids: Vec<_> = scoped.nodes.iter().map(|node| node.id.as_str()).collect();
        // A wire only pulls in an endpoint that its chat may also see.
        assert_eq!(ids, ["root", "one"]);
        assert!(scoped.wires.is_empty());
    }
}
