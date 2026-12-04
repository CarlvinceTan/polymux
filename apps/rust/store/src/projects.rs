//! Go's `projects` and `project_members` tables: a named memory space bots join.
use crate::{JournalError, Store};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Project {
    pub slug: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub members: Vec<String>,
}

#[derive(Debug)]
pub enum ProjectError {
    /// Go's `ErrProjectSlug`.
    Slug,
    /// Go's `ErrProjectMissing`.
    Missing,
    Failed,
}

impl From<rusqlite::Error> for ProjectError {
    fn from(_: rusqlite::Error) -> Self {
        ProjectError::Failed
    }
}

impl From<JournalError> for ProjectError {
    fn from(_: JournalError) -> Self {
        ProjectError::Failed
    }
}

/// Go's `ValidSlug`: a short kebab-case id.
pub fn valid_slug(slug: &str) -> bool {
    slug.len() <= 64
        && !slug.is_empty()
        && slug.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

impl Store {
    /// Go's `CreateProject`: create or keep, then join. Reports whether it created.
    pub fn create_project(
        &mut self,
        agent: &str,
        slug: &str,
        name: &str,
        description: &str,
    ) -> Result<bool, ProjectError> {
        if !valid_slug(slug) {
            return Err(ProjectError::Slug);
        }
        let tx = self.0.transaction()?;
        let created = tx.execute(
            "INSERT OR IGNORE INTO projects(slug,name,description) VALUES(?,?,?)",
            params![slug, name, description],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO project_members(slug,agent_id) VALUES(?,?)",
            params![slug, agent],
        )?;
        tx.commit()?;
        Ok(created == 1)
    }

    /// Go's `JoinProject`: the project must already exist.
    pub fn join_project(&mut self, agent: &str, slug: &str) -> Result<(), ProjectError> {
        let exists: i64 = self.0.query_row(
            "SELECT count(*) FROM projects WHERE slug=?",
            [slug],
            |row| row.get(0),
        )?;
        if exists == 0 {
            return Err(ProjectError::Missing);
        }
        self.0.execute(
            "INSERT OR IGNORE INTO project_members(slug,agent_id) VALUES(?,?)",
            params![slug, agent],
        )?;
        Ok(())
    }

    /// Go's `LeaveProject`: leaving a project you are not in is not an error.
    pub fn leave_project(&mut self, agent: &str, slug: &str) -> rusqlite::Result<()> {
        self.0.execute(
            "DELETE FROM project_members WHERE slug=? AND agent_id=?",
            params![slug, agent],
        )?;
        Ok(())
    }

    /// Go's `Projects`: every project with its member IDs, by slug then member.
    pub fn projects(&self) -> rusqlite::Result<Vec<Project>> {
        let mut query = self.0.prepare(
            "SELECT p.slug,p.name,p.description,m.agent_id FROM projects p
             LEFT JOIN project_members m ON m.slug=p.slug ORDER BY p.slug,m.agent_id",
        )?;
        let mut out: Vec<Project> = Vec::new();
        for row in query.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })? {
            let (slug, name, description, member) = row?;
            if out.last().is_none_or(|last| last.slug != slug) {
                out.push(Project {
                    slug,
                    name,
                    description,
                    members: Vec::new(),
                });
            }
            if let Some(member) = member {
                out.last_mut().expect("pushed above").members.push(member);
            }
        }
        Ok(out)
    }

    /// The projects `agent` has joined, by slug.
    pub fn joined_projects(&self, agent: &str) -> rusqlite::Result<Vec<Project>> {
        Ok(self
            .projects()?
            .into_iter()
            .filter(|project| project.members.iter().any(|member| member == agent))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        let store = Store::new(rusqlite::Connection::open_in_memory().unwrap());
        store
            .0
            .execute_batch(
                "CREATE TABLE projects(slug TEXT PRIMARY KEY,name TEXT NOT NULL,description TEXT NOT NULL DEFAULT '');
                 CREATE TABLE project_members(slug TEXT NOT NULL REFERENCES projects(slug),
                    agent_id TEXT NOT NULL,PRIMARY KEY(slug,agent_id));",
            )
            .unwrap();
        store
    }

    #[test]
    fn creates_joins_leaves_and_lists() {
        let mut store = store();
        assert!(store.create_project("a", "launch", "Launch", "").unwrap());
        assert!(!store.create_project("b", "launch", "Other", "").unwrap());
        store.join_project("b", "launch").unwrap();
        let projects = store.projects().unwrap();
        assert_eq!(
            projects,
            vec![Project {
                slug: "launch".into(),
                name: "Launch".into(),
                description: String::new(),
                members: vec!["a".into(), "b".into()],
            }]
        );
        assert_eq!(store.joined_projects("b").unwrap(), projects);
        store.leave_project("b", "launch").unwrap();
        assert!(store.joined_projects("b").unwrap().is_empty());
        assert_eq!(store.projects().unwrap()[0].members, vec!["a".to_owned()]);
    }

    #[test]
    fn validates_slugs_and_joins() {
        for slug in [
            "",
            "Upper",
            "two words",
            "-lead",
            "trail-",
            "two--dash",
            &"x".repeat(65),
        ] {
            assert!(!valid_slug(slug), "{slug:?}");
            assert!(matches!(
                Store::new(rusqlite::Connection::open_in_memory().unwrap())
                    .create_project("a", slug, "Name", ""),
                Err(ProjectError::Slug)
            ));
        }
        for slug in ["launch", "q3-plan", "a1"] {
            assert!(valid_slug(slug), "{slug:?}");
        }
        let mut store = store();
        assert!(matches!(
            store.join_project("a", "absent"),
            Err(ProjectError::Missing)
        ));
    }
}
