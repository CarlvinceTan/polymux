//! Every chat's rules, saved whole to one file.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::sync::RwLock;

use crate::gopath;
use crate::json::{self, J};
use crate::rules::Rule;

type Chats = BTreeMap<String, Option<Vec<Rule>>>;

pub struct Book {
    path: PathBuf,
    chats: RwLock<Chats>,
}

impl Book {
    /// Opens the file, which may not exist yet. Rules that can't be read are an error.
    pub fn open(path: PathBuf) -> Result<Book, String> {
        let chats = match std::fs::read(&path) {
            Ok(data) => decode(&data)?,
            Err(error) if error.kind() == ErrorKind::NotFound => Chats::new(),
            Err(error) => return Err(format!("open {}: {error}", path.display())),
        };
        Ok(Book {
            path,
            chats: RwLock::new(chats),
        })
    }

    pub fn rules(&self, chat: &str) -> Vec<Rule> {
        let chats = self.chats.read().unwrap();
        chats.get(chat).cloned().flatten().unwrap_or_default()
    }

    /// Saves first, so a rule only binds once it would survive a restart.
    pub fn set(&self, chat: &str, rules: Vec<Rule>) -> Result<(), String> {
        let mut chats = self.chats.write().unwrap();
        let mut next = chats.clone();
        if rules.is_empty() {
            next.remove(chat);
        } else {
            next.insert(chat.to_string(), Some(rules));
        }
        self.save(&next).map_err(|error| error.to_string())?;
        *chats = next;
        Ok(())
    }

    fn save(&self, chats: &Chats) -> std::io::Result<()> {
        let data = json::indent(chats);
        let folder = gopath::dir(&self.path.to_string_lossy());
        let mut file = tempfile::Builder::new()
            .prefix("rules-")
            .tempfile_in(folder)?;
        file.write_all(data.as_bytes())?;
        file.persist(&self.path).map_err(|error| error.error)?;
        Ok(())
    }
}

fn decode(data: &[u8]) -> Result<Chats, String> {
    let value: J = serde_json::from_slice(data).map_err(|error| error.to_string())?;
    let mut chats = Chats::new();
    match value {
        J::Null => {}
        J::Obj(entries) => {
            for (name, list) in entries {
                let rules = match list {
                    J::Null => None,
                    other => Some(Rule::list_from_json(&other).map_err(|()| {
                        "json: cannot unmarshal into Go value of type []main.Rule".to_string()
                    })?),
                };
                chats.insert(name, rules);
            }
        }
        _ => {
            return Err(
                "json: cannot unmarshal into Go value of type map[string][]main.Rule".to_string(),
            );
        }
    }
    Ok(chats)
}
