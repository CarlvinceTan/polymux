use crate::Store;
use crate::clock;
use crate::journal;
use crate::wake::Wake;
use rusqlite::{Transaction, params};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;

pub const UNASSIGNED: &str = "__unassigned__";

// Go encodes a float64 in its shortest form, so an order of zero is 0, not 0.0.
fn go_float<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    RawValue::from_string(crate::agents::float_text(*value))
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

fn go_option_float<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => go_float(value, serializer),
        None => serializer.serialize_none(),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Section {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(serialize_with = "go_float")]
    pub(crate) order: f64,
    pub(crate) collapsed: bool,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
    pub(crate) chat_count: i64,
}

impl Section {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn collapsed(&self) -> bool {
        self.collapsed
    }

    pub fn chat_count(&self) -> i64 {
        self.chat_count
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Placement {
    #[serde(rename = "threadID")]
    pub(crate) thread_id: String,
    pub(crate) pinned: bool,
    #[serde(
        serialize_with = "go_option_float",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) pin_order: Option<f64>,
    #[serde(rename = "sectionID", skip_serializing_if = "Option::is_none")]
    pub(crate) section_id: Option<String>,
    #[serde(
        serialize_with = "go_option_float",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) section_order: Option<f64>,
}

/// A sidebar change rejected by the same rules as the Go server.
#[derive(Debug)]
pub enum SidebarError {
    Missing,
    Fixed,
    Name,
    Taken,
    Limit,
    SectionMissing,
    ChatPinned,
    Placement,
    Anchor,
    PinLimit,
    Rate,
    Import,
    Encode,
    Db(rusqlite::Error),
}

impl fmt::Display for SidebarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SidebarError::Missing => f.write_str("sidebar item not found"),
            SidebarError::Fixed => f.write_str("unassigned is fixed"),
            SidebarError::Name => f.write_str("invalid section name"),
            SidebarError::Taken => f.write_str("section name already exists"),
            SidebarError::Limit => f.write_str("section limit reached"),
            SidebarError::SectionMissing => f.write_str("section not found"),
            SidebarError::ChatPinned => f.write_str("chat is pinned"),
            SidebarError::Placement => f.write_str("invalid chat placement"),
            SidebarError::Anchor => f.write_str("invalid sidebar anchor"),
            SidebarError::PinLimit => f.write_str("pin limit reached"),
            SidebarError::Rate => f.write_str("sidebar mutation rate reached"),
            SidebarError::Import => f.write_str("invalid sidebar import"),
            SidebarError::Encode => f.write_str("sidebar event could not be encoded"),
            SidebarError::Db(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl Error for SidebarError {}

impl From<rusqlite::Error> for SidebarError {
    fn from(error: rusqlite::Error) -> Self {
        match error {
            rusqlite::Error::QueryReturnedNoRows => SidebarError::Missing,
            error => SidebarError::Db(error),
        }
    }
}

/// Where `PATCH /threads/{id}/placement` asks a chat to be placed.
pub struct PlacementRequest<'a> {
    pub pinned: Option<bool>,
    pub section_id: Option<&'a str>,
    pub section_set: bool,
    pub before_id: Option<&'a str>,
    pub after_id: Option<&'a str>,
}

/// One move within a sidebar list, as `POST /sidebar/reorder` names it.
#[derive(Default)]
pub struct SidebarOrder<'a> {
    pub kind: &'a str,
    pub id: &'a str,
    pub section_id: Option<&'a str>,
    pub before_id: Option<&'a str>,
    pub after_id: Option<&'a str>,
}

/// The virtual section a grokbot manifest places chats back into Unassigned with.
const AGENTS: &str = "__agents__";

/// One chat grouping inside a grokbot sidebar manifest.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct SourceSection {
    pub id: String,
    pub name: String,
    pub collapsed: Option<bool>,
    #[serde(rename = "threadIDs")]
    pub thread_ids: Option<Vec<String>>,
}

/// A grokbot sidebar manifest, exchanged by `POST /sidebar/import` and
/// `GET /sidebar/sources/{source}`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct SidebarImport {
    pub schema_version: i64,
    pub source: String,
    pub sections: Option<Vec<SourceSection>>,
    #[serde(rename = "pinnedThreadIDs")]
    pub pinned_thread_ids: Option<Vec<String>>,
}

/// What one sidebar import attempt did, or would do.
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarReport {
    pub applied: bool,
    pub sections: i64,
    pub placements: i64,
    pub pins: i64,
    #[serde(rename = "unresolvedIDs")]
    pub unresolved_ids: Vec<String>,
}

fn validate_import(source: &SidebarImport) -> Result<(), SidebarError> {
    let (Some(sections), Some(pins)) = (&source.sections, &source.pinned_thread_ids) else {
        return Err(SidebarError::Import);
    };
    if source.schema_version != 1
        || source.source != "grokbot"
        || sections.len() > 31
        || pins.len() > 12
    {
        return Err(SidebarError::Import);
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut names: HashSet<String> = HashSet::new();
    let mut threads: HashSet<&str> = HashSet::new();
    for section in sections {
        let trimmed = match section_name(&section.name) {
            Ok(name) => name,
            Err(_) => return Err(SidebarError::Import),
        };
        if trimmed != section.name
            || section.id.is_empty()
            || section.id == UNASSIGNED
            || section.id.len() > 128
            || !seen.insert(section.id.as_str())
            || section.collapsed.is_none()
            || section.thread_ids.is_none()
        {
            return Err(SidebarError::Import);
        }
        if section.id != AGENTS && !names.insert(trimmed.to_lowercase()) {
            return Err(SidebarError::Import);
        }
        for id in section.thread_ids.as_deref().unwrap_or_default() {
            if id.is_empty() || id.len() > 128 || !threads.insert(id.as_str()) {
                return Err(SidebarError::Import);
            }
        }
    }
    if names.len() > 30 || threads.len() > 10000 {
        return Err(SidebarError::Import);
    }
    for id in pins {
        if id.is_empty() || id.len() > 128 || !threads.insert(id.as_str()) {
            return Err(SidebarError::Import);
        }
    }
    Ok(())
}

pub(crate) struct Snapshot {
    sections: Vec<Section>,
    placements: Vec<Placement>,
}

const SECTION_SELECT: &str = "SELECT s.id,s.name,s.position,s.collapsed,s.created_at,s.updated_at,\
     (SELECT count(*) FROM threads t WHERE t.pinned=0 \
      AND (t.section_id=s.id OR (s.id='__unassigned__' AND t.section_id IS NULL))) FROM sections s";

fn scan_section(row: &rusqlite::Row<'_>) -> rusqlite::Result<Section> {
    Ok(Section {
        id: row.get(0)?,
        name: row.get(1)?,
        order: row.get(2)?,
        collapsed: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
        chat_count: row.get(6)?,
    })
}

pub(crate) fn snapshot(tx: &Transaction<'_>) -> rusqlite::Result<Snapshot> {
    let sections = {
        let mut query = tx.prepare(&format!("{SECTION_SELECT} ORDER BY s.position,s.id"))?;
        query
            .query_map([], scan_section)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let placements = {
        let mut query = tx.prepare(
            "SELECT id,pinned,pin_order,section_id,section_order FROM threads \
             WHERE id NOT IN(SELECT thread_id FROM task_threads) ORDER BY id",
        )?;
        query
            .query_map([], |row| {
                Ok(Placement {
                    thread_id: row.get(0)?,
                    pinned: row.get(1)?,
                    pin_order: row.get(2)?,
                    section_id: row.get(3)?,
                    section_order: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    Ok(Snapshot {
        sections,
        placements,
    })
}

fn one_section(tx: &Transaction<'_>, id: &str) -> Result<Section, SidebarError> {
    Ok(tx.query_row(
        &format!("{SECTION_SELECT} WHERE s.id=?"),
        [id],
        scan_section,
    )?)
}

fn encoded(value: &impl Serialize) -> Result<String, SidebarError> {
    journal::encoded(value).map_err(|_| SidebarError::Encode)
}

fn section_name(name: &str) -> Result<String, SidebarError> {
    let name = name.trim();
    let length = name.chars().count();
    if length < 1 || length > 40 || name.contains(['\r', '\n', '\0']) {
        return Err(SidebarError::Name);
    }
    Ok(name.to_owned())
}

fn same_sections(before: &[Section], after: &[Section]) -> bool {
    before.len() == after.len()
        && before.iter().zip(after).all(|(left, right)| {
            left.id == right.id
                && left.name == right.name
                && left.order == right.order
                && left.collapsed == right.collapsed
                && left.chat_count == right.chat_count
        })
}

/// Appends the diff of one sidebar mutation as a `sidebar.updated` event. The caller wakes the
/// changed threads and commits after this returns.
pub(crate) fn sidebar_commit(
    tx: &Transaction<'_>,
    before: Snapshot,
    deleted: Option<&Section>,
    returned: &[String],
) -> Result<Vec<String>, SidebarError> {
    sidebar_commit_as(tx, None, "", before, deleted, returned)
}

/// The bot and run behind a sidebar change made by the `organize_chats` tool.
#[derive(Clone)]
pub struct SidebarActor {
    pub agent: String,
    pub run: String,
}

/// Go's `sidebarCommit`: the actor, when there is one, is rate limited and its chat gets an
/// activity line saying what changed.
pub(crate) fn sidebar_commit_as(
    tx: &Transaction<'_>,
    actor: Option<&SidebarActor>,
    label: &str,
    before: Snapshot,
    deleted: Option<&Section>,
    returned: &[String],
) -> Result<Vec<String>, SidebarError> {
    let after = snapshot(tx)?;
    if same_sections(&before.sections, &after.sections) && before.placements == after.placements {
        return Ok(Vec::new());
    }
    let agent = actor.map_or("", |actor| actor.agent.as_str());
    let at = clock::millis();
    if !agent.is_empty() {
        let count = tx.query_row::<i64, _, _>(
            "SELECT count(*) FROM sidebar_events WHERE actor_id=? AND at>?",
            params![agent, at - 60_000],
            |row| row.get(0),
        )?;
        if count >= 30 {
            return Err(SidebarError::Rate);
        }
    }
    let mut changed: Vec<String> = Vec::new();
    let mut placements: Vec<&Placement> = Vec::new();
    let mut previous: HashMap<String, &Placement> = before
        .placements
        .iter()
        .map(|placement| (placement.thread_id.clone(), placement))
        .collect();
    for placement in &after.placements {
        match previous.remove(&placement.thread_id) {
            Some(old) => {
                if old != placement {
                    changed.push(placement.thread_id.clone());
                    placements.push(placement);
                }
            }
            None => {
                changed.push(placement.thread_id.clone());
                placements.push(placement);
            }
        }
    }
    changed.extend(previous.keys().cloned());
    changed.sort();
    let seq = tx.query_row(
        "INSERT INTO sidebar_events(actor_id,at,data) VALUES(?,?,'') RETURNING seq",
        params![agent, at],
        |row| row.get::<_, i64>(0),
    )?;
    let created_at = clock::utc(tx)?;
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Event<'a> {
        seq: i64,
        #[serde(rename = "type")]
        kind: &'static str,
        sections: Vec<Section>,
        #[serde(rename = "changedThreadIDs")]
        changed_thread_ids: Vec<String>,
        placements: Vec<&'a Placement>,
        created_at: String,
    }
    let event = Event {
        seq,
        kind: "sidebar.updated",
        sections: after.sections,
        changed_thread_ids: changed.clone(),
        placements,
        created_at: created_at.clone(),
    };
    tx.execute(
        "UPDATE sidebar_events SET data=? WHERE seq=?",
        params![encoded(&event)?, seq],
    )?;
    if let Some(section) = deleted {
        tx.execute(
            "INSERT INTO sidebar_audit(seq,actor_id,section,returned_ids,created_at) \
             VALUES(?,?,?,?,?)",
            params![
                seq,
                agent,
                encoded(section)?,
                encoded(&returned.to_vec())?,
                created_at
            ],
        )?;
    }
    let mut changed = changed;
    if let Some(actor) = actor.filter(|actor| !actor.agent.is_empty()) {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Activity<'a> {
            seq: i64,
            #[serde(rename = "conversationID")]
            conversation_id: &'a str,
            #[serde(rename = "type")]
            kind: &'static str,
            #[serde(rename = "agentID")]
            agent_id: &'a str,
            created_at: &'a str,
            #[serde(rename = "runID", skip_serializing_if = "str::is_empty")]
            run_id: &'a str,
            summary: &'a str,
        }
        let seq = crate::journal::next_seq(tx, &actor.agent)?;
        let line = Activity {
            seq,
            conversation_id: &actor.agent,
            kind: "activity",
            agent_id: &actor.agent,
            created_at: &created_at,
            run_id: &actor.run,
            summary: label,
        };
        tx.execute(
            "INSERT INTO events(thread_id,seq,data) VALUES(?,?,?)",
            params![actor.agent, seq, encoded(&line)?],
        )?;
        changed.push(actor.agent.clone());
    }
    Ok(changed)
}

fn reorder_tx(tx: &Transaction<'_>, request: &SidebarOrder<'_>) -> Result<(), SidebarError> {
    let section = request.section_id.filter(|id| *id != UNASSIGNED);
    if request.before_id.is_some() && request.after_id.is_some() {
        return Err(SidebarError::Anchor);
    }
    let ids: Vec<String> = match request.kind {
        "sections" => {
            if section.is_some() {
                return Err(SidebarError::Anchor);
            }
            let mut query = tx.prepare("SELECT id FROM sections ORDER BY position,id")?;
            query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        }
        "pins" => {
            if section.is_some() {
                return Err(SidebarError::Anchor);
            }
            let mut query =
                tx.prepare("SELECT id FROM threads WHERE pinned=1 ORDER BY pin_order,id")?;
            query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        }
        "chats" => {
            let mut query = tx.prepare(
                "SELECT id FROM threads WHERE pinned=0 AND section_id IS ? \
                 ORDER BY section_order,CASE id WHEN 'assistant' THEN 0 ELSE 1 END,id",
            )?;
            query
                .query_map([section], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        }
        _ => return Err(SidebarError::Anchor),
    };
    let own = ids
        .iter()
        .position(|id| id == request.id)
        .ok_or(SidebarError::Missing)?;
    let mut next = ids.clone();
    next.remove(own);
    let mut target = next.len();
    if let Some(anchor) = request.before_id {
        target = next
            .iter()
            .position(|id| id == anchor)
            .ok_or(SidebarError::Anchor)?;
    }
    if let Some(anchor) = request.after_id {
        target = next
            .iter()
            .position(|id| id == anchor)
            .ok_or(SidebarError::Anchor)?
            + 1;
    }
    next.insert(target, request.id.to_owned());
    if next == ids {
        return Ok(());
    }
    for (position, id) in next.iter().enumerate() {
        match request.kind {
            "sections" => tx.execute(
                "UPDATE sections SET position=?,updated_at=? WHERE id=?",
                params![position as f64, clock::utc(tx)?, id],
            )?,
            "pins" => tx.execute(
                "UPDATE threads SET pin_order=? WHERE id=?",
                params![position as f64, id],
            )?,
            _ => tx.execute(
                "UPDATE threads SET section_order=? WHERE id=?",
                params![position as f64, id],
            )?,
        };
    }
    Ok(())
}

fn update_pin(
    tx: &Transaction<'_>,
    id: &str,
    pinned: Option<bool>,
    order: Option<f64>,
) -> Result<(), SidebarError> {
    if pinned.is_none() && order.is_none() {
        return Ok(());
    }
    let (current, mut position): (bool, Option<f64>) = tx.query_row(
        "SELECT pinned,pin_order FROM threads WHERE id=?",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let next = pinned.unwrap_or(current);
    if order.is_some_and(|value| !next || !value.is_finite() || value < 0.0) {
        return Err(SidebarError::Db(rusqlite::Error::IntegralValueOutOfRange(
            0, 0,
        )));
    }
    if next && !current {
        let count =
            tx.query_row::<i64, _, _>("SELECT count(*) FROM threads WHERE pinned=1", [], |row| {
                row.get(0)
            })?;
        if count >= 12 {
            return Err(SidebarError::PinLimit);
        }
        position = Some(tx.query_row(
            "SELECT COALESCE(max(pin_order)+1,0) FROM threads WHERE pinned=1",
            [],
            |row| row.get::<_, f64>(0),
        )?);
    }
    if order.is_some() {
        position = order;
    }
    if !next {
        position = None;
    }
    if next {
        tx.execute(
            "UPDATE threads SET section_id=NULL,section_order=NULL WHERE id=?",
            [id],
        )?;
    }
    tx.execute(
        "UPDATE threads SET pinned=?,pin_order=? WHERE id=?",
        params![next, position, id],
    )?;
    Ok(())
}

impl Store {
    pub fn sections(&self) -> rusqlite::Result<Vec<Section>> {
        let mut query = self
            .0
            .prepare(&format!("{SECTION_SELECT} ORDER BY s.position,s.id"))?;
        query.query_map([], scan_section)?.collect()
    }

    pub fn sidebar_changed(&self) -> Wake {
        self.2.events.watch("")
    }

    pub fn sidebar_events(&self, after: i64, limit: i64) -> rusqlite::Result<Vec<String>> {
        let mut query = self
            .0
            .prepare("SELECT data FROM sidebar_events WHERE seq>? ORDER BY seq LIMIT ?")?;
        query
            .query_map(params![after, limit.clamp(1, 500)], |row| row.get(0))?
            .collect()
    }

    pub fn create_section(
        &mut self,
        id: &str,
        name: &str,
        after: Option<&str>,
    ) -> Result<(Section, bool), SidebarError> {
        if id == UNASSIGNED {
            return Err(SidebarError::Fixed);
        }
        let name = section_name(name)?;
        let tx = self.0.transaction()?;
        let before = snapshot(&tx)?;
        match tx.query_row(
            &format!("{SECTION_SELECT} WHERE s.id<>? AND s.name=? COLLATE NOCASE"),
            params![UNASSIGNED, name],
            scan_section,
        ) {
            Ok(section) => return Ok((section, false)),
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(error) => return Err(error.into()),
        }
        let count = tx.query_row::<i64, _, _>(
            "SELECT count(*) FROM sections WHERE id<>?",
            [UNASSIGNED],
            |row| row.get(0),
        )?;
        if count >= 30 {
            return Err(SidebarError::Limit);
        }
        let now = clock::utc(&tx)?;
        tx.execute(
            "INSERT INTO sections(id,name,position,created_at,updated_at) \
             VALUES(?,?,(SELECT COALESCE(max(position)+1,0) FROM sections),?,?)",
            params![id, name, now, now],
        )?;
        if let Some(anchor) = after {
            reorder_tx(
                &tx,
                &SidebarOrder {
                    kind: "sections",
                    id,
                    after_id: Some(anchor),
                    ..Default::default()
                },
            )?;
        }
        let section = one_section(&tx, id)?;
        let label = format!("Created section 📁 {}", section.name);
        let changed = sidebar_commit_as(&tx, self.3.as_ref(), &label, before, None, &[])?;
        tx.commit()?;
        self.wake_sidebar(&changed);
        Ok((section, true))
    }

    pub fn update_section(
        &mut self,
        id: &str,
        name: Option<&str>,
        collapsed: Option<bool>,
    ) -> Result<Section, SidebarError> {
        if id == UNASSIGNED && name.is_some() {
            return Err(SidebarError::Fixed);
        }
        let tx = self.0.transaction()?;
        let before = snapshot(&tx)?;
        let mut section = one_section(&tx, id)?;
        let (old_name, old_collapsed) = (section.name.clone(), section.collapsed);
        if let Some(name) = name {
            section.name = section_name(name)?;
            let count = tx.query_row::<i64, _, _>(
                "SELECT count(*) FROM sections WHERE id<>? AND id<>? AND name=? COLLATE NOCASE",
                params![id, UNASSIGNED, section.name],
                |row| row.get(0),
            )?;
            if count != 0 {
                return Err(SidebarError::Taken);
            }
        }
        if let Some(collapsed) = collapsed {
            section.collapsed = collapsed;
        }
        if old_name == section.name && old_collapsed == section.collapsed {
            return Ok(section);
        }
        section.updated_at = clock::utc(&tx)?;
        tx.execute(
            "UPDATE sections SET name=?,collapsed=?,updated_at=? WHERE id=?",
            params![section.name, section.collapsed, section.updated_at, id],
        )?;
        let label = if old_name != section.name {
            format!("Renamed section 📁 {old_name} → {}", section.name)
        } else {
            format!("Updated section 📁 {}", section.name)
        };
        let changed = sidebar_commit_as(&tx, self.3.as_ref(), &label, before, None, &[])?;
        tx.commit()?;
        self.wake_sidebar(&changed);
        Ok(section)
    }

    /// Applies a grokbot manifest over the sidebar, or only reports what applying
    /// one would change while `apply` is false.
    pub fn import_sidebar(
        &mut self,
        source: &SidebarImport,
        apply: bool,
    ) -> Result<SidebarReport, SidebarError> {
        let mut report = SidebarReport::default();
        validate_import(source)?;
        let sections = source.sections.clone().unwrap_or_default();
        let wanted = source.pinned_thread_ids.clone().unwrap_or_default();
        let tx = self.0.transaction()?;
        let before = snapshot(&tx)?;
        let known: HashSet<String> = {
            let mut query = tx.prepare("SELECT id FROM threads")?;
            query
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<HashSet<String>>>()?
        };
        let mut extra = tx.query_row::<i64, _, _>(
            "SELECT count(*) FROM sections WHERE id<>?",
            [UNASSIGNED],
            |row| row.get(0),
        )?;
        for section in &sections {
            if section.id == AGENTS {
                continue;
            }
            match tx.query_row(
                "SELECT id FROM sections WHERE id<>? AND name=? COLLATE NOCASE",
                params![UNASSIGNED, section.name],
                |row| row.get::<_, String>(0),
            ) {
                Ok(current) => {
                    if current != section.id {
                        return Err(SidebarError::Taken);
                    }
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => {}
                Err(error) => return Err(error.into()),
            }
            let count = tx.query_row::<i64, _, _>(
                "SELECT count(*) FROM sections WHERE id=?",
                [&section.id],
                |row| row.get(0),
            )?;
            if count == 0 {
                extra += 1;
            }
        }
        if extra > 30 {
            return Err(SidebarError::Limit);
        }
        let pins: Vec<String> = {
            let mut query =
                tx.prepare("SELECT id FROM threads WHERE pinned=1 ORDER BY pin_order,id")?;
            query
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
        };
        let mut mentioned: HashSet<&str> = HashSet::new();
        for section in &sections {
            mentioned.extend(
                section
                    .thread_ids
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(String::as_str),
            );
        }
        mentioned.extend(wanted.iter().map(String::as_str));
        let mut pin_count = wanted
            .iter()
            .filter(|id| known.contains(id.as_str()))
            .count();
        pin_count += pins
            .iter()
            .filter(|id| !mentioned.contains(id.as_str()))
            .count();
        if pin_count > 12 {
            return Err(SidebarError::PinLimit);
        }
        for (position, section) in sections.iter().enumerate() {
            let owner = (section.id != AGENTS).then_some(section.id.as_str());
            if owner.is_some() {
                report.sections += 1;
                if apply {
                    let now = clock::utc(&tx)?;
                    tx.execute(
                        "INSERT INTO sections(id,name,position,collapsed,created_at,updated_at) \
                         VALUES(?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET \
                         name=excluded.name,position=excluded.position,\
                         collapsed=excluded.collapsed,updated_at=excluded.updated_at",
                        params![
                            section.id,
                            section.name,
                            position as f64,
                            section.collapsed,
                            now,
                            now
                        ],
                    )?;
                }
            }
            for (order, id) in section
                .thread_ids
                .as_deref()
                .unwrap_or_default()
                .iter()
                .enumerate()
            {
                if !known.contains(id) {
                    report.unresolved_ids.push(id.clone());
                    continue;
                }
                report.placements += 1;
                if apply {
                    tx.execute(
                        "UPDATE threads SET pinned=0,pin_order=NULL,section_id=?,section_order=? \
                         WHERE id=?",
                        params![owner, order as f64, id],
                    )?;
                }
            }
        }
        for (order, id) in wanted.iter().enumerate() {
            if !known.contains(id) {
                report.unresolved_ids.push(id.clone());
                continue;
            }
            report.pins += 1;
            if apply {
                tx.execute(
                    "UPDATE threads SET pinned=1,pin_order=?,section_id=NULL,section_order=NULL \
                     WHERE id=?",
                    params![order as f64, id],
                )?;
            }
        }
        if !apply {
            return Ok(report);
        }
        for section in &sections {
            let owner = (section.id != AGENTS).then_some(section.id.as_str());
            let rest: Vec<String> = {
                let mut query = tx.prepare(
                    "SELECT id FROM threads WHERE pinned=0 AND section_id IS ? \
                     ORDER BY section_order,id",
                )?;
                query
                    .query_map(params![owner], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?
            };
            let mut position = section.thread_ids.as_deref().unwrap_or_default().len() as f64;
            for id in rest {
                if !mentioned.contains(id.as_str()) {
                    tx.execute(
                        "UPDATE threads SET section_order=? WHERE id=?",
                        params![position, id],
                    )?;
                    position += 1.0;
                }
            }
        }
        let mut order = wanted.len() as f64;
        for id in &pins {
            if !mentioned.contains(id.as_str()) {
                tx.execute(
                    "UPDATE threads SET pin_order=? WHERE id=?",
                    params![order, id],
                )?;
                order += 1.0;
            }
        }
        let imported: HashSet<&str> = sections.iter().map(|section| section.id.as_str()).collect();
        let stored: Vec<String> = {
            let mut query = tx.prepare("SELECT id FROM sections ORDER BY position,id")?;
            query
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
        };
        let mut position = sections.len() as f64;
        for id in stored {
            if !imported.contains(id.as_str()) {
                tx.execute(
                    "UPDATE sections SET position=? WHERE id=?",
                    params![position, id],
                )?;
                position += 1.0;
            }
        }
        let data = serde_json::to_string(source).map_err(|_| SidebarError::Encode)?;
        tx.execute(
            "INSERT INTO sidebar_sources(source,data,updated_at) VALUES(?,?,?) \
             ON CONFLICT(source) DO UPDATE SET data=excluded.data,updated_at=excluded.updated_at",
            params![source.source, data, clock::utc(&tx)?],
        )?;
        let changed = sidebar_commit(&tx, before, None, &[])?;
        tx.commit()?;
        self.wake_sidebar(&changed);
        report.applied = true;
        Ok(report)
    }

    /// The manifest a source stored when its layout was last applied.
    pub fn sidebar_source(&self, source: &str) -> Result<SidebarImport, SidebarError> {
        let data = self.0.query_row(
            "SELECT data FROM sidebar_sources WHERE source=?",
            [source],
            |row| row.get::<_, String>(0),
        )?;
        serde_json::from_str(&data).map_err(|_| SidebarError::Encode)
    }

    /// Whether a section row exists, as checking a delete's target does.
    pub fn has_section(&self, id: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM sections WHERE id=?)",
            [id],
            |row| row.get(0),
        )
    }

    /// A section's chats in the order the server lists threads, each with whether
    /// it is the bot's own profile chat.
    pub fn section_chats(&self, id: &str) -> rusqlite::Result<Vec<(String, bool)>> {
        let mut query = self.0.prepare(
            "SELECT t.id,t.id=t.agent_id FROM threads t JOIN agents a ON a.id=t.agent_id
             WHERE t.section_id=?
             ORDER BY t.pinned DESC,t.pin_order,CASE t.id WHEN 'assistant' THEN 0 ELSE 1 END,t.id",
        )?;
        query
            .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    }

    pub fn delete_section(&mut self, id: &str) -> Result<Vec<String>, SidebarError> {
        if id == UNASSIGNED {
            return Err(SidebarError::Fixed);
        }
        let tx = self.0.transaction()?;
        let before = snapshot(&tx)?;
        let section = one_section(&tx, id)?;
        let returned = {
            let mut query =
                tx.prepare("SELECT id FROM threads WHERE section_id=? ORDER BY section_order,id")?;
            query
                .query_map([id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
        };
        tx.execute(
            "UPDATE threads SET section_id=NULL,section_order=NULL WHERE section_id=?",
            [id],
        )?;
        tx.execute("DELETE FROM sections WHERE id=?", [id])?;
        let label = format!(
            "Deleted section 📁 {} · {} chats returned",
            section.name,
            returned.len()
        );
        let changed = sidebar_commit_as(
            &tx,
            self.3.as_ref(),
            &label,
            before,
            Some(&section),
            &returned,
        )?;
        tx.commit()?;
        self.wake_sidebar(&changed);
        Ok(returned)
    }

    pub fn place_thread(
        &mut self,
        id: &str,
        request: &PlacementRequest<'_>,
    ) -> Result<(), SidebarError> {
        let section_id = request.section_id.filter(|id| *id != UNASSIGNED);
        let tx = self.0.transaction()?;
        let before = snapshot(&tx)?;
        let (mut pinned, mut section): (bool, Option<String>) = tx.query_row(
            "SELECT pinned,section_id FROM threads WHERE id=?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if request.section_set && pinned && request.pinned.unwrap_or(true) {
            return Err(SidebarError::ChatPinned);
        }
        if request.section_set && section_id.is_some() {
            if request.pinned == Some(true) {
                return Err(SidebarError::Placement);
            }
            let exists = tx.query_row::<i64, _, _>(
                "SELECT count(*) FROM sections WHERE id=?",
                [section_id.unwrap()],
                |row| row.get(0),
            )?;
            if exists == 0 {
                return Err(SidebarError::SectionMissing);
            }
        }
        update_pin(&tx, id, request.pinned, None)?;
        if let Some(value) = request.pinned {
            pinned = value;
        }
        let moved = (section.is_none()) != (section_id.is_none())
            || section
                .as_deref()
                .zip(section_id)
                .is_some_and(|(current, next)| current != next);
        if request.section_set && !pinned && moved {
            section = section_id.map(str::to_owned);
            tx.execute(
                "UPDATE threads SET section_id=?,\
                 section_order=(SELECT COALESCE(max(section_order)+1,0) FROM threads WHERE section_id IS ?) \
                 WHERE id=?",
                params![&section, &section, id],
            )?;
        }
        if request.before_id.is_some() || request.after_id.is_some() {
            let (kind, anchor_section) = if pinned {
                ("pins", None)
            } else {
                ("chats", section.as_deref())
            };
            reorder_tx(
                &tx,
                &SidebarOrder {
                    kind,
                    id,
                    section_id: anchor_section,
                    before_id: request.before_id,
                    after_id: request.after_id,
                },
            )?;
        }
        let title: String = tx.query_row(
            "SELECT COALESCE(NULLIF(t.title,''),json_extract(a.data,'$.name'),t.id) \
             FROM threads t JOIN agents a ON a.id=t.agent_id WHERE t.id=?",
            [id],
            |row| row.get(0),
        )?;
        let mut label = "Reordered chats".to_owned();
        if request.pinned.is_some() {
            label = format!("{} {title}", if pinned { "Pinned" } else { "Unpinned" });
        } else if request.section_set {
            label = format!("Moved {title} to main list");
            if let Some(section) = &section {
                label = format!("Moved {title} to {}", one_section(&tx, section)?.name);
            }
        }
        let changed = sidebar_commit_as(&tx, self.3.as_ref(), &label, before, None, &[])?;
        tx.commit()?;
        self.wake_sidebar(&changed);
        Ok(())
    }

    /// Marks the bot and run that make the next sidebar changes, or clears them.
    pub fn sidebar_actor(&mut self, actor: Option<SidebarActor>) {
        self.3 = actor;
    }

    pub fn reorder_sidebar(&mut self, request: &SidebarOrder<'_>) -> Result<f64, SidebarError> {
        let tx = self.0.transaction()?;
        let before = snapshot(&tx)?;
        reorder_tx(&tx, request)?;
        let order = match request.kind {
            "sections" => tx.query_row(
                "SELECT position FROM sections WHERE id=?",
                [request.id],
                |row| row.get::<_, f64>(0),
            )?,
            "pins" => tx.query_row(
                "SELECT pin_order FROM threads WHERE id=?",
                [request.id],
                |row| row.get::<_, f64>(0),
            )?,
            _ => tx.query_row(
                "SELECT COALESCE(section_order,0) FROM threads WHERE id=?",
                [request.id],
                |row| row.get::<_, f64>(0),
            )?,
        };
        let label = format!("Reordered {}", request.kind);
        let changed = sidebar_commit_as(&tx, self.3.as_ref(), &label, before, None, &[])?;
        tx.commit()?;
        self.wake_sidebar(&changed);
        Ok(order)
    }

    pub(crate) fn wake_sidebar(&self, changed: &[String]) {
        self.2.events.notify("");
        for thread in changed {
            self.2.events.notify(thread);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fresh() -> Store {
        let db = crate::migrate::open_schema(Path::new(":memory:")).unwrap();
        db.execute_batch(
            "INSERT INTO agents(id,data) VALUES('assistant','{\"id\":\"assistant\",\"name\":\"Polly\"}');
             INSERT INTO threads(id,agent_id) VALUES('assistant','assistant');
             INSERT INTO threads(id,agent_id) VALUES('work','assistant');",
        )
        .unwrap();
        Store::new(db)
    }

    fn place<'a>(
        pinned: Option<bool>,
        section: Option<&'a str>,
        before: Option<&'a str>,
        after: Option<&'a str>,
    ) -> PlacementRequest<'a> {
        PlacementRequest {
            pinned,
            section_id: section,
            section_set: section.is_some(),
            before_id: before,
            after_id: after,
        }
    }

    #[test]
    fn create_reuses_case_insensitive_names_and_validates_them() {
        let mut store = fresh();
        let initial = store.sections().unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].id, UNASSIGNED);

        let (alpha, created) = store.create_section("s1", " Alpha ", None).unwrap();
        assert!(created);
        assert_eq!((alpha.name.as_str(), alpha.order), ("Alpha", 1.0));
        let (reuse, created) = store.create_section("s2", "alpha", None).unwrap();
        assert!(!created);
        assert_eq!(reuse.id, "s1");
        assert_eq!(store.sidebar_events(0, 10).unwrap().len(), 1);

        let long = "x".repeat(41);
        for name in ["", "  ", &long, "a\nb"] {
            assert!(matches!(
                store.create_section("s3", name, None),
                Err(SidebarError::Name)
            ));
        }
        assert!(matches!(
            store.create_section(UNASSIGNED, "Fixed", None),
            Err(SidebarError::Fixed)
        ));

        let (beta, created) = store.create_section("s2", "Beta", None).unwrap();
        assert!(created);
        assert_eq!(beta.order, 2.0);

        // An unchanged rename returns the section without another event.
        let same = store.update_section("s1", Some("Alpha"), None).unwrap();
        assert_eq!(same.id, "s1");
        assert_eq!(store.sidebar_events(0, 10).unwrap().len(), 2);

        assert!(matches!(
            store.update_section("s1", Some("BETA"), None),
            Err(SidebarError::Taken)
        ));
        assert!(matches!(
            store.update_section(UNASSIGNED, Some("x"), None),
            Err(SidebarError::Fixed)
        ));
        assert_eq!(
            store
                .update_section(UNASSIGNED, None, Some(true))
                .unwrap()
                .collapsed,
            true
        );
        assert_eq!(
            store
                .update_section("s1", Some("Alpha2"), None)
                .unwrap()
                .name,
            "Alpha2"
        );
        let events: Vec<serde_json::Value> = store
            .sidebar_events(0, 10)
            .unwrap()
            .iter()
            .map(|raw| serde_json::from_str(raw).unwrap())
            .collect();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["changedThreadIDs"], serde_json::json!([]));
        let names: Vec<&str> = events[3]["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|section| section["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Unassigned", "Alpha2", "Beta"]);
    }

    #[test]
    fn placement_pinning_and_reorder_emit_one_diff_event_each() {
        let mut store = fresh();
        store.create_section("s1", "Work", None).unwrap();
        store
            .place_thread("work", &place(None, Some("s1"), None, None))
            .unwrap();
        let last: serde_json::Value =
            serde_json::from_str(store.sidebar_events(0, 10).unwrap().last().unwrap()).unwrap();
        assert_eq!(last["changedThreadIDs"], serde_json::json!(["work"]));
        assert_eq!(last["placements"][0]["threadID"], "work");
        assert_eq!(last["placements"][0]["sectionID"], "s1");
        assert_eq!(last["placements"][0]["sectionOrder"].as_f64(), Some(0.0));

        // A missing thread, section or anchor answers with its own rejection.
        assert!(matches!(
            store.place_thread("ghost", &place(None, Some("s1"), None, None)),
            Err(SidebarError::Missing)
        ));
        assert!(matches!(
            store.place_thread("work", &place(None, Some("nope"), None, None)),
            Err(SidebarError::SectionMissing)
        ));

        // A chat cannot be pinned and moved at once, or moved into one while pinned.
        assert!(matches!(
            store.place_thread("work", &place(Some(true), Some("s1"), None, None)),
            Err(SidebarError::Placement)
        ));
        store
            .place_thread("work", &place(Some(true), None, None, None))
            .unwrap();
        assert!(matches!(
            store.place_thread("work", &place(None, Some("s1"), None, None)),
            Err(SidebarError::ChatPinned)
        ));
        store
            .place_thread("work", &place(Some(false), None, None, None))
            .unwrap();

        let order = store
            .reorder_sidebar(&SidebarOrder {
                kind: "chats",
                id: "assistant",
                section_id: None,
                after_id: Some("work"),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(order, 1.0);
        // Anchoring within the wrong list or against a missing item fails closed.
        assert!(matches!(
            store.reorder_sidebar(&SidebarOrder {
                kind: "chats",
                id: "assistant",
                section_id: Some("s1"),
                after_id: Some("work"),
                ..Default::default()
            }),
            Err(SidebarError::Missing)
        ));
        assert!(matches!(
            store.reorder_sidebar(&SidebarOrder {
                kind: "sections",
                id: "s1",
                after_id: Some("ghost"),
                ..Default::default()
            }),
            Err(SidebarError::Anchor)
        ));
        assert!(matches!(
            store.reorder_sidebar(&SidebarOrder {
                kind: "sections",
                id: "s1",
                before_id: Some(UNASSIGNED),
                after_id: Some(UNASSIGNED),
                ..Default::default()
            }),
            Err(SidebarError::Anchor)
        ));
        let moved = store
            .reorder_sidebar(&SidebarOrder {
                kind: "sections",
                id: "s1",
                after_id: Some(UNASSIGNED),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(moved, 1.0);
    }

    #[test]
    fn delete_returns_chats_and_records_an_audit_row() {
        let mut store = fresh();
        store.create_section("s1", "Work", None).unwrap();
        store
            .place_thread("work", &place(None, Some("s1"), None, None))
            .unwrap();
        assert!(matches!(
            store.delete_section(UNASSIGNED),
            Err(SidebarError::Fixed)
        ));
        assert!(matches!(
            store.delete_section("ghost"),
            Err(SidebarError::Missing)
        ));
        let returned = store.delete_section("s1").unwrap();
        assert_eq!(returned, ["work"]);
        let audit: i64 = store
            .0
            .query_row("SELECT count(*) FROM sidebar_audit", [], |row| row.get(0))
            .unwrap();
        assert_eq!(audit, 1);
        let section: String = store
            .0
            .query_row("SELECT section FROM sidebar_audit", [], |row| row.get(0))
            .unwrap();
        assert!(section.contains(r#""name":"Work""#));
        let last: serde_json::Value =
            serde_json::from_str(store.sidebar_events(0, 10).unwrap().last().unwrap()).unwrap();
        assert_eq!(last["changedThreadIDs"], serde_json::json!(["work"]));
        assert!(last["placements"][0]["sectionID"].is_null());
        let remaining = store
            .0
            .query_row::<String, _, _>(
                "SELECT COALESCE(section_id,'') FROM threads WHERE id='work'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, "");
    }
}
