use crate::{JournalError, Message, Part, Run, Store, Work, clock, journal, runs};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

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
    /// Saves a user-created direct bot with an unused ID and no initial task or section.
    /// The caller supplies the complete runtime definition; this queues its hidden introduction.
    pub fn create_definition(
        &mut self,
        mut agent: Agent,
        definition: &str,
    ) -> Result<(), JournalError> {
        serde_json::from_str::<&RawValue>(definition).map_err(JournalError::Decode)?;
        agent.active = false;
        if agent.avatar.is_none() {
            agent.avatar = profile_avatar(definition);
        }
        let data = journal::encoded(&agent)?;
        let id = &agent.id;
        let tx = self.0.transaction()?;
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM deleted_agents WHERE id=?)",
            [id],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(rusqlite::Error::QueryReturnedNoRows.into());
        }
        tx.execute(
            "INSERT INTO agents(id,data) VALUES(?,?)",
            params![id, data],
        )?;
        tx.execute(
            "INSERT INTO threads(id,agent_id) VALUES(?1,?1)",
            [id],
        )?;
        tx.execute(
            "INSERT INTO thread_members(thread_id,agent_id,position) VALUES(?1,?1,0)",
            [id],
        )?;
        tx.execute(
            "INSERT INTO agent_definitions(agent_id,data) VALUES(?,?)",
            params![id, definition],
        )?;
        tx.execute(
            "UPDATE threads SET section_id=NULL,
             section_order=(SELECT COALESCE(max(section_order)+1,0) FROM threads WHERE section_id IS NULL)
             WHERE id=?",
            [id],
        )?;
        queue_intro(&tx, id)?;
        publish_placement(&tx, id)?;
        tx.commit()?;
        self.2.jobs.notify(id);
        self.2.events.notify(id);
        self.2.events.notify("");
        Ok(())
    }

    pub fn agent_model(&self, id: &str) -> Result<Agent, JournalError> {
        let data: String = self.0.query_row(
            "SELECT data FROM agent_definitions WHERE agent_id=?",
            [id],
            |row| row.get(0),
        )?;
        #[derive(Deserialize)]
        struct Definition {
            agent: Agent,
        }
        let definition: Definition = serde_json::from_str(&data).map_err(JournalError::Decode)?;
        if definition.agent.id != id {
            return Err(rusqlite::Error::InvalidQuery.into());
        }
        Ok(definition.agent)
    }

    pub fn agents(&self) -> Result<Vec<Agent>, JournalError> {
        let mut rows = self.0.prepare(
            "SELECT data FROM agents ORDER BY CASE id WHEN 'assistant' THEN 0 ELSE 1 END,id",
        )?;
        rows.query_map([], |row| row.get::<_, String>(0))?
            .map(|data| serde_json::from_str(&data?).map_err(JournalError::Decode))
            .collect()
    }
}

const INTRO: &str = concat!(
    "You were just created. The user created you. Write your first message to the user, drawing on your role and instructions and any memory about the user above. ",
    "If no role or purpose has been established, greet briefly and ask what the user would like your role to be; do not invent a role or list assumed responsibilities. ",
    "Otherwise, if something specific clearly needs doing, say what you will do or ask the one question that unblocks it; otherwise greet briefly in line with your established role. ",
    "Keep it to one to three short sentences. Use ask_user only when a few concrete options would help the user choose. Do not start the work yet.",
);

fn queue_intro(tx: &Transaction<'_>, id: &str) -> Result<(), JournalError> {
    let job = format!("created:{id}");
    let work = Work {
        trigger: "created".into(),
        message: Message {
            id: job.clone(),
            thread_id: id.into(),
            role: "user".into(),
            parts: Some(vec![Part {
                kind: "text".into(),
                text: Some(INTRO.into()),
                ..Default::default()
            }]),
            created_at: clock::utc(tx)?,
            ..Default::default()
        },
        ..Default::default()
    };
    tx.execute(
        "INSERT INTO jobs(id,thread_id,request,input,state,delivery,enqueued_seq)
         VALUES(?1,?2,'{}',?3,'queued','queue',
                (SELECT COALESCE(max(enqueued_seq),0)+1 FROM jobs WHERE thread_id=?2))",
        params![job, id, journal::encoded(&work)?],
    )?;

    let mut run = runs::new_run(tx, &job, id, id, "created")?;
    // The job ID is unique, but Go's journal also checks for an orphaned run.
    if let Some(data) = tx
        .query_row("SELECT data FROM runs WHERE id=?", [&run.id], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
    {
        let previous: Run = serde_json::from_str(&data).map_err(JournalError::Decode)?;
        if previous.conversation_id != id || previous.agent_id != id {
            return Err(JournalError::InvalidRun);
        }
        if runs::terminal(&previous.status) {
            return Err(JournalError::ReopenRun);
        }
    }
    run.updated_at = clock::utc(tx)?;
    run.seq = journal::next_seq(tx, id)?;
    runs::put_run(tx, &run, &journal::encoded(&run)?)?;
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Event<'a> {
        seq: i64,
        #[serde(rename = "conversationID")]
        conversation_id: &'a str,
        #[serde(rename = "type")]
        kind: &'static str,
        #[serde(rename = "agentID")]
        agent_id: &'a str,
        created_at: &'a str,
        #[serde(rename = "runID")]
        run_id: &'a str,
        run: &'a Run,
    }
    let event = Event {
        seq: run.seq,
        conversation_id: id,
        kind: "run.start",
        agent_id: id,
        created_at: &run.updated_at,
        run_id: &run.id,
        run: &run,
    };
    tx.execute(
        "INSERT INTO events(thread_id,seq,data) VALUES(?,?,?)",
        params![id, run.seq, journal::encoded(&event)?],
    )?;
    Ok(())
}

fn publish_placement(tx: &Transaction<'_>, id: &str) -> Result<(), JournalError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Section {
        id: String,
        name: String,
        order: f64,
        collapsed: bool,
        created_at: String,
        updated_at: String,
        chat_count: i64,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Placement<'a> {
        #[serde(rename = "threadID")]
        thread_id: &'a str,
        pinned: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        pin_order: Option<f64>,
        section_order: f64,
    }
    let placement = tx.query_row(
        "SELECT pinned,pin_order,section_order FROM threads WHERE id=?",
        [id],
        |row| {
            Ok(Placement {
                thread_id: id,
                pinned: row.get(0)?,
                pin_order: row.get(1)?,
                section_order: row.get(2)?,
            })
        },
    )?;
    let mut query = tx.prepare(
        "SELECT s.id,s.name,s.position,s.collapsed,s.created_at,s.updated_at,
                (SELECT count(*) FROM threads t WHERE t.pinned=0
                 AND (t.section_id=s.id OR (s.id='__unassigned__' AND t.section_id IS NULL)))
         FROM sections s ORDER BY s.position,s.id",
    )?;
    let sections = query
        .query_map([], |row| {
            Ok(Section {
                id: row.get(0)?,
                name: row.get(1)?,
                order: row.get(2)?,
                collapsed: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
                chat_count: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let created_at = clock::utc(tx)?;
    let now =
        time::OffsetDateTime::parse(&created_at, &time::format_description::well_known::Rfc3339)
            .map_err(|_| JournalError::Encode)?;
    let at = (now.unix_timestamp_nanos() / 1_000_000) as i64;
    let seq = tx.query_row(
        "INSERT INTO sidebar_events(actor_id,at,data) VALUES('',?,'') RETURNING seq",
        [at],
        |row| row.get::<_, i64>(0),
    )?;
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Event<'a> {
        seq: i64,
        #[serde(rename = "type")]
        kind: &'static str,
        sections: Vec<Section>,
        #[serde(rename = "changedThreadIDs")]
        changed_thread_ids: [&'a str; 1],
        placements: [Placement<'a>; 1],
        created_at: String,
    }
    let event = Event {
        seq,
        kind: "sidebar.updated",
        sections,
        changed_thread_ids: [id],
        placements: [placement],
        created_at,
    };
    tx.execute(
        "UPDATE sidebar_events SET data=? WHERE seq=?",
        params![journal::encoded(&event)?, seq],
    )?;
    Ok(())
}

fn profile_avatar(definition: &str) -> Option<Value> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Profile {
        avatar_shape: Option<String>,
        avatar_color: Option<String>,
    }
    let profile: Profile = serde_json::from_str(definition).ok()?;
    let shape = profile.avatar_shape.unwrap_or_default().to_lowercase();
    let color = profile.avatar_color.unwrap_or_default().to_lowercase();
    let shape = match shape.trim() {
        "blob" => Some("cercle"),
        "teardrop" => Some("goutte"),
        "hex" => Some("hexagone"),
        "cloud" => Some("nuage"),
        shape @ ("square" | "sparkle" | "clover" | "heart" | "flower" | "tablet" | "wedge"
        | "house" | "star") => Some(shape),
        _ => None,
    };
    let color = match color.trim() {
        color @ ("violet" | "orange") => Some(color),
        "cyan" => Some("turquoise"),
        "magenta" => Some("rose"),
        "yellow" => Some("ambre"),
        "blue" => Some("bleu"),
        "black" => Some("encre"),
        "brown" => Some("brun"),
        "red" => Some("rouge"),
        "green" => Some("vert"),
        "gray" => Some("gris"),
        _ => None,
    };
    (shape.is_some() || color.is_some()).then(|| {
        json!({
            "shape": shape.unwrap_or("cercle"),
            "color": color.unwrap_or("encre"),
            "expression": "neutre",
            "followCursor": true,
            "animates": true,
            "playSequence": false,
            "blocks": [],
        })
    })
}

impl Agent {
    /// Returns the model pinned in a Go agent definition with both policies off.
    pub fn pinned_model(&self) -> Option<(&str, &str)> {
        (!self.provider.is_empty()
            && !self.model.is_empty()
            && self.reasoning == "off"
            && self
                .fallback
                .as_ref()
                .and_then(|fallback| fallback["mode"].as_str())
                == Some("off"))
        .then_some((&self.provider, &self.model))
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
