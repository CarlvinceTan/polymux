//! Go's bot management (`update_agent`, `create_agent`, `delete_agent`) and
//! `select_model`.
use super::{Manage, Result, emit};
use crate::read::DEFAULT_PROMPT;
use polymux_store::{
    AgentEdit, Avatar, CreateError, NewAgent, Thread, ThreadError, default_avatar,
};
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::path::Path;

pub(super) fn agent(manage: &mut Manage<'_>, action: &str, args: &RawValue) -> Result<String> {
    let mut input: Input = serde_json::from_str(args.get())?;
    if action == "delete" && input.agent_id.is_empty() {
        return Err("provide the bot ID to delete".into());
    }
    if input.agent_id.is_empty() {
        input.agent_id = manage.run.agent_id.clone();
    }
    if let Some(role) = &input.role {
        input.role = Some(super::role_title(role));
    }
    match action {
        "create" => create(manage, input),
        "update" => update(manage, input),
        _ => {
            if manage.store.profile(&input.agent_id)?.is_none() {
                return Err("sql: no rows in result set".into());
            }
            if !manage.removals.contains(&input.agent_id) {
                manage.removals.push(input.agent_id.clone());
            }
            emit(&json!({"agent_id": input.agent_id, "status": "scheduled"}))
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Input {
    agent_id: String,
    name: Option<String>,
    role: Option<String>,
    prompt: Option<String>,
    initial_task: Option<String>,
    task_delegation: Option<bool>,
    workspace: Option<String>,
    shape: Option<String>,
    color: Option<String>,
    expression: Option<String>,
    model: Option<String>,
    provider: Option<String>,
}

fn update(manage: &mut Manage<'_>, input: Input) -> Result<String> {
    let avatar = match (&input.shape, &input.color, &input.expression) {
        (None, None, None) => None,
        _ => {
            let profile = manage
                .store
                .profile(&input.agent_id)?
                .ok_or("Agent not found.")?;
            let mut design = profile
                .agent
                .avatar()
                .cloned()
                .unwrap_or_else(default_avatar);
            if let Some(shape) = &input.shape {
                design.shape.clone_from(shape);
            }
            if let Some(color) = &input.color {
                design.color.clone_from(color);
            }
            if let Some(expression) = &input.expression {
                design.expression.clone_from(expression);
            }
            if !valid_avatar(&design) {
                return Err("Invalid agent profile.".into());
            }
            Some(design)
        }
    };
    let role = input.role.as_deref();
    let prompt = input.prompt.as_deref().map(custom_prompt);
    if input
        .name
        .as_deref()
        .is_some_and(|name| name.trim().is_empty() || name.len() > 128)
        || role.is_some_and(|role| role.len() > 256)
        || prompt.as_deref().is_some_and(|prompt| prompt.len() > 64000)
    {
        return Err("Invalid agent profile.".into());
    }
    let workspace = match input.workspace.as_deref() {
        None => None,
        Some(path) => {
            let trimmed = path.trim();
            if !trimmed.is_empty() && (trimmed.len() > 4096 || !trimmed.starts_with('/')) {
                return Err("Invalid agent profile.".into());
            }
            Some(trimmed)
        }
    };
    let saved = manage.store.edit_agent(
        &input.agent_id,
        AgentEdit {
            name: input.name.as_deref(),
            role,
            prompt: prompt.as_deref(),
            workspace,
            provider: None,
            model: None,
            reasoning: None,
            fallback: None,
            avatar,
            task_delegation: input.task_delegation,
        },
    )?;
    let Some(saved) = saved else {
        return Err("Agent not found.".into());
    };
    // Go echoes what the editor should show, so a cleared editor stays clear.
    let shown = match &input.prompt {
        Some(prompt) => prompt.trim().to_owned(),
        None => {
            let stored = manage
                .store
                .profile(&input.agent_id)?
                .map(|profile| profile.prompt)
                .unwrap_or_default();
            if stored.trim().is_empty() {
                DEFAULT_PROMPT.trim_end_matches('\n').to_owned()
            } else {
                stored
            }
        }
    };
    let prompt = json!(&shown).to_string();
    match input.task_delegation {
        Some(enabled) => Ok(format!(
            "{{\"profile\":{{\"agent\":{saved},\"prompt\":{prompt}}},\"task_delegation\":{enabled}}}"
        )),
        None => Ok(format!("{{\"agent\":{saved},\"prompt\":{prompt}}}")),
    }
}

fn create(manage: &mut Manage<'_>, input: Input) -> Result<String> {
    // A first task has no parent run, so it would start free of this chat's rules.
    if input.initial_task.is_some()
        && crate::serve::plugins_api::gated(
            manage.store,
            std::slice::from_ref(&manage.run.conversation_id),
        )
    {
        return Err("this chat's rules don't let a new bot start work alone; create it without initial_task, then message it".into());
    }
    let name = input.name.as_deref().unwrap_or_default().trim().to_owned();
    let name = if name.is_empty() {
        crate::serve::agents_api::random_name()
    } else {
        name
    };
    let creator = manage
        .store
        .profile(&manage.run.agent_id)?
        .map(|profile| {
            (
                profile.agent.id().to_owned(),
                profile.agent.name().to_owned(),
            )
        })
        .ok_or("Agent not found.")?;
    let role = input.role.as_deref().unwrap_or_default().trim().to_owned();
    let prompt = start_prompt(input.prompt.as_deref().unwrap_or_default());
    if name.len() > 128
        || role.len() > 256
        || prompt.len() > 64000
        || input
            .initial_task
            .as_deref()
            .is_some_and(|task| task.len() > 64000)
    {
        return Err("Enter an agent name and keep its profile within the size limit.".into());
    }
    let avatar = match (&input.shape, &input.color, &input.expression) {
        (None, None, None) => default_avatar(),
        _ => {
            let mut design = default_avatar();
            if let Some(shape) = &input.shape {
                design.shape.clone_from(shape);
            }
            if let Some(color) = &input.color {
                design.color.clone_from(color);
            }
            if let Some(expression) = &input.expression {
                design.expression.clone_from(expression);
            }
            if !valid_avatar(&design) {
                return Err("Choose a valid avatar and animation sequence.".into());
            }
            design
        }
    };
    let (mut provider, mut model, reasoning) = default_model(&manage.data);
    if let Some(raw) = input.model.as_deref() {
        // An explicit model runs on the fallback endpoint, as before providers existed.
        provider.clear();
        model = raw.trim().to_owned();
        if model.is_empty() || model.len() > 256 {
            return Err("Enter a valid model identifier.".into());
        }
        if let Some(candidate) = input.provider.as_deref().filter(|id| !id.is_empty()) {
            if !enabled_model(&manage.data, candidate, &model) {
                return Err("Choose a model that a configured provider has enabled.".into());
            }
            provider = candidate.to_owned();
        }
    }
    let created = manage.store.create_agent(
        NewAgent {
            id: bot_id(),
            name,
            role,
            prompt,
            provider,
            model,
            reasoning,
            avatar,
            creator: Some(creator),
        },
        input.initial_task.as_deref(),
        None,
    );
    match created {
        Ok(agent) => Ok(agent),
        Err(CreateError::Tombstone) => Err("Agent not found.".into()),
        Err(CreateError::SectionMissing) => Err("The section could not be found.".into()),
        Err(_) => Err("The server could not complete this request.".into()),
    }
}

/// Go's `CustomPrompt`: nothing when the text matches the default voice.
fn custom_prompt(text: &str) -> String {
    let shown = text.trim();
    if shown == DEFAULT_PROMPT.trim_end_matches('\n') {
        String::new()
    } else {
        shown.to_owned()
    }
}

/// Go's `StartPrompt`: the bot's own words between the behaviour and voice.
fn start_prompt(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    format!(
        "{}\n{text}\n{}",
        crate::octet::chat_prompt::DEFAULT_BEHAVIOR,
        crate::octet::chat_prompt::DEFAULT_VOICE
    )
}

fn bot_id() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut id = [0; 16];
    if SystemRandom::new().fill(&mut id).is_err() {
        return polymux_store::new_id();
    }
    id.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Go's `Server.defaultModel`: the settings pick while its provider serves it.
fn default_model(data: &Path) -> (String, String, String) {
    let Ok(settings) = polymux_settings::Store::open(&data.join("settings.json")) else {
        return (String::new(), String::new(), String::new());
    };
    let snapshot = settings.snapshot();
    if !snapshot.default_provider.is_empty()
        && enabled_model(data, &snapshot.default_provider, &snapshot.default_model)
    {
        return (
            snapshot.default_provider,
            snapshot.default_model,
            snapshot.default_reasoning,
        );
    }
    (String::new(), String::new(), snapshot.default_reasoning)
}

// Go's `enabledModel`: a usable provider offers the enabled, non-media model.
fn enabled_model(data: &Path, provider: &str, model: &str) -> bool {
    let Ok(settings) = polymux_settings::Store::open(&data.join("settings.json")) else {
        return false;
    };
    settings.providers().iter().any(|candidate| {
        candidate.id == provider
            && usable(candidate)
            && candidate
                .models
                .0
                .iter()
                .flatten()
                .any(|entry| entry.id == model && entry.enabled && chat_model(entry))
    })
}

fn usable(provider: &polymux_settings::Provider) -> bool {
    provider.enabled
        && provider.connections.0.as_ref().is_none_or(|connections| {
            connections.is_empty() || connections.iter().any(|connection| connection.enabled)
        })
}

// Go's `chatModel`: a model a bot can run on, not media or speech only.
fn chat_model(model: &polymux_settings::ProviderModel) -> bool {
    !model
        .tags
        .0
        .iter()
        .flatten()
        .any(|tag| matches!(tag.as_str(), "image-gen" | "video-gen" | "tts" | "stt"))
}

/// The provider and model rules a turn and the management tools both read.
pub(crate) fn provider_usable(provider: &polymux_settings::Provider) -> bool {
    usable(provider)
}

pub(crate) fn model_chat(model: &polymux_settings::ProviderModel) -> bool {
    chat_model(model)
}

// validAvatar, drawn from apps/server/internal/server/avatar.go.
fn valid_avatar(design: &Avatar) -> bool {
    const SHAPES: &[&str] = &[
        "cercle",
        "galet",
        "squircle",
        "capsule",
        "triangle",
        "hexagone",
        "nuage",
        "goutte",
        "star",
        "clover",
        "flower",
        "burst",
        "pentagon",
        "square",
        "sparkle",
        "heart",
        "tablet",
        "wedge",
        "house",
        "pumpkin",
        "apple",
        "pear",
        "strawberry",
        "bun",
        "toast",
        "cupcake",
        "cat",
        "dog",
        "bear",
        "rabbit",
        "fox",
        "hamster",
        "capybara",
        "otter",
        "pig",
        "deer",
        "sheep",
        "alpaca",
        "cow",
        "squirrel",
        "tiger",
        "lion",
        "hedgehog",
        "seal",
        "beaver",
        "guinea_pig",
        "chinchilla",
        "ferret",
        "monkey",
        "chick",
        "duck",
        "penguin",
        "owl",
        "parrot",
        "goose",
        "whale",
        "bull",
        "moon",
        "wave",
        "blossom",
        "gumdrop",
        "peanut",
        "saucer",
        "beacon",
        "plus",
        "magnet",
        "acorn",
        "pebbles",
        "cushion",
        "ring",
        "gem",
        "banana",
        "carrot",
        "pizza",
        "sushi",
        "ice_cream",
        "sun",
        "leaf",
        "tree",
        "cactus",
        "mushroom",
        "mountain",
        "volcano",
        "rainbow",
        "snowflake",
        "rocket",
        "robot",
        "camera",
        "clock",
        "key",
        "bell",
        "book",
        "teapot",
        "lemon",
        "orange_fruit",
        "watermelon",
        "avocado",
        "cherry",
        "cookie",
        "cheese",
        "egg",
        "candy",
        "donut",
        "tulip",
        "rose",
        "sprout",
        "fern",
        "pinecone",
        "shell",
        "coral",
        "crystal",
        "comet",
        "planet",
        "mug",
        "lantern",
        "gift",
        "pencil",
        "paintbrush",
        "umbrella",
        "backpack",
        "headphones",
        "guitar",
        "telescope",
    ];
    const COLORS: &[&str] = &[
        "encre",
        "brun",
        "rouge",
        "orange",
        "ambre",
        "vert",
        "turquoise",
        "bleu",
        "violet",
        "rose",
        "gris",
        "creme",
    ];
    const EXPRESSIONS: &[&str] = &[
        "neutre",
        "attentif",
        "surpris",
        "excite",
        "heureux",
        "hilare",
        "colere",
        "triste",
        "effraye",
        "mefiant",
        "confus",
        "curieux",
        "fier",
        "timide",
        "blase",
        "somnolent",
    ];
    const DURATIONS: &[(&str, f64)] = &[
        ("idle", 0.6),
        ("thinking", 0.6),
        ("wink", 0.6),
        ("wide", 0.6),
        ("alert", 2.0),
        ("notify", 0.6),
        ("exclaim", 0.6),
        ("sleep", 0.6),
        ("egg", 0.6),
        ("hexagon", 0.6),
        ("play", 0.6),
        ("orbit", 2.5),
        ("burst", 2.4),
        ("comet", 2.4),
        ("swirl", 1.3),
    ];
    if !SHAPES.contains(&design.shape.as_str())
        || !COLORS.contains(&design.color.as_str())
        || !EXPRESSIONS.contains(&design.expression.as_str())
        || design
            .blocks
            .as_ref()
            .is_some_and(|blocks| blocks.len() > 200)
    {
        return false;
    }
    let mut ids = std::collections::HashSet::new();
    for block in design.blocks.iter().flatten() {
        let Some(minimum) = DURATIONS
            .iter()
            .find(|(state, _)| *state == block.state.as_str())
            .map(|(_, minimum)| *minimum)
        else {
            return false;
        };
        if block.id.trim().is_empty()
            || block.id.len() > 128
            || !ids.insert(block.id.as_str())
            || !(minimum <= block.duration && block.duration <= 10.0)
        {
            return false;
        }
    }
    true
}

/// Go's `select_model`: compares the enabled models this bot could run on.
pub(super) fn select(manage: &Manage<'_>, _args: &RawValue) -> Result<String> {
    let Ok(settings) = polymux_settings::Store::open(&manage.data.join("settings.json")) else {
        return Err("the server could not read its settings".into());
    };
    let mut models = Vec::new();
    for provider in settings.providers() {
        if !usable(&provider) {
            continue;
        }
        for model in provider.models.0.iter().flatten() {
            if model.enabled && chat_model(model) {
                models.push(Choice {
                    provider: provider.id.clone(),
                    provider_name: provider.name.clone(),
                    model: model.id.clone(),
                    context_window: model.context_window,
                    tags: model.tags.0.clone().unwrap_or_default(),
                });
            }
        }
    }
    let (provider, model, _) = default_model(&manage.data);
    let yours = manage
        .store
        .profile(&manage.run.agent_id)?
        .map(|profile| Choice {
            provider: profile.agent.provider().to_owned(),
            provider_name: String::new(),
            model: profile.agent.model().to_owned(),
            context_window: 0,
            tags: Vec::new(),
        })
        .unwrap_or_default();
    emit(&Choices {
        yours,
        default: Choice {
            provider,
            provider_name: String::new(),
            model,
            context_window: 0,
            tags: Vec::new(),
        },
        models,
        note: "Models are listed in the user's provider order, most preferred first. An empty model is Not set: it follows the default model, else the first provider. An empty provider with a model is the server's fallback endpoint. Prices are public list prices in USD and may differ from what a provider charges.",
    })
}

#[derive(Default, serde::Serialize)]
struct Choice {
    provider: String,
    #[serde(rename = "providerName", skip_serializing_if = "String::is_empty")]
    provider_name: String,
    model: String,
    #[serde(skip_serializing_if = "is_zero")]
    context_window: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[derive(serde::Serialize)]
struct Choices {
    yours: Choice,
    default: Choice,
    models: Vec<Choice>,
    note: &'static str,
}

// Keep the unused thread helper in the module for the group tools' reuse.
const _: Option<fn(&Thread) -> Result<String>> = None;
const _: Option<fn(ThreadError) -> Box<dyn std::error::Error + Send + Sync>> = None;
