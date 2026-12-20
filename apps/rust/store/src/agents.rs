use crate::{JournalError, Message, Part, Run, Store, Work, clock, journal, runs};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Value, value::RawValue};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Agent {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) role: String,
    model: String,
    active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    avatar: Option<Avatar>,
    #[serde(skip_serializing_if = "String::is_empty")]
    provider: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    reasoning: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<Fallback>,
    #[serde(skip_serializing_if = "String::is_empty")]
    created_by: String,
}

impl Agent {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn role(&self) -> &str {
        &self.role
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn avatar(&self) -> Option<&Avatar> {
        self.avatar.as_ref()
    }
}

#[derive(Serialize)]
pub struct AgentProfile {
    pub agent: Agent,
    pub prompt: String,
}

/// A stored agent definition as a turn reads it.
#[derive(Clone)]
pub struct StoredDefinition {
    pub agent: Agent,
    pub prompt: String,
    pub tools: Vec<String>,
    /// Go's `Definition.Skills`: absolute paths to configured integration skills.
    pub skills: Vec<String>,
    /// Go's `Definition.Workspace`: an absolute git repository a turn works in.
    pub workspace: String,
}

impl StoredDefinition {
    /// A definition for a bot whose stored document does not exist yet.
    pub fn for_agent(agent: Agent, tools: &[&str]) -> Self {
        Self {
            agent,
            prompt: String::new(),
            tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
            skills: Vec::new(),
            workspace: String::new(),
        }
    }
}

/// Go's `actor.revision`: how many times an edit changed what an open session was built
/// from, since the server started. A session opened at one revision is reopened at another,
/// even when the edits since have restored its old values.
static REVISIONS: std::sync::Mutex<Option<std::collections::HashMap<String, u64>>> =
    std::sync::Mutex::new(None);

pub fn session_revision(agent: &str) -> u64 {
    REVISIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .and_then(|revisions| revisions.get(agent).copied())
        .unwrap_or_default()
}

fn revised(agent: &str) {
    *REVISIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_or_insert_default()
        .entry(agent.to_owned())
        .or_default() += 1;
}

/// What Go's `editAgent` compares to bump the revision: everything but the avatar.
fn profile_key(definition: &Definition) -> String {
    serde_json::json!([
        definition.agent.name,
        definition.agent.role,
        definition.agent.model,
        definition.agent.provider,
        definition.agent.reasoning,
        definition.agent.fallback,
        definition.prompt,
        definition.delegation_disabled,
        definition.workspace,
    ])
    .to_string()
}

/// What Go's `configureAgent` compares: the configuration the app shows.
fn configuration_key(definition: &Definition) -> String {
    serde_json::json!([definition.workspace, definition.tools, definition.skills]).to_string()
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Avatar {
    pub shape: String,
    pub color: String,
    pub expression: String,
    pub follow_cursor: bool,
    pub animates: bool,
    pub play_sequence: bool,
    pub blocks: Option<Vec<AnimationBlock>>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct AnimationBlock {
    pub id: String,
    pub state: String,
    #[serde(serialize_with = "duration_json")]
    pub duration: f64,
}

/// Go's defaultAvatar: the fourteen-block sequence on reserved identifiers.
pub fn default_avatar() -> Avatar {
    const STATES: [(&str, f64); 14] = [
        ("idle", 2.4),
        ("thinking", 2.6),
        ("wink", 1.6),
        ("wide", 1.8),
        ("alert", 2.4),
        ("notify", 2.2),
        ("exclaim", 2.0),
        ("sleep", 2.4),
        ("egg", 1.8),
        ("hexagon", 1.6),
        ("play", 2.0),
        ("orbit", 3.4),
        ("burst", 2.6),
        ("comet", 2.4),
    ];
    Avatar {
        shape: "cercle".into(),
        color: "encre".into(),
        expression: "neutre".into(),
        follow_cursor: true,
        animates: true,
        play_sequence: false,
        blocks: Some(
            STATES
                .iter()
                .enumerate()
                .map(|(index, (state, duration))| AnimationBlock {
                    id: format!("00000000-0000-4000-8000-{:012}", index + 1),
                    state: (*state).into(),
                    duration: *duration,
                })
                .collect(),
        ),
    }
}

fn duration_json<S: Serializer>(duration: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    RawValue::from_string(float_text(*duration))
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

/// Go's JSON float notation: fixed within readable range, whole fractions trimmed.
pub fn float_text(duration: f64) -> String {
    // Go's JSON encoder uses fixed notation in this range and trims a whole number's fraction.
    let magnitude = duration.abs();
    if magnitude >= 1e21 {
        return format!("{duration:e}").replace('e', "e+");
    }
    if magnitude == 0.0 || magnitude >= 1e-6 {
        return duration.to_string();
    }
    format!("{duration:e}")
}

#[derive(Default, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Fallback {
    pub mode: String,
    pub models: Option<Vec<FallbackModel>>,
}

#[derive(Default, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct FallbackModel {
    pub provider: String,
    pub model: String,
    pub reasoning: String,
}

/// A validated `PATCH /agents/{id}` patch: only present fields are applied.
#[derive(Default)]
pub struct AgentEdit<'a> {
    pub name: Option<&'a str>,
    pub role: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub workspace: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub reasoning: Option<&'a str>,
    pub fallback: Option<Fallback>,
    pub avatar: Option<Avatar>,
    pub task_delegation: Option<bool>,
}

/// The validated pieces of a bot being created: Go's addAgent ladder has
/// already filled the defaults, so nothing here can still be rejected.
pub struct NewAgent {
    pub id: String,
    pub name: String,
    pub role: String,
    pub prompt: String,
    pub provider: String,
    pub model: String,
    pub reasoning: String,
    pub avatar: Avatar,
    /// The bot that asked for this one, as its id and name; none when the user did.
    pub creator: Option<(String, String)>,
}

/// Why Go's create route answers something other than 201.
#[derive(Debug)]
pub enum CreateError {
    /// The named section does not exist: Go's 404 section_not_found.
    SectionMissing,
    /// The identifier is a deleted agent's tombstone: Go's sql.ErrNoRows.
    Tombstone,
    Failed(JournalError),
}

impl From<JournalError> for CreateError {
    fn from(error: JournalError) -> Self {
        Self::Failed(error)
    }
}

impl From<rusqlite::Error> for CreateError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Failed(error.into())
    }
}

impl From<crate::sections::SidebarError> for CreateError {
    fn from(error: crate::sections::SidebarError) -> Self {
        use crate::sections::SidebarError;
        match error {
            SidebarError::Db(error) => Self::Failed(error.into()),
            // sidebar_commit can only otherwise fail to encode.
            _ => Self::Failed(JournalError::Encode),
        }
    }
}

// agentruntime.Definition as a stored document: the shape Go re-marshals
// after any edit, so field order and omission rules must match exactly.
#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Definition {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    delegation_disabled: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    devices: Vec<Device>,
    agent: Agent,
    prompt: String,
    tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    mcp: Vec<McpServer>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skills: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    workspace: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    workspace_set: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct Device {
    name: String,
    host: String,
}

// core.MCPServer: Go's omitempty drops nil and empty maps alike.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct McpServer {
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "absent_map")]
    pub env: Option<std::collections::BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "absent_map")]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub native_only: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

// absent_map mirrors Go's omitempty on a map field: nil and empty drop alike.
pub fn absent_map(map: &Option<std::collections::BTreeMap<String, String>>) -> bool {
    map.as_ref().is_none_or(|entries| entries.is_empty())
}

// absent_slice mirrors Go's omitempty on a slice field.
pub fn absent_slice(items: &Option<Vec<String>>) -> bool {
    items.as_ref().is_none_or(Vec::is_empty)
}

impl Store {
    /// Saves a user-created direct bot with an unused ID and no initial task or section.
    /// The caller supplies the complete runtime definition; this queues its hidden introduction.
    pub fn create_definition(
        &mut self,
        agent: Agent,
        definition: &str,
    ) -> Result<(), JournalError> {
        self.create_direct(agent, definition, false).map(|_| ())
    }

    /// Returns the owned first bot or an empty slot. Refuses unrelated profiles.
    pub fn first_bot(&self) -> Result<Option<String>, JournalError> {
        first_bot(&self.0)
    }

    /// Claims the first-bot slot in the same commit as its agent and queued intro.
    pub fn create_first_bot(
        &mut self,
        agent: Agent,
        definition: &str,
    ) -> Result<bool, JournalError> {
        self.create_direct(agent, definition, true)
    }

    fn create_direct(
        &mut self,
        mut agent: Agent,
        definition: &str,
        first: bool,
    ) -> Result<bool, JournalError> {
        serde_json::from_str::<&RawValue>(definition).map_err(JournalError::Decode)?;
        if first && definition_agent(definition)?.id != agent.id {
            return Err(rusqlite::Error::InvalidQuery.into());
        }
        agent.active = false;
        if agent.avatar.is_none() {
            agent.avatar = profile_avatar(definition);
        }
        let data = journal::encoded(&agent)?;
        let id = &agent.id;
        let tx = self.0.transaction()?;
        if first && first_bot(&tx)?.is_some() {
            return Ok(false);
        }
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM deleted_agents WHERE id=?)",
            [id],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(rusqlite::Error::QueryReturnedNoRows.into());
        }
        tx.execute("INSERT INTO agents(id,data) VALUES(?,?)", params![id, data])?;
        tx.execute("INSERT INTO threads(id,agent_id) VALUES(?1,?1)", [id])?;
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
        queue_intro(&tx, id, None)?;
        publish_placement(&tx, id)?;
        if first {
            tx.execute_batch(
                "CREATE TABLE rust_first_bot (
                    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                    agent_id TEXT NOT NULL
                 )",
            )?;
            tx.execute("INSERT INTO rust_first_bot VALUES(1,?)", [id])?;
        }
        tx.commit()?;
        self.2.jobs.notify(id);
        self.2.events.notify(id);
        self.2.events.notify("");
        Ok(true)
    }

    pub fn defined_agents(&self) -> rusqlite::Result<Vec<String>> {
        self.0
            .prepare("SELECT agent_id FROM agent_definitions ORDER BY agent_id")?
            .query_map([], |row| row.get(0))?
            .collect()
    }

    pub fn has_definition(&self, id: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_definitions WHERE agent_id=?)",
            [id],
            |row| row.get(0),
        )
    }

    pub fn agent_model(&self, id: &str) -> Result<Agent, JournalError> {
        self.read_agent(id, false)
    }

    /// Restricts foreground multi-bot workers to uncustomized, text-only definitions.
    pub fn text_agent(&self, id: &str) -> Result<Agent, JournalError> {
        self.read_agent(id, true)
    }

    fn read_agent(&self, id: &str, text_only: bool) -> Result<Agent, JournalError> {
        let data: String = self.0.query_row(
            "SELECT data FROM agent_definitions WHERE agent_id=?",
            [id],
            |row| row.get(0),
        )?;
        let agent = definition_agent(&data)?;
        if agent.id != id {
            return Err(rusqlite::Error::InvalidQuery.into());
        }
        if text_only {
            let value: Value = serde_json::from_str(&data).map_err(JournalError::Decode)?;
            if !agent.role.is_empty()
                || !value.as_object().is_some_and(|fields| {
                    fields.iter().all(|(key, value)| match key.as_str() {
                        "agent" => true,
                        "prompt" | "workspace" => value.is_null() || value.as_str() == Some(""),
                        "tools" | "skills" | "mcp" | "devices" => {
                            value.is_null() || value.as_array().is_some_and(Vec::is_empty)
                        }
                        "delegationDisabled" | "workspaceSet" => value.is_boolean(),
                        _ => false,
                    })
                })
            {
                return Err(rusqlite::Error::InvalidQuery.into());
            }
        }
        Ok(agent)
    }

    pub fn agents(&self) -> Result<Vec<Agent>, JournalError> {
        let mut rows = self.0.prepare(
            "SELECT data FROM agents ORDER BY CASE id WHEN 'assistant' THEN 0 ELSE 1 END,id",
        )?;
        rows.query_map([], |row| row.get::<_, String>(0))?
            .map(|data| serde_json::from_str(&data?).map_err(JournalError::Decode))
            .collect()
    }

    /// The Go server's startup reconcile over stored definitions: adopt the
    /// default avatar where one is missing, then register every definition's
    /// agent, direct thread and membership. The model fallback rewrite waits for
    /// the provider runtime port.
    pub fn adopt_agents(&mut self) -> Result<(), JournalError> {
        const DEFAULT_AVATAR: &str = r#"{"shape":"cercle","color":"encre","expression":"neutre","followCursor":true,"animates":true,"playSequence":false,"blocks":[{"id":"00000000-0000-4000-8000-000000000001","state":"idle","duration":2.4},{"id":"00000000-0000-4000-8000-000000000002","state":"thinking","duration":2.6},{"id":"00000000-0000-4000-8000-000000000003","state":"wink","duration":1.6},{"id":"00000000-0000-4000-8000-000000000004","state":"wide","duration":1.8},{"id":"00000000-0000-4000-8000-000000000005","state":"alert","duration":2.4},{"id":"00000000-0000-4000-8000-000000000006","state":"notify","duration":2.2},{"id":"00000000-0000-4000-8000-000000000007","state":"exclaim","duration":2},{"id":"00000000-0000-4000-8000-000000000008","state":"sleep","duration":2.4},{"id":"00000000-0000-4000-8000-000000000009","state":"egg","duration":1.8},{"id":"00000000-0000-4000-8000-000000000010","state":"hexagon","duration":1.6},{"id":"00000000-0000-4000-8000-000000000011","state":"play","duration":2},{"id":"00000000-0000-4000-8000-000000000012","state":"orbit","duration":3.4},{"id":"00000000-0000-4000-8000-000000000013","state":"burst","duration":2.6},{"id":"00000000-0000-4000-8000-000000000014","state":"comet","duration":2.4}]}"#;
        let stored: Vec<String> = self
            .0
            .prepare("SELECT data FROM agent_definitions ORDER BY agent_id")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        let tx = self.0.transaction()?;
        let mut agents: Vec<(String, String)> = Vec::with_capacity(stored.len());
        for data in stored {
            let id: Option<String> =
                tx.query_row("SELECT json_extract(?1,'$.agent.id')", [&data], |row| {
                    row.get(0)
                })?;
            let Some(id) = id.filter(|id| !id.is_empty() && !id.contains(['/', '\\', '.'])) else {
                return Err(JournalError::Conflict(
                    "invalid stored agent identifier".into(),
                ));
            };
            let missing: bool = tx.query_row(
                "SELECT json_extract(?1,'$.agent.avatar') IS NULL",
                [&data],
                |row| row.get(0),
            )?;
            let data = if missing {
                // Go's startup UpdateAvatar: the default lands on the stored
                // definition and the profile, not just the running actor.
                tx.execute(
                    "UPDATE agent_definitions SET data=json_set(data,'$.agent.avatar',json(?1)) WHERE agent_id=?2",
                    params![DEFAULT_AVATAR, id],
                )?;
                tx.query_row(
                    "SELECT data FROM agent_definitions WHERE agent_id=?1",
                    [&id],
                    |row| row.get::<_, String>(0),
                )?
            } else {
                data
            };
            agents.push((id, data));
        }
        for (id, data) in agents {
            let deleted: i64 = tx.query_row(
                "SELECT count(*) FROM deleted_agents WHERE id=?1",
                [&id],
                |row| row.get(0),
            )?;
            if deleted != 0 {
                continue;
            }
            // Go's Register marshals the agent struct, so the row re-reads in
            // Go's field order with Go's escapes.
            let text: String =
                tx.query_row("SELECT json_extract(?1,'$.agent')", [&data], |row| {
                    row.get(0)
                })?;
            let mut agent: Agent = serde_json::from_str(&text).map_err(JournalError::Decode)?;
            agent.active = false;
            let data = journal::encoded(&agent)?;
            tx.execute(
                "INSERT INTO agents(id,data) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
                params![id, data],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO threads(id,agent_id) VALUES(?1,?1)",
                [&id],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO thread_members(thread_id,agent_id,position) VALUES(?1,?1,0)",
                [&id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn profile(&self, id: &str) -> Result<Option<AgentProfile>, JournalError> {
        let Some((data, prompt)) = self
            .0
            .query_row(
                "SELECT a.data, json_extract(d.data, '$.prompt')
                 FROM agents a JOIN agent_definitions d ON d.agent_id=a.id WHERE a.id=?",
                [id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let agent = serde_json::from_str(&data).map_err(JournalError::Decode)?;
        Ok(Some(AgentProfile { agent, prompt }))
    }

    pub fn definition_data(&self, id: &str) -> Result<Option<String>, JournalError> {
        Ok(self
            .0
            .query_row(
                "SELECT data FROM agent_definitions WHERE agent_id=?",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// The stored definition a roster turn prompts from.
    pub fn stored_definition(&self, id: &str) -> Result<Option<StoredDefinition>, JournalError> {
        let data = self.definition_data(id)?;
        data.map(|data| {
            let mut definition: Definition =
                serde_json::from_str(&data).map_err(JournalError::Decode)?;
            if definition.agent.id.is_empty() {
                definition.agent.id = id.to_owned();
            }
            Ok(StoredDefinition {
                agent: definition.agent,
                prompt: definition.prompt,
                tools: definition.tools.unwrap_or_default(),
                skills: definition.skills,
                workspace: definition.workspace,
            })
        })
        .transpose()
    }

    /// Rewrites the stored profile of every agent `change` returns a new document
    /// for, all in one transaction (Go's `RemapProviders` shape).
    pub fn rewrite_agents(
        &mut self,
        change: impl Fn(&str) -> Option<String>,
    ) -> rusqlite::Result<()> {
        let tx = self.0.transaction()?;
        let rows = {
            let mut query = tx.prepare("SELECT id,data FROM agents")?;
            query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (id, data) in rows {
            if let Some(next) = change(&data) {
                tx.execute("UPDATE agents SET data=?1 WHERE id=?2", params![next, id])?;
            }
        }
        tx.commit()
    }

    /// Go's Store.ConfigureAgent: patches the stored definition in place and
    /// hands back the saved document; no definition row is no rows.
    pub fn configure_agent(
        &mut self,
        id: &str,
        workspace: Option<&str>,
        tools: Option<&[String]>,
        skills: Option<&[String]>,
    ) -> Result<Option<String>, JournalError> {
        let tx = self.0.transaction()?;
        let Some(opened) = tx
            .query_row(
                "SELECT data FROM agent_definitions WHERE agent_id=?",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let old_key = serde_json::from_str::<Definition>(&opened)
            .map(|definition| configuration_key(&definition))
            .ok();
        if let Some(workspace) = workspace {
            tx.execute(
                "UPDATE agent_definitions SET data=json_set(data,'$.workspace',?1,'$.workspaceSet',json('true')) WHERE agent_id=?2",
                params![workspace, id],
            )?;
        }
        if let Some(tools) = tools {
            let text = serde_json::to_string(tools).map_err(|_| JournalError::Encode)?;
            tx.execute(
                "UPDATE agent_definitions SET data=json_set(data,'$.tools',json(?1)) WHERE agent_id=?2",
                params![text, id],
            )?;
        }
        if let Some(skills) = skills {
            let text = serde_json::to_string(skills).map_err(|_| JournalError::Encode)?;
            tx.execute(
                "UPDATE agent_definitions SET data=json_set(data,'$.skills',json(?1)) WHERE agent_id=?2",
                params![text, id],
            )?;
        }
        let saved = tx.query_row(
            "SELECT data FROM agent_definitions WHERE agent_id=?",
            [id],
            |row| row.get::<_, String>(0),
        )?;
        tx.commit()?;
        let new_key = serde_json::from_str::<Definition>(&saved)
            .map(|definition| configuration_key(&definition))
            .ok();
        if old_key != new_key {
            revised(id);
        }
        Ok(Some(saved))
    }

    /// Go's Store.UpdateAvatar: rewrites the avatar on both documents and
    /// answers with the profile row as its stored JSON reads back.
    pub fn update_avatar(
        &mut self,
        id: &str,
        avatar: &str,
    ) -> Result<Option<String>, JournalError> {
        let tx = self.0.transaction()?;
        let Some(updated) = tx
            .query_row(
                "UPDATE agents SET data=json_set(data,'$.avatar',json(?1)) WHERE id=?2 RETURNING data",
                params![avatar, id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        if tx
            .execute(
                "UPDATE agent_definitions SET data=json_set(data,'$.agent.avatar',json(?1)) WHERE agent_id=?2",
                params![avatar, id],
            )?
            == 0
        {
            return Ok(None);
        }
        tx.commit()?;
        let agent: Agent = serde_json::from_str(&updated).map_err(JournalError::Decode)?;
        Ok(Some(journal::encoded(&agent)?))
    }

    /// Go's editAgent tail: UpdateDefinition over the definition and profile
    /// rows, then the instructions card a prompt change leaves behind.
    pub fn edit_agent(
        &mut self,
        id: &str,
        edit: AgentEdit<'_>,
    ) -> Result<Option<String>, JournalError> {
        let tx = self.0.transaction()?;
        let Some(stored) = tx
            .query_row(
                "SELECT data FROM agent_definitions WHERE agent_id=?",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let mut definition: Definition =
            serde_json::from_str(&stored).map_err(JournalError::Decode)?;
        let before = definition.prompt.clone();
        let old_key = profile_key(&definition);
        if let Some(name) = edit.name {
            definition.agent.name = name.trim().to_owned();
        }
        if let Some(role) = edit.role {
            definition.agent.role = role.trim().to_owned();
        }
        if let Some(prompt) = edit.prompt {
            definition.prompt = prompt.to_owned();
        }
        if let Some(workspace) = edit.workspace {
            definition.workspace = workspace.trim().to_owned();
            definition.workspace_set = true;
        }
        if let Some(provider) = edit.provider {
            definition.agent.provider = provider.to_owned();
        }
        if let Some(model) = edit.model {
            definition.agent.model = model.to_owned();
        }
        if let Some(reasoning) = edit.reasoning {
            definition.agent.reasoning = reasoning.to_owned();
        }
        if edit.fallback.is_some() {
            definition.agent.fallback = edit.fallback;
        }
        if let Some(avatar) = edit.avatar {
            definition.agent.avatar = Some(avatar);
        }
        if let Some(task_delegation) = edit.task_delegation {
            definition.delegation_disabled = !task_delegation;
        }
        definition.agent.active = false;
        let new_key = profile_key(&definition);
        let data = journal::encoded(&definition)?;
        if tx.execute(
            "UPDATE agent_definitions SET data=?1 WHERE agent_id=?2",
            params![data, id],
        )? == 0
        {
            return Ok(None);
        }
        let fallback =
            serde_json::to_string(&definition.agent.fallback).map_err(|_| JournalError::Encode)?;
        tx.execute(
            "UPDATE agents SET data=json_remove(json_set(data,'$.name',?1,'$.role',?2,'$.model',?3,'$.provider',?4,'$.reasoning',?5,'$.fallback',json(?6)),'$.acp') WHERE id=?7",
            params![
                definition.agent.name,
                definition.agent.role,
                definition.agent.model,
                definition.agent.provider,
                definition.agent.reasoning,
                fallback,
                id
            ],
        )?;
        let Some(updated) = tx
            .query_row("SELECT data FROM agents WHERE id=?", [id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
        else {
            return Ok(None);
        };
        let mut saved: Agent = serde_json::from_str(&updated).map_err(JournalError::Decode)?;
        if let Some(avatar) = definition.agent.avatar.take() {
            saved.avatar = Some(avatar);
            let row = journal::encoded(&saved)?;
            tx.execute("UPDATE agents SET data=?1 WHERE id=?2", params![row, id])?;
        }
        tx.commit()?;
        if old_key != new_key {
            revised(id);
        }
        let changed = before != definition.prompt;
        let saved = journal::encoded(&saved)?;
        if changed {
            let tx = self.0.transaction()?;
            let (_, at) = clock::now();
            journal::append_activity(
                &tx,
                Some(&self.2.events),
                id,
                &journal::Activity {
                    kind: "instructions.updated",
                    verb: "Updated",
                    object_id: id,
                    object_label: "",
                    icon_or_agent_id: "doc.text",
                    at: &at,
                },
            )?;
            tx.commit()?;
        }
        Ok(Some(saved))
    }

    /// Go's CreateDefinition for the user's create route: the profile, the
    /// definition, the direct chat and its placement land in one commit, with
    /// the hidden introduction or the initial task queued behind it.
    pub fn create_agent(
        &mut self,
        new: NewAgent,
        task: Option<&str>,
        section: Option<&str>,
    ) -> Result<String, CreateError> {
        self.create(new, task, section, true)
    }

    // `intro` queues the introduction a bot without a task starts with.
    pub(crate) fn create(
        &mut self,
        new: NewAgent,
        task: Option<&str>,
        section: Option<&str>,
        intro: bool,
    ) -> Result<String, CreateError> {
        let prompt = new.prompt;
        let agent = Agent {
            id: new.id,
            name: new.name,
            role: new.role,
            model: new.model,
            active: false,
            avatar: Some(new.avatar),
            provider: new.provider,
            reasoning: new.reasoning,
            fallback: None,
            created_by: new
                .creator
                .as_ref()
                .map(|(id, _)| id.clone())
                .unwrap_or_default(),
        };
        let id = agent.id.clone();
        let profile = journal::encoded(&agent)?;
        let definition = journal::encoded(&Definition {
            agent,
            prompt,
            tools: Some(
                ["read", "write", "edit", "bash", "find", "ls"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            ),
            ..Default::default()
        })?;
        let tx = self.0.transaction()?;
        let before = crate::sections::snapshot(&tx)?;
        if let Some(section) = section {
            let known: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sections WHERE id=?)",
                [section],
                |row| row.get(0),
            )?;
            if !known {
                return Err(CreateError::SectionMissing);
            }
        }
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM deleted_agents WHERE id=?)",
            [&id],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(CreateError::Tombstone);
        }
        tx.execute(
            "INSERT INTO agents(id,data) VALUES(?,?) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
            params![id, profile],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO threads(id,agent_id) VALUES(?1,?1)",
            [&id],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO thread_members(thread_id,agent_id,position) VALUES(?1,?1,0)",
            [&id],
        )?;
        tx.execute(
            "INSERT INTO agent_definitions(agent_id,data) VALUES(?,?) ON CONFLICT(agent_id) DO UPDATE SET data=excluded.data",
            params![id, definition],
        )?;
        tx.execute(
            "UPDATE threads SET section_id=?1,
             section_order=(SELECT COALESCE(max(section_order)+1,0) FROM threads WHERE section_id IS ?1)
             WHERE id=?2",
            params![section, id],
        )?;
        match task {
            Some(text) if !text.trim().is_empty() => {
                let job = format!("initial:{id}");
                let message = Message {
                    id: job.clone(),
                    thread_id: id.clone(),
                    role: "user".into(),
                    status: "done".into(),
                    // The task comes from the creating bot, so the chat shows it as that bot's message.
                    agent_id: new.creator.as_ref().map(|(id, _)| id.clone()),
                    created_at: clock::utc(&tx)?,
                    parts: Some(vec![Part {
                        kind: "text".into(),
                        text: Some(text.to_owned()),
                        ..Default::default()
                    }]),
                    ..Default::default()
                };
                let appended = journal::append(
                    &tx,
                    crate::journal::MessageEvent {
                        conversation_id: id.clone(),
                        kind: "message.start".into(),
                        message_id: Some(job.clone()),
                        ..Default::default()
                    },
                    Some(message),
                )?;
                let message = appended.message.ok_or(JournalError::Encode)?;
                let work = Work {
                    trigger: "message".into(),
                    message,
                    ..Default::default()
                };
                start_job(&tx, &id, "message", work, Some(&job))?;
                tx.execute(
                    "INSERT OR IGNORE INTO proactivity(agent_id,next_at,data)
                     VALUES (?1,unixepoch('now','+4 hours'),
                         json_object('enabled',json('true'),'intervalSeconds',14400,
                         'nextAt',strftime('%Y-%m-%dT%H:%M:%SZ','now','+4 hours')))",
                    [&id],
                )?;
            }
            _ if !intro => {}
            _ => queue_intro(
                &tx,
                &id,
                new.creator.as_ref().map(|(_, name)| name.as_str()),
            )?,
        }
        let changed = crate::sections::sidebar_commit(&tx, before, None, &[])?;
        tx.commit()?;
        self.2.jobs.notify(&id);
        for thread in &changed {
            self.2.events.notify(thread);
        }
        self.2.events.notify(&id);
        self.2.events.notify("");
        Ok(profile)
    }

    pub fn proactivity_data(&self, id: &str) -> Result<Option<String>, JournalError> {
        Ok(self
            .0
            .query_row(
                "SELECT data FROM proactivity WHERE agent_id=?",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn routines_data(&self, id: &str) -> Result<Vec<String>, JournalError> {
        let mut rows = self.0.prepare(
            "SELECT data FROM routines WHERE agent_id=?
             ORDER BY json_extract(data,'$.status') IN('active','pending','paused') DESC,rowid DESC LIMIT 64",
        )?;
        Ok(rows
            .query_map([id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?)
    }

    pub fn runs_data(&self, agent: &str, routine: &str) -> Result<Vec<String>, JournalError> {
        let mut rows = self.0.prepare(
            "SELECT data FROM runs WHERE agent_id=? AND json_extract(data,'$.routineID')=?
             ORDER BY json_extract(data,'$.createdAt') DESC LIMIT 20",
        )?;
        Ok(rows
            .query_map(params![agent, routine], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?)
    }

    // Mirrors Store.CancelRoutine; false means the routine belongs to no row.
    pub fn cancel_routine(&mut self, agent: &str, routine: &str) -> Result<bool, JournalError> {
        let tx = self.0.transaction()?;
        let cancelled: usize = tx.execute(
            "UPDATE routines SET next_at=NULL,data=json_set(data,'$.status','cancelled','$.nextAt',NULL) WHERE agent_id=?1 AND id=?2",
            params![agent, routine],
        )?;
        tx.commit()?;
        Ok(cancelled != 0)
    }

    pub fn mcp_servers(&self) -> Result<Vec<String>, JournalError> {
        Ok(self
            .0
            .prepare("SELECT name FROM mcp_servers ORDER BY name")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?)
    }

    pub fn mcp_bindings(&self, id: &str) -> Result<Vec<(String, bool, bool)>, JournalError> {
        Ok(self
            .0
            .prepare("SELECT name,enabled,hidden FROM mcp_bindings WHERE agent_id=? ORDER BY name")?
            .query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<(String, bool, bool)>>>()?)
    }

    // create_routine mirrors Store.CreateRoutine: schedule checks, idempotent
    // replay by id, the 64 routine cap, the due column and the activity trail.
    pub fn create_routine(
        &mut self,
        agent: &str,
        id: &str,
        input: RoutineInput,
    ) -> Result<String, WriteError> {
        use crate::schedule::{cron_next, parse_rfc3339, rfc3339, valid_watch, valid_zone};
        let now = crate::clock::millis() / 1000;
        let has_at = !input.at.is_empty();
        let given = match input.at.as_str() {
            "" => None,
            text => Some(parse_rfc3339(text).ok_or(WriteError::Schedule)?),
        };
        let valid_interval =
            input.interval_seconds == 0 || (60..=31_536_000).contains(&input.interval_seconds);
        let valid_prompt = !input.prompt.trim().is_empty() && input.prompt.len() <= 4096;
        let status = input.status.as_deref().unwrap_or("active");
        if !matches!(status, "pending" | "active") {
            return Err(WriteError::Schedule);
        }
        let timezone = match input.timezone.as_deref() {
            Some(zone) => {
                let zone = zone.trim();
                if zone.is_empty() {
                    None
                } else if zone.len() > 64 || !valid_zone(zone) {
                    return Err(WriteError::Schedule);
                } else {
                    Some(zone.to_owned())
                }
            }
            None => None,
        };
        let mut interval = input.interval_seconds;
        let crons: Vec<String> = input
            .crons
            .iter()
            .map(|expression| expression.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let watch = input.watch.map(|watch| WatchData {
            url: watch.url,
            pointers: pointers(watch.pointers),
        });
        let (at, trigger) = if !crons.is_empty() {
            if has_at || interval != 0 || watch.is_some() {
                return Err(WriteError::Schedule);
            }
            (
                cron_next(&crons, timezone.as_deref(), now).map_err(|_| WriteError::Schedule)?,
                "cron",
            )
        } else if let Some(watch) = &watch {
            if has_at || !valid_watch(&watch.url, watch.pointers.as_deref().unwrap_or_default()) {
                return Err(WriteError::Schedule);
            }
            if interval == 0 {
                interval = 900;
            }
            if !(60..=86_400).contains(&interval) {
                return Err(WriteError::Schedule);
            }
            (now, "watch")
        } else {
            (
                given.ok_or(WriteError::Schedule)?,
                if interval > 0 { "interval" } else { "once" },
            )
        };
        if !valid_interval || !valid_prompt || at < now - 60 {
            return Err(WriteError::Schedule);
        }
        let at_text = rfc3339(at);
        let created = crate::clock::utc_nanos(&self.0)?;
        let routine = RoutineData {
            at: at_text.clone(),
            // Go leaves nextAt set on the row but NULLs the due column for a
            // pending routine, so only an active one is scheduled.
            next_at: Some(at_text.clone()),
            interval_seconds: interval,
            status: status.to_owned(),
            created_at: created,
            id: id.to_owned(),
            agent_id: agent.to_owned(),
            trigger: trigger.to_owned(),
            prompt: input.prompt,
            timezone,
            crons,
            watch,
        };
        let tx = self.0.transaction()?;
        let previous: Option<String> = tx
            .query_row("SELECT data FROM routines WHERE id=?", [id], |row| {
                row.get(0)
            })
            .optional()?;
        if let Some(previous) = previous {
            let old: RoutineData =
                serde_json::from_str(&previous).map_err(|_| WriteError::Failed)?;
            let same = old.agent_id == routine.agent_id
                && old.prompt == routine.prompt
                && old.interval_seconds == routine.interval_seconds
                && old.crons == routine.crons
                && old.watch == routine.watch
                && old.timezone == routine.timezone
                && (!routine.crons.is_empty() || routine.watch.is_some() || old.at == routine.at);
            return if same {
                Ok(previous)
            } else {
                Err(WriteError::Failed)
            };
        }
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM routines
             WHERE agent_id=? AND json_extract(data,'$.status') IN('pending','active','paused')",
            [agent],
            |row| row.get(0),
        )?;
        if count >= 64 {
            return Err(WriteError::Failed);
        }
        let data = polymux_settings::to_json(&routine).ok_or(WriteError::Failed)?;
        let due = (routine.status == "active").then_some(at);
        tx.execute(
            "INSERT INTO routines(id,agent_id,next_at,data) VALUES(?,?,?,?)",
            params![id, agent, due, data],
        )?;
        journal::append_activity(
            &tx,
            Some(&self.2.events),
            agent,
            &routine_activity(
                "routine.created",
                "Created",
                id,
                &bounded_label(&routine.prompt),
                &routine.created_at,
            ),
        )?;
        if routine.watch.is_some() {
            tx.execute(
                "INSERT INTO routine_watches(routine_id) VALUES(?)",
                params![id],
            )?;
        }
        tx.commit()?;
        Ok(data)
    }

    // patch_routine mirrors Store.PatchRoutine: only active or paused routines
    // answer, renames and pause/resume each leave an activity, and a resumed
    // routine gets a fresh due second.
    pub fn patch_routine(
        &mut self,
        agent: &str,
        id: &str,
        enabled: Option<bool>,
        prompt: Option<String>,
    ) -> Result<String, WriteError> {
        use crate::schedule::{cron_next, parse_rfc3339, rfc3339};
        let now = crate::clock::millis() / 1000;
        let at_text = crate::clock::utc_nanos(&self.0)?;
        let tx = self.0.transaction()?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT data FROM routines WHERE agent_id=? AND id=?",
                params![agent, id],
                |row| row.get(0),
            )
            .optional()?;
        let mut routine: RoutineData = serde_json::from_str(&previous.ok_or(WriteError::Failed)?)
            .map_err(|_| WriteError::Failed)?;
        if routine.status != "active" && routine.status != "paused" {
            return Err(WriteError::Schedule);
        }
        let mut kinds = Vec::new();
        if let Some(prompt) = prompt
            && prompt != routine.prompt
        {
            if prompt.trim().is_empty() || prompt.len() > 4096 {
                return Err(WriteError::Schedule);
            }
            routine.prompt = prompt;
            kinds.push(("routine.updated", "Updated"));
        }
        if let Some(enabled) = enabled {
            let wanted = if enabled { "active" } else { "paused" };
            if routine.status != wanted {
                if enabled {
                    tx.execute("DELETE FROM routine_failures WHERE routine_id=?", [id])?;
                }
                routine.status = wanted.to_owned();
                kinds.push(if enabled {
                    ("routine.resumed", "Resumed")
                } else {
                    ("routine.paused", "Paused")
                });
            }
        }
        let mut due = None;
        if routine.status == "active" {
            // Go keeps the parse error only when no cron branch replaces it,
            // and any cron failure surfaces as a plain store error (500).
            let date = routine
                .next_at
                .clone()
                .unwrap_or_else(|| routine.at.clone());
            let mut at = parse_rfc3339(&date);
            if !routine.crons.is_empty()
                && (routine.next_at.is_none() || at.map_or(true, |at| at < now))
            {
                at = cron_next(&routine.crons, routine.timezone.as_deref(), now).ok();
            }
            let mut at = at.ok_or(WriteError::Failed)?;
            if at < now {
                at = now + 1;
            }
            routine.next_at = Some(rfc3339(at));
            due = Some(at);
        } else {
            routine.next_at = None;
        }
        let data = polymux_settings::to_json(&routine).ok_or(WriteError::Failed)?;
        tx.execute(
            "UPDATE routines SET data=?,next_at=? WHERE id=? AND agent_id=?",
            params![data, due, id, agent],
        )?;
        let label = bounded_label(&routine.prompt);
        for (kind, verb) in kinds {
            journal::append_activity(
                &tx,
                Some(&self.2.events),
                agent,
                &routine_activity(kind, verb, id, &label, &at_text),
            )?;
        }
        tx.commit()?;
        Ok(data)
    }

    // set_proactivity mirrors Store.SetProactivity: intervals run one hour to
    // seven days and enabling schedules the next review.
    pub fn set_proactivity(
        &mut self,
        agent: &str,
        enabled: bool,
        interval_seconds: i64,
    ) -> Result<(), WriteError> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct ProactivityData {
            enabled: bool,
            interval_seconds: i64,
            #[serde(skip_serializing_if = "Option::is_none")]
            next_at: Option<String>,
        }
        if !(3600..=604_800).contains(&interval_seconds) {
            return Err(WriteError::Schedule);
        }
        let now = crate::clock::millis() / 1000;
        let due = enabled.then(|| now + interval_seconds);
        let data = polymux_settings::to_json(&ProactivityData {
            enabled,
            interval_seconds,
            next_at: due.map(crate::schedule::rfc3339),
        })
        .ok_or(WriteError::Failed)?;
        self.0.execute(
            "INSERT INTO proactivity(agent_id,next_at,data) VALUES(?,?,?)
             ON CONFLICT(agent_id) DO UPDATE SET next_at=excluded.next_at,data=excluded.data",
            params![agent, due, data],
        )?;
        Ok(())
    }

    // cancel_reviews mirrors Store.CancelReviews: the review runs to stop.
    // Withdrawing queued jobs and ending those runs belongs to the scheduler
    // and turn runtime, which this serve does not run yet, so the handler
    // only cancels live turns for these ids.
    pub fn cancel_review_ids(&self, agent: &str) -> Result<Vec<String>, JournalError> {
        Ok(self
            .0
            .prepare(
                "SELECT json_extract(data,'$.id') FROM runs WHERE agent_id=?
                 AND json_extract(data,'$.trigger')='review'
                 AND status IN('queued','running','waiting_input')",
            )?
            .query_map([agent], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?)
    }
}

// routine_activity builds the payload Go's NewActivity writes for routine kinds.
fn routine_activity<'a>(
    kind: &'static str,
    verb: &'static str,
    id: &'a str,
    label: &'a str,
    at: &'a str,
) -> journal::Activity<'a> {
    journal::Activity {
        kind,
        verb,
        object_id: id,
        object_label: label,
        icon_or_agent_id: "clock",
        at,
    }
}

// bounded_label mirrors boundedText(Fields(label) joined, 160).
fn bounded_label(prompt: &str) -> String {
    let joined = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.len() <= 160 {
        return joined;
    }
    let mut end = 160;
    while !joined.is_char_boundary(end) {
        end -= 1;
    }
    joined[..end].to_owned()
}

#[derive(Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct RoutineData {
    at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_at: Option<String>,
    interval_seconds: i64,
    status: String,
    created_at: String,
    id: String,
    #[serde(rename = "agentID")]
    agent_id: String,
    trigger: String,
    prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    crons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    watch: Option<WatchData>,
}

#[derive(Default, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct WatchData {
    url: String,
    #[serde(rename = "jsonPointers", skip_serializing_if = "Option::is_none")]
    pointers: Option<Vec<String>>,
}

// Go's omitempty drops an empty pointer list, and its replay comparison
// normalizes one to nil, so an empty input list is stored as absent.
fn pointers(list: Option<Vec<String>>) -> Option<Vec<String>> {
    list.filter(|list| !list.is_empty())
}

pub struct RoutineInput {
    pub prompt: String,
    pub at: String,
    pub interval_seconds: i64,
    pub timezone: Option<String>,
    pub crons: Vec<String>,
    pub watch: Option<WatchInput>,
    /// Go's status: active for a create, pending for a proposal. Defaults to
    /// active, which is what the HTTP create route asks for.
    pub status: Option<String>,
}

pub struct WatchInput {
    pub url: String,
    pub pointers: Option<Vec<String>>,
}

#[derive(Debug)]
pub enum WriteError {
    Schedule,
    Failed,
}

impl From<JournalError> for WriteError {
    fn from(_: JournalError) -> Self {
        Self::Failed
    }
}

impl From<rusqlite::Error> for WriteError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Failed
    }
}

fn definition_agent(data: &str) -> Result<Agent, JournalError> {
    #[derive(Deserialize)]
    struct Definition {
        agent: Agent,
    }
    serde_json::from_str::<Definition>(data)
        .map(|definition| definition.agent)
        .map_err(JournalError::Decode)
}

fn first_bot(db: &Connection) -> Result<Option<String>, JournalError> {
    let owned: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='rust_first_bot')",
        [],
        |row| row.get(0),
    )?;
    if !owned {
        let empty: bool = db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM agents) AND NOT EXISTS(SELECT 1 FROM threads)",
            [],
            |row| row.get(0),
        )?;
        return if empty {
            Ok(None)
        } else {
            Err(rusqlite::Error::InvalidQuery.into())
        };
    }
    let agent: String = db.query_row(
        "SELECT b.agent_id FROM rust_first_bot b
         JOIN agents a ON a.id=b.agent_id JOIN agent_definitions d ON d.agent_id=b.agent_id
         JOIN threads t ON t.id=b.agent_id AND t.agent_id=b.agent_id
         WHERE b.singleton=1 AND (SELECT count(*) FROM agents)=1
         AND EXISTS(SELECT 1 FROM thread_members m WHERE m.thread_id=b.agent_id AND m.agent_id=b.agent_id)
         AND NOT EXISTS(SELECT 1 FROM deleted_agents WHERE id=b.agent_id)",
        [],
        |row| row.get(0),
    )?;
    Ok(Some(agent))
}

const INTRO: &str = concat!(
    "You were just created. The user created you. Write your first message to the user, drawing on your role and instructions and any memory about the user above. ",
    "If no role or purpose has been established, greet briefly and ask what the user would like your role to be; do not invent a role or list assumed responsibilities. ",
    "Otherwise, if something specific clearly needs doing, say what you will do or ask the one question that unblocks it; otherwise greet briefly in line with your established role. ",
    "Keep it to one to three short sentences. Use ask_user only when a few concrete options would help the user choose. Do not start the work yet.",
);

/// Go's `strconv.Quote`, for the names a prompt quotes.
fn go_quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{b}' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Go's `introText`: the first request names who created the bot.
fn queue_intro(tx: &Transaction<'_>, id: &str, creator: Option<&str>) -> Result<(), JournalError> {
    let text = match creator {
        None => INTRO.to_owned(),
        Some(name) => INTRO.replacen(
            "The user created you.",
            &format!(
                "The bot {} created you; the user can see this chat.",
                go_quote(name)
            ),
            1,
        ),
    };
    let job = format!("created:{id}");
    let work = Work {
        trigger: "created".into(),
        message: Message {
            id: job.clone(),
            thread_id: id.into(),
            role: "user".into(),
            parts: Some(vec![Part {
                kind: "text".into(),
                text: Some(text),
                ..Default::default()
            }]),
            created_at: clock::utc(tx)?,
            ..Default::default()
        },
        ..Default::default()
    };
    start_job(tx, id, "created", work, None)
}

// start_job mirrors Go's queueTx: the job, its queued run and the run.start
// card, all inside the caller's transaction.
fn start_job(
    tx: &Transaction<'_>,
    id: &str,
    trigger: &str,
    work: Work,
    source: Option<&str>,
) -> Result<(), JournalError> {
    let job = work.message.id.clone();
    tx.execute(
        "INSERT INTO jobs(id,thread_id,request,input,state,delivery,enqueued_seq)
         VALUES(?1,?2,'{}',?3,'queued','queue',
                (SELECT COALESCE(max(enqueued_seq),0)+1 FROM jobs WHERE thread_id=?2))",
        params![job, id, journal::encoded(&work)?],
    )?;

    let mut run = runs::new_run(tx, &job, id, id, trigger)?;
    run.source_message_id = source.map(str::to_owned);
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
        #[serde(serialize_with = "duration_json")]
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
        #[serde(serialize_with = "duration_json")]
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

fn profile_avatar(definition: &str) -> Option<Avatar> {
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
    (shape.is_some() || color.is_some()).then(|| Avatar {
        shape: shape.unwrap_or("cercle").into(),
        color: color.unwrap_or("encre").into(),
        expression: "neutre".into(),
        follow_cursor: true,
        animates: true,
        play_sequence: false,
        blocks: Some(Vec::new()),
    })
}

impl Agent {
    /// Returns the provider and model a Go agent definition pins, whatever its policies.
    pub fn chat_model(&self) -> Option<(&str, &str)> {
        (!self.provider.is_empty() && !self.model.is_empty())
            .then_some((&self.provider, &self.model))
    }

    /// The reasoning level the definition asks for ("" when it names none).
    pub fn reasoning(&self) -> &str {
        &self.reasoning
    }

    /// Whether the definition keeps the bot on its own model (fallback mode off).
    pub fn fallback_off(&self) -> bool {
        self.fallback
            .as_ref()
            .map(|fallback| fallback.mode.as_str())
            == Some("off")
    }

    /// The bot's policy for a model that cannot answer: its mode ("" is auto) and a custom order's steps.
    pub fn fallback_policy(&self) -> (&str, Vec<(&str, &str, &str)>) {
        self.fallback.as_ref().map_or(("", Vec::new()), |fallback| {
            (
                fallback.mode.as_str(),
                fallback
                    .models
                    .iter()
                    .flatten()
                    .map(|step| {
                        (
                            step.provider.as_str(),
                            step.model.as_str(),
                            step.reasoning.as_str(),
                        )
                    })
                    .collect(),
            )
        })
    }

    /// Returns the model pinned in a Go agent definition with both policies off.
    pub fn pinned_model(&self) -> Option<(&str, &str)> {
        self.chat_model()
            .filter(|_| self.reasoning == "off" && self.fallback_off())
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

    #[test]
    fn rewrite_agents_changes_only_the_documents_it_is_given() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute("CREATE TABLE agents(id TEXT PRIMARY KEY,data TEXT)", [])
            .unwrap();
        let mut store = Store::new(db);
        for (id, data) in [
            ("a", r#"{"id":"a","provider":"old"}"#),
            ("b", r#"{"id":"b"}"#),
        ] {
            store
                .0
                .execute("INSERT INTO agents VALUES(?,?)", (id, data))
                .unwrap();
        }
        store
            .rewrite_agents(|data| data.contains("old").then(|| data.replace("old", "new")))
            .unwrap();
        let read = |id: &str| -> String {
            store
                .0
                .query_row("SELECT data FROM agents WHERE id=?", [id], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(read("a"), r#"{"id":"a","provider":"new"}"#);
        assert_eq!(read("b"), r#"{"id":"b"}"#);
    }

    #[test]
    fn adopt_registers_profiles_and_default_avatars() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE agents(id TEXT PRIMARY KEY,data TEXT);
             CREATE TABLE agent_definitions(agent_id TEXT PRIMARY KEY,data TEXT);
             CREATE TABLE deleted_agents(id TEXT PRIMARY KEY);
             CREATE TABLE threads(id TEXT PRIMARY KEY,agent_id TEXT);
             CREATE TABLE thread_members(thread_id TEXT,agent_id TEXT,position INTEGER);",
        )
        .unwrap();
        let blank = serde_json::json!({
            "agent": {"id":"blank","name":"Profile blank","model":"","createdBy":"",
                      "avatar":{"shape":"cercle","color":"encre","expression":"neutre",
                                "followCursor":true,"animates":true,"blocks":[
                                  {"id":"idle","state":"idle","duration":2.0},
                                  {"id":"wide","state":"wide","duration":2.4}]}},
            "prompt": "", "tools": ["read"], "workspace": "/private/profile-fixture"
        });
        let bare = serde_json::json!({
            "agent": {"id":"bare","name":"Bare"},
            "tools": []
        });
        let mut store = Store::new(db);
        store
            .0
            .execute(
                "INSERT INTO agent_definitions VALUES('blank',?1),('bare',?2)",
                rusqlite::params![blank.to_string(), bare.to_string()],
            )
            .unwrap();
        store.adopt_agents().unwrap();
        let profile = store.profile("blank").unwrap().expect("blank profile");
        assert_eq!(profile.prompt, "");
        assert_eq!(profile.agent.name, "Profile blank");
        let adopted = store.profile("bare");
        assert!(adopted.is_err(), "null SQL prompt must surface like Go");
        let agents = store.agents().unwrap();
        let bare = agents
            .iter()
            .find(|agent| agent.id == "bare")
            .expect("bare registered");
        assert_eq!(bare.avatar.as_ref().unwrap().shape, "cercle");
        assert!(store.profile("absent").unwrap().is_none());
    }
}

impl Store {
    // Mirrors Store.Routine: one stored routine by its owner's ID.
    pub fn routine_data(&self, agent: &str, routine: &str) -> Result<Option<String>, JournalError> {
        Ok(self
            .0
            .query_row(
                "SELECT data FROM routines WHERE agent_id=? AND id=?",
                params![agent, routine],
                |row| row.get(0),
            )
            .optional()?)
    }

    // activate_routine mirrors Store.ActivateRoutine through confirmRoutine: an
    // active or finished routine is already confirmed, a pending one within the
    // day is scheduled now, and anything else is a schedule error.
    pub fn activate_routine(&mut self, agent: &str, id: &str) -> Result<String, WriteError> {
        use crate::schedule::{cron_next, parse_rfc3339, rfc3339};
        let now = crate::clock::millis() / 1000;
        let tx = self.0.transaction()?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT data FROM routines WHERE agent_id=? AND id=?",
                params![agent, id],
                |row| row.get(0),
            )
            .optional()?;
        let mut routine: RoutineData = serde_json::from_str(&raw.ok_or(WriteError::Schedule)?)
            .map_err(|_| WriteError::Failed)?;
        if routine.status == "active" || routine.status == "finished" {
            return Ok(polymux_settings::to_json(&routine).ok_or(WriteError::Failed)?);
        }
        // Go parses the nano timestamp before checking the status, so a bad
        // createdAt is a plain error rather than a schedule one.
        let created = parse_rfc3339_nano(&routine.created_at).ok_or(WriteError::Failed)?;
        if routine.status != "pending" || now - created > 86_400 {
            return Err(WriteError::Schedule);
        }
        let at = if !routine.crons.is_empty() {
            cron_next(&routine.crons, routine.timezone.as_deref(), now)
                .map_err(|_| WriteError::Failed)?
        } else if routine.watch.is_some() {
            now
        } else {
            parse_rfc3339(&routine.at).ok_or(WriteError::Failed)?
        };
        routine.status = "active".into();
        routine.next_at = Some(rfc3339(at));
        let data = polymux_settings::to_json(&routine).ok_or(WriteError::Failed)?;
        tx.execute(
            "UPDATE routines SET next_at=?,data=? WHERE id=?",
            params![at, data, id],
        )?;
        tx.commit()?;
        Ok(data)
    }

    // watch_status mirrors Store.WatchStatus: the last check, error and pending flag.
    pub fn watch_status(&self, agent: &str, id: &str) -> rusqlite::Result<WatchStatus> {
        self.0.query_row(
            "SELECT w.checked_at,w.error,w.pending!='' FROM routine_watches w
             JOIN routines r ON r.id=w.routine_id WHERE r.agent_id=? AND r.id=?",
            params![agent, id],
            |row| {
                Ok(WatchStatus {
                    checked_at: row.get(0)?,
                    error: row.get(1)?,
                    pending: row.get(2)?,
                })
            },
        )
    }
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchStatus {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub checked_at: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    pub pending: bool,
}

// parse_rfc3339_nano reads Go's RFC3339Nano, whose fraction is optional and
// may carry up to nine digits. Only its second resolution is used here.
fn parse_rfc3339_nano(text: &str) -> Option<i64> {
    let (head, rest) = match text.find('.') {
        Some(at) => (&text[..at], &text[at..]),
        None => (text, ""),
    };
    let fraction_len = rest
        .strip_prefix('.')
        .map(|digits| {
            digits
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(digits.len())
        })
        .unwrap_or(0);
    if rest.is_empty() {
        return crate::schedule::parse_rfc3339(head);
    }
    if fraction_len == 0 {
        return None;
    }
    crate::schedule::parse_rfc3339(&format!("{head}{}", &rest[fraction_len..]))
}

#[cfg(test)]
mod routine_tests {
    use super::*;

    // A store with the routine tables Go's schema creates, plus one agent row.
    fn store() -> Store {
        let store = Store::new(rusqlite::Connection::open_in_memory().unwrap());
        store
            .0
            .execute_batch(
                "CREATE TABLE agents(id TEXT PRIMARY KEY,data TEXT);
                 CREATE TABLE routines(id TEXT PRIMARY KEY,agent_id TEXT NOT NULL,next_at INTEGER,data TEXT NOT NULL);
                 CREATE TABLE routine_watches(routine_id TEXT PRIMARY KEY,fingerprint TEXT NOT NULL DEFAULT '',
                    content TEXT NOT NULL DEFAULT '',pending TEXT NOT NULL DEFAULT '',changed_at INTEGER,
                    checked_at TEXT NOT NULL DEFAULT '',error TEXT NOT NULL DEFAULT '');
                 INSERT INTO agents VALUES('a','{\"id\":\"a\"}');",
            )
            .unwrap();
        store
    }

    #[test]
    fn activate_confirms_pending_and_keeps_active() {
        let now = crate::clock::millis() / 1000;
        let at = crate::schedule::rfc3339(now + 3600);
        let created = crate::schedule::rfc3339(now);
        let mut store = store();
        let pending = format!(
            r#"{{"at":"{at}","nextAt":"{at}","intervalSeconds":0,"status":"pending","createdAt":"{created}","id":"r1","agentID":"a","trigger":"once","prompt":"Check the gate."}}"#
        );
        store
            .0
            .execute(
                "INSERT INTO routines(id,agent_id,next_at,data) VALUES('r1','a',NULL,?)",
                [&pending],
            )
            .unwrap();
        let activated = store.activate_routine("a", "r1").unwrap();
        let value: serde_json::Value = serde_json::from_str(&activated).unwrap();
        assert_eq!(value["status"], "active");
        assert_eq!(value["nextAt"], at.as_str());
        // A second activation is a no-op that returns the same row.
        assert_eq!(store.activate_routine("a", "r1").unwrap(), activated);

        // A pending routine older than a day cannot be activated.
        let stale = pending.replace(&created, &crate::schedule::rfc3339(now - 90_000));
        store
            .0
            .execute(
                "INSERT INTO routines(id,agent_id,next_at,data) VALUES('r2','a',NULL,?)",
                [&stale.replace("\"id\":\"r1\"", "\"id\":\"r2\"")],
            )
            .unwrap();
        assert!(matches!(
            store.activate_routine("a", "r2"),
            Err(WriteError::Schedule)
        ));
        assert!(matches!(
            store.activate_routine("a", "absent"),
            Err(WriteError::Schedule)
        ));
    }

    #[test]
    fn watch_status_reports_the_last_check() {
        let mut store = store();
        let at = crate::schedule::rfc3339(crate::clock::millis() / 1000);
        let row = format!(
            r#"{{"at":"{at}","nextAt":"{at}","intervalSeconds":900,"status":"active","createdAt":"{at}","id":"w","agentID":"a","trigger":"watch","prompt":"Watch it.","watch":{{"url":"https://a.b"}}}}"#
        );
        store
            .0
            .execute(
                "INSERT INTO routines(id,agent_id,next_at,data) VALUES('w','a',0,?)",
                [&row],
            )
            .unwrap();
        store
            .0
            .execute(
                "INSERT INTO routine_watches(routine_id,checked_at,error,pending) VALUES('w','2026-01-01T00:00:00Z','', 'x')",
                [],
            )
            .unwrap();
        let status = store.watch_status("a", "w").unwrap();
        assert_eq!(status.checked_at, "2026-01-01T00:00:00Z");
        assert!(status.error.is_empty());
        assert!(status.pending);
        assert!(store.watch_status("a", "absent").is_err());
    }

    #[test]
    fn routine_data_reads_by_owner() {
        let mut store = store();
        let at = crate::schedule::rfc3339(crate::clock::millis() / 1000);
        let row = format!(
            r#"{{"at":"{at}","nextAt":"{at}","intervalSeconds":0,"status":"active","createdAt":"{at}","id":"r","agentID":"a","trigger":"once","prompt":"Go."}}"#
        );
        store
            .0
            .execute(
                "INSERT INTO routines(id,agent_id,next_at,data) VALUES('r','a',0,?)",
                [&row],
            )
            .unwrap();
        assert_eq!(store.routine_data("a", "r").unwrap(), Some(row));
        assert_eq!(store.routine_data("b", "r").unwrap(), None);
    }
}

/// What the integration tool reads and edits of a stored definition.
#[derive(Clone, Default)]
pub struct Integrations {
    pub mcp: Vec<McpServer>,
    pub devices: Vec<(String, String)>,
    pub skills: Vec<String>,
    pub tools: Option<Vec<String>>,
}

impl Store {
    /// A bot's integrations, with the definition document as Go re-marshals it.
    pub fn integrations(&self, id: &str) -> Result<Option<(String, Integrations)>, JournalError> {
        let Some(data) = self.definition_data(id)? else {
            return Ok(None);
        };
        let definition: Definition = serde_json::from_str(&data).map_err(JournalError::Decode)?;
        let raw = journal::encoded(&definition)?;
        Ok(Some((
            raw,
            Integrations {
                mcp: definition.mcp,
                devices: definition
                    .devices
                    .into_iter()
                    .map(|device| (device.name, device.host))
                    .collect(),
                skills: definition.skills,
                tools: definition.tools,
            },
        )))
    }

    /// The definition document with `next` in place of its integrations.
    pub fn encode_integrations(
        &self,
        id: &str,
        next: &Integrations,
    ) -> Result<Option<String>, JournalError> {
        let Some(data) = self.definition_data(id)? else {
            return Ok(None);
        };
        let mut definition: Definition =
            serde_json::from_str(&data).map_err(JournalError::Decode)?;
        definition.mcp = next.mcp.clone();
        definition.devices = next
            .devices
            .iter()
            .map(|(name, host)| Device {
                name: name.clone(),
                host: host.clone(),
            })
            .collect();
        definition.skills = next.skills.clone();
        definition.tools = next.tools.clone();
        Ok(Some(journal::encoded(&definition)?))
    }

    /// Go's `UpdateDefinition`: stores the document and rewrites the profile row from it.
    pub fn write_definition(&mut self, id: &str, data: &str) -> Result<(), JournalError> {
        let mut definition: Definition =
            serde_json::from_str(data).map_err(JournalError::Decode)?;
        let tx = self.0.transaction()?;
        if tx.execute(
            "UPDATE agent_definitions SET data=?1 WHERE agent_id=?2",
            params![data, id],
        )? == 0
        {
            return Err(JournalError::Database(rusqlite::Error::QueryReturnedNoRows));
        }
        let fallback =
            serde_json::to_string(&definition.agent.fallback).map_err(|_| JournalError::Encode)?;
        tx.execute(
            "UPDATE agents SET data=json_remove(json_set(data,'$.name',?1,'$.role',?2,'$.model',?3,'$.provider',?4,'$.reasoning',?5,'$.fallback',json(?6)),'$.acp') WHERE id=?7",
            params![
                definition.agent.name,
                definition.agent.role,
                definition.agent.model,
                definition.agent.provider,
                definition.agent.reasoning,
                fallback,
                id
            ],
        )?;
        let updated: String =
            tx.query_row("SELECT data FROM agents WHERE id=?", [id], |row| row.get(0))?;
        let mut saved: Agent = serde_json::from_str(&updated).map_err(JournalError::Decode)?;
        if let Some(avatar) = definition.agent.avatar.take() {
            saved.avatar = Some(avatar);
            let row = journal::encoded(&saved)?;
            tx.execute("UPDATE agents SET data=?1 WHERE id=?2", params![row, id])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Go's `RemoveIntegrations`: stores the trimmed setup and turns the connection's binding off.
    pub fn remove_integrations(
        &mut self,
        id: &str,
        name: &str,
        next: &Integrations,
    ) -> Result<(), JournalError> {
        let mcp = journal::encoded(&next.mcp)?;
        let devices = journal::encoded(
            &next
                .devices
                .iter()
                .map(|(name, host)| Device {
                    name: name.clone(),
                    host: host.clone(),
                })
                .collect::<Vec<_>>(),
        )?;
        let skills = journal::encoded(&next.skills)?;
        let tx = self.0.transaction()?;
        let known = !name.is_empty()
            && tx.query_row::<bool, _, _>(
                "SELECT EXISTS(SELECT 1 FROM mcp_servers WHERE name=?1)
                 OR EXISTS(SELECT 1 FROM mcp_bindings WHERE agent_id=?2 AND name=?1)
                 OR EXISTS(SELECT 1 FROM agent_definitions,json_each(agent_definitions.data,'$.mcp') AS item WHERE agent_id=?2 AND json_extract(item.value,'$.name')=?1)",
                params![name, id],
                |row| row.get(0),
            )?;
        let changed = tx.execute(
            "UPDATE agent_definitions SET data=json_set(data,'$.mcp',json(?),'$.devices',json(?),'$.skills',json(?)) WHERE agent_id=?",
            params![mcp, devices, skills, id],
        )?;
        if changed != 1 {
            return Err(JournalError::Database(rusqlite::Error::QueryReturnedNoRows));
        }
        if known {
            tx.execute(
                "INSERT INTO mcp_bindings(agent_id,name,enabled,hidden) VALUES(?,?,0,0) ON CONFLICT(agent_id,name) DO UPDATE SET enabled=0",
                params![id, name],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Go's `a.revision++`: the bot's open session is rebuilt on its next turn.
    pub fn revise_session(&self, id: &str) {
        revised(id);
    }
}
