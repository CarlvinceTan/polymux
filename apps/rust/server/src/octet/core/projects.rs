//! Go's `manage_projects`: list, create, join or leave a shared memory space.
use super::{Core, emit};
use crate::octet::Result;
use polymux_store::ProjectError;
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::collections::HashMap;

pub(super) fn execute(core: &mut Core<'_>, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        action: String,
        slug: String,
        name: String,
        description: String,
    }
    let input: Input = serde_json::from_str(args.get())?;
    let owner = core.run.agent_id.clone();
    match input.action.as_str() {
        "create" => {
            let name = input.name.trim().to_owned();
            if name.is_empty() || name.len() > 128 || input.description.len() > 1024 {
                return Err("a project needs a name of at most 128 bytes".into());
            }
            let created = core
                .store
                .create_project(&owner, &input.slug, &name, input.description.trim())
                .map_err(project_error)?;
            emit(&json!({"slug": input.slug, "created": created, "joined": true}))
        }
        "join" => {
            core.store
                .join_project(&owner, &input.slug)
                .map_err(project_error)?;
            emit(&json!({"slug": input.slug, "joined": true}))
        }
        "leave" => {
            core.store.leave_project(&owner, &input.slug)?;
            emit(&json!({"slug": input.slug, "joined": false}))
        }
        "list" => {
            let projects = core.store.projects()?;
            let names: HashMap<String, String> = core
                .store
                .agents()?
                .into_iter()
                .map(|agent| {
                    let name = if agent.name().is_empty() {
                        agent.id().to_owned()
                    } else {
                        agent.name().to_owned()
                    };
                    (agent.id().to_owned(), name)
                })
                .collect();
            let listed: Vec<Listed> = projects
                .into_iter()
                .map(|project| {
                    let joined = project.members.iter().any(|member| member == &owner);
                    Listed {
                        slug: project.slug,
                        name: project.name,
                        description: project.description,
                        members: project
                            .members
                            .iter()
                            .map(|id| names.get(id).cloned().unwrap_or_else(|| id.clone()))
                            .collect(),
                        joined,
                    }
                })
                .collect();
            emit(&listed)
        }
        _ => Err("invalid project action".into()),
    }
}

/// Go's `listed` struct: the project plus whether this bot joined it.
#[derive(serde::Serialize)]
struct Listed {
    slug: String,
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
    members: Vec<String>,
    joined: bool,
}

fn project_error(error: ProjectError) -> Box<dyn std::error::Error + Send + Sync> {
    match error {
        ProjectError::Slug => "project slug must be a short kebab-case id".into(),
        ProjectError::Missing => "no project with that slug exists; create it first".into(),
        ProjectError::Failed => "project store failed".into(),
    }
}
