use crate::{JournalError, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Agent {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) role: String,
    model: String,
    active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    avatar: Option<Value>,
    #[serde(skip_serializing_if = "String::is_empty")]
    provider: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    reasoning: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<Value>,
    #[serde(skip_serializing_if = "String::is_empty")]
    created_by: String,
}

impl Store {
    pub fn agents(&self) -> Result<Vec<Agent>, JournalError> {
        let mut rows = self.0.prepare(
            "SELECT data FROM agents ORDER BY CASE id WHEN 'assistant' THEN 0 ELSE 1 END,id",
        )?;
        rows.query_map([], |row| row.get::<_, String>(0))?
            .map(|data| serde_json::from_str(&data?).map_err(JournalError::Decode))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_assistant_first_and_projects_public_agent_fields() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute("CREATE TABLE agents(id TEXT PRIMARY KEY,data TEXT)", [])
            .unwrap();
        let store = Store::new(db);
        assert!(store.agents().unwrap().is_empty());
        for id in ["zzz", "aaa", "assistant"] {
            let data = serde_json::json!({"id": id, "name": id, "internal": "not public"});
            store
                .0
                .execute("INSERT INTO agents VALUES(?,?)", (id, data.to_string()))
                .unwrap();
        }
        let list = serde_json::to_value(store.agents().unwrap()).unwrap();
        assert_eq!(
            list[0],
            serde_json::json!({
                "id": "assistant", "name": "assistant", "role": "", "model": "", "active": false
            })
        );
        assert_eq!(list[1]["id"], "aaa");
        assert_eq!(list[2]["id"], "zzz");
    }
}
