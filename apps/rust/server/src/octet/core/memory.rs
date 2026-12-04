//! Go's `save_memory`, `recall_memory` and `forget_memory`, with the pooled
//! shards and ranking its turn context uses.
use super::{Core, emit, memory_scope};
use crate::octet::Result;
use polymux_store::{Document, MemoryError};
use serde::Deserialize;
use serde_json::{json, value::RawValue};

pub(super) fn shared_scope() -> String {
    "_shared".to_owned()
}

pub(super) fn project_scope(slug: &str) -> String {
    format!("_project:{slug}")
}

pub(super) fn execute(core: &mut Core<'_>, action: &str, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        name: String,
        text: String,
        revision: Option<String>,
        query: String,
        shared: bool,
        project: String,
        tier: String,
    }
    let input: Input = serde_json::from_str(args.get())?;
    let owner = core.run.agent_id.clone();
    if input.shared && !input.project.is_empty() {
        return Err("choose shared or project, not both".into());
    }
    let pooled = input.shared || !input.project.is_empty();
    let scope = if input.shared {
        shared_scope()
    } else if !input.project.is_empty() {
        let joined = core.store.joined_projects(&owner)?;
        if !joined.iter().any(|project| project.slug == input.project) {
            return Err("join that project with manage_projects first".into());
        }
        project_scope(&input.project)
    } else {
        memory_scope(core)?
    };
    if pooled && action != "recall" && !input.revision.as_deref().unwrap_or_default().is_empty() {
        own_pooled(
            core,
            &owner,
            &scope,
            &input.name,
            input.revision.as_deref().unwrap(),
        )?;
    }
    match action {
        "recall" => {
            if input.query.len() > 2048 {
                return Err("memory query too long".into());
            }
            let documents = if pooled {
                pooled_shards(core, &scope)?
            } else {
                core.memory.list(&owner, &scope).map_err(memory_error)?
            };
            let query = input.query.trim().to_lowercase();
            let mut selected = Vec::new();
            let mut budget = 32_768usize;
            for document in documents {
                if !query.is_empty()
                    && !format!("{} {}", document.name, document.text)
                        .to_lowercase()
                        .contains(&query)
                {
                    continue;
                }
                let data = serde_json::to_string(&document)?;
                if data.len() + 1 > budget {
                    break;
                }
                budget -= data.len() + 1;
                selected.push(document);
            }
            emit(&selected)
        }
        "save" => {
            let revision = input
                .revision
                .as_deref()
                .ok_or("memory revision is required")?;
            let source = core
                .run
                .source_message_id
                .clone()
                .unwrap_or_else(|| core.run.id.clone());
            let document = core
                .memory
                .save(
                    &owner,
                    &scope,
                    Document {
                        name: input.name,
                        text: input.text,
                        revision: revision.to_owned(),
                        source,
                        tier: input.tier,
                        ..Default::default()
                    },
                )
                .map_err(memory_error)?;
            core.store.activity(
                &core.run.conversation_id,
                "memory.saved",
                &document.name,
                &document.text,
            )?;
            emit(&document)
        }
        _ => {
            let revision = input
                .revision
                .as_deref()
                .ok_or("memory revision is required")?;
            core.memory
                .forget(&owner, &scope, &input.name, revision)
                .map_err(memory_error)?;
            core.store.activity(
                &core.run.conversation_id,
                "memory.deleted",
                &input.name,
                &input.name,
            )?;
            emit(&json!({"forgotten": true}))
        }
    }
}

/// Go's `pooledMemory`: every bot's shard of a pool, newest first.
fn pooled_shards(core: &mut Core<'_>, scope: &str) -> Result<Vec<Document>> {
    let mut merged = Vec::new();
    for agent in core.store.agents()? {
        let name = if agent.name().is_empty() {
            agent.id().to_owned()
        } else {
            agent.name().to_owned()
        };
        for mut document in core.memory.list(agent.id(), scope).map_err(memory_error)? {
            document.agent = name.clone();
            merged.push(document);
        }
    }
    merged.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(merged)
}

/// Go's `ownPooled`: explain an edit aimed at another bot's shared fact.
fn own_pooled(
    core: &mut Core<'_>,
    owner: &str,
    scope: &str,
    name: &str,
    revision: &str,
) -> Result<()> {
    let own = core.memory.list(owner, scope).map_err(memory_error)?;
    if own.iter().any(|document| document.name == name) {
        return Ok(());
    }
    if pooled_shards(core, scope)?
        .iter()
        .any(|document| document.name == name && document.revision == revision)
    {
        return Err(
            "another bot recorded this fact; save a corrected fact under a new name instead".into(),
        );
    }
    Ok(())
}

fn memory_error(error: MemoryError) -> Box<dyn std::error::Error + Send + Sync> {
    match error {
        MemoryError::Conflict => "memory revision conflict; recall before editing".into(),
        MemoryError::Owned => {
            "another bot recorded this fact; save a corrected fact under a new name instead".into()
        }
        MemoryError::Invalid(text) => text.into(),
        MemoryError::Failed => "memory store failed".into(),
    }
}
