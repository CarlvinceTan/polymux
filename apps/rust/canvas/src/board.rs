use crate::book::make_private_dir;
use crate::contract::{hex, json, object};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

object!(Point {
    x: i64 => "x",
    y: i64 => "y",
});

object!(Card {
    id: String => "id",
    title: String => "title",
    note: String => "note",
});

object!(Connection {
    id: String => "id",
    from: String => "from",
    to: String => "to",
    label: String => "label",
});

object!(Board {
    revision: i64 => "revision",
    cards: Option<Vec<Card>> => "cards" nullable,
    wires: Option<Vec<Connection>> => "wires" nullable,
    positions: Option<BTreeMap<String, Point>> => "positions" nullable,
});

impl Board {
    pub fn valid(&self) -> bool {
        let (Some(cards), Some(wires), Some(positions)) =
            (&self.cards, &self.wires, &self.positions)
        else {
            return false;
        };
        if cards.len() > 500 || wires.len() > 1000 || positions.len() > 2500 {
            return false;
        }
        let mut seen = HashSet::new();
        for card in cards {
            if !card.id.starts_with("card:")
                || card.id.len() > 100
                || !seen.insert(card.id.as_str())
                || card.title.trim().is_empty()
                || card.title.len() > 320
                || card.note.len() > 4096
            {
                return false;
            }
        }
        let board_id = |id: &str, seen: &HashSet<&str>| {
            !id.is_empty() && id.len() <= 300 && (!id.starts_with("card:") || seen.contains(id))
        };
        for wire in wires {
            if !wire.id.starts_with("wire:")
                || wire.id.len() > 100
                || !seen.insert(wire.id.as_str())
                || wire.from == wire.to
                || !board_id(&wire.from, &seen)
                || !board_id(&wire.to, &seen)
                || wire.label.len() > 320
            {
                return false;
            }
        }
        positions.iter().all(|(id, point)| {
            board_id(id, &seen)
                && (-100000..=100000).contains(&point.x)
                && (-100000..=100000).contains(&point.y)
        })
    }
}

#[derive(Debug)]
pub(crate) enum BoardResult {
    Current(Board),
    Conflict(Board),
    OpenError,
    SaveError,
}

pub(crate) struct Boards(pub PathBuf);

impl Boards {
    pub fn edit(&mut self, chat: &[u8], next: Option<Board>) -> BoardResult {
        let path = self.0.join(format!("{}.json", hex(&Sha256::digest(chat))));
        let empty = Board {
            cards: Some(Vec::new()),
            wires: Some(Vec::new()),
            positions: Some(BTreeMap::new()),
            ..Board::default()
        };
        let current = match fs::read(&path) {
            Ok(raw) => match serde_json::from_slice::<Board>(&raw) {
                Ok(mut board) => {
                    let fields: Option<BTreeMap<String, serde::de::IgnoredAny>> =
                        serde_json::from_slice(&raw).expect("deserialized board object");
                    let has = |name: &str| {
                        fields.as_ref().is_some_and(|fields| {
                            fields.keys().any(|key| key.eq_ignore_ascii_case(name))
                        })
                    };
                    if !has("cards") {
                        board.cards = empty.cards;
                    }
                    if !has("wires") {
                        board.wires = empty.wires;
                    }
                    if !has("positions") {
                        board.positions = empty.positions;
                    }
                    board
                }
                Err(_) => return BoardResult::OpenError,
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => empty,
            Err(_) => return BoardResult::OpenError,
        };
        let Some(mut next) = next else {
            return BoardResult::Current(current);
        };
        if next.revision != current.revision {
            return BoardResult::Conflict(current);
        }
        next.revision = next.revision.wrapping_add(1);
        let save = || -> io::Result<()> {
            make_private_dir(&self.0)?;
            let mut file = tempfile::Builder::new()
                .prefix(".board-")
                .tempfile_in(&self.0)?;
            writeln!(file, "{}", json(&next))?;
            file.persist(path)?;
            Ok(())
        };
        if save().is_err() {
            return BoardResult::SaveError;
        }
        BoardResult::Current(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board(revision: i64) -> Board {
        Board {
            revision,
            cards: Some(vec![Card {
                id: "card:test".into(),
                title: "Plan".into(),
                note: "Ship".into(),
            }]),
            wires: Some(vec![Connection {
                id: "wire:1".into(),
                from: "agent:a".into(),
                to: "card:test".into(),
                label: String::new(),
            }]),
            positions: Some(BTreeMap::from([(
                "card:test".into(),
                Point { x: -120, y: 20 },
            )])),
        }
    }

    #[test]
    fn edits_win_one_revision_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut boards = Boards(dir.path().to_path_buf());
        let BoardResult::Current(first) = boards.edit(b"", Some(board(0))) else {
            panic!("first save");
        };
        assert_eq!(first.revision, 1);
        let name = format!("{}.json", crate::contract::hex(&Sha256::digest(b"")));
        assert!(dir.path().join(&name).is_file());
        let BoardResult::Conflict(current) = boards.edit(b"", Some(board(0))) else {
            panic!("stale save");
        };
        assert_eq!(current.revision, 1);
        let BoardResult::Current(read) = boards.edit(b"", None) else {
            panic!("read");
        };
        assert_eq!(read, first);
        assert!(boards.edit(b"../other", None).revision() == 0);
    }

    trait Revision {
        fn revision(&self) -> i64;
    }

    impl Revision for BoardResult {
        fn revision(&self) -> i64 {
            match self {
                BoardResult::Current(board) | BoardResult::Conflict(board) => board.revision,
                BoardResult::OpenError | BoardResult::SaveError => -1,
            }
        }
    }

    #[test]
    fn invalid_boards_are_refused() {
        assert!(!Board::default().valid(), "missing lists");
        assert!(board(0).valid());
        let mut missing = board(0);
        missing.positions = None;
        assert!(!missing.valid());
        let mut bad_note = board(0);
        bad_note.cards.as_mut().unwrap()[0].note = "x".repeat(4097);
        assert!(!bad_note.valid());
        let mut bad_ref = board(0);
        bad_ref.wires.as_mut().unwrap()[0].to = "card:missing".into();
        assert!(!bad_ref.valid());
        let mut far = board(0);
        far.positions
            .as_mut()
            .unwrap()
            .get_mut("card:test")
            .unwrap()
            .x = 100001;
        assert!(!far.valid());
        let mut duplicate = board(0);
        duplicate.cards.as_mut().unwrap()[0].id = "card:same".into();
        duplicate.cards.as_mut().unwrap().push(Card {
            id: "card:same".into(),
            title: "Again".into(),
            note: String::new(),
        });
        assert!(!duplicate.valid());
    }

    #[test]
    fn missing_file_reads_empty() {
        let dir = tempfile::tempdir().unwrap();
        let mut boards = Boards(dir.path().to_path_buf());
        let BoardResult::Current(empty) = boards.edit(b"chat", None) else {
            panic!("read");
        };
        assert_eq!(empty.revision, 0);
        assert!(empty.cards.unwrap().is_empty());
        assert!(empty.wires.unwrap().is_empty());
        assert!(empty.positions.unwrap().is_empty());
    }
}
