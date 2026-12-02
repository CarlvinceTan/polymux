use crate::Store;
use serde::Serialize;

#[derive(Serialize)]
pub struct SidebarSnapshot {
    cursor: i64,
    sections: Vec<Section>,
    placements: Vec<Placement>,
}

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
struct Placement {
    #[serde(rename = "threadID")]
    thread_id: String,
    pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pin_order: Option<f64>,
    #[serde(rename = "sectionID", skip_serializing_if = "Option::is_none")]
    section_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    section_order: Option<f64>,
}

impl Store {
    pub fn sidebar(&mut self) -> rusqlite::Result<SidebarSnapshot> {
        let tx = self.0.transaction()?;
        let cursor = tx.query_row(
            "SELECT COALESCE(max(seq),0) FROM sidebar_events",
            [],
            |row| row.get(0),
        )?;
        let sections = {
            let mut query = tx.prepare(
                "SELECT s.id,s.name,s.position,s.collapsed,s.created_at,s.updated_at,
                (SELECT count(*) FROM threads t WHERE t.pinned=0
                 AND (t.section_id=s.id OR (s.id='__unassigned__' AND t.section_id IS NULL)))
                FROM sections s ORDER BY s.position,s.id",
            )?;
            query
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
                .collect::<Result<_, _>>()?
        };
        let placements = {
            let mut query = tx.prepare(
                "SELECT id,pinned,pin_order,section_id,section_order FROM threads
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
                .collect::<Result<_, _>>()?
        };
        tx.commit()?;
        Ok(SidebarSnapshot {
            cursor,
            sections,
            placements,
        })
    }
}
