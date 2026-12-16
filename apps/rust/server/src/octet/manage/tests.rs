//! Unit tests for the management and output tools Go defers behind
//! `tool_search`: create/delete bot, the group tools and the sidebar.
//!
//! A differential eval proves the declared tools end to end; these cover the
//! deferred dispatch the eval cannot reach without `tool_search`.
use super::*;
use polymux_store::{Message, NewAgent, Run, Store, default_avatar};
use serde_json::json;
use serde_json::value::to_raw_value;
use std::path::{Path, PathBuf};

fn data_dir() -> PathBuf {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut suffix = [0u8; 8];
    let _ = SystemRandom::new().fill(&mut suffix);
    let suffix: String = suffix.iter().map(|byte| format!("{byte:02x}")).collect();
    let home = std::env::temp_dir().join(format!("polymux-manage-{}-{suffix}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let data = home.join("data");
    std::fs::create_dir_all(&data).unwrap();
    data
}

fn bot(store: &mut Store, id: &str, name: &str) {
    store
        .create_agent(
            NewAgent {
                id: id.to_owned(),
                name: name.to_owned(),
                role: "Keeper".into(),
                prompt: String::new(),
                provider: String::new(),
                model: String::new(),
                reasoning: String::new(),
                avatar: default_avatar(),
                creator: None,
            },
            None,
            None,
        )
        .unwrap();
}

fn run(agent: &str) -> Run {
    Run {
        id: format!("run:{agent}"),
        agent_id: agent.to_owned(),
        conversation_id: agent.to_owned(),
        trigger: "message".into(),
        status: "running".into(),
        ..Default::default()
    }
}

fn reply(agent: &str) -> Message {
    Message {
        id: format!("reply:run:{agent}"),
        thread_id: agent.to_owned(),
        role: "assistant".into(),
        status: "streaming".into(),
        agent_id: Some(agent.to_owned()),
        run_id: Some(format!("run:{agent}")),
        ..Default::default()
    }
}

fn call(
    store: &mut Store,
    data: &Path,
    agent: &str,
    removals: &mut Vec<String>,
    name: &str,
    args: serde_json::Value,
) -> Result<String> {
    call_from(store, data, agent, agent, removals, name, args)
}

fn call_from(
    store: &mut Store,
    data: &Path,
    agent: &str,
    conversation: &str,
    removals: &mut Vec<String>,
    name: &str,
    args: serde_json::Value,
) -> Result<String> {
    let mut message = reply(agent);
    let mut run = run(agent);
    run.conversation_id = conversation.to_owned();
    let mut manage = Manage {
        store,
        run: &run,
        reply: &mut message,
        data,
        cwd: data,
        removals,
        group_allowed: true,
        reload: &mut false,
        posted: &mut 0,
    };
    manage.execute("call-0", name, &to_raw_value(&args).unwrap())
}

#[test]
fn create_and_delete_bot_round_trip() {
    let data = data_dir();
    let mut store = Store::open(&data.join("polymux.db")).expect("store");
    bot(&mut store, "keeper", "Keeper");
    let mut removals = Vec::new();
    let created = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "create_agent",
        json!({"name": "Grove", "role": "travel planner", "prompt": "Plan trips."}),
    )
    .expect("create");
    let created: serde_json::Value = serde_json::from_str(&created).unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    let profile = store.profile(&id).unwrap().expect("created profile");
    assert_eq!(profile.agent.name(), "Grove");
    assert_eq!(profile.agent.role(), "Travel Planner");
    assert_eq!(created["role"], "Travel Planner");
    let scheduled = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "delete_agent",
        json!({"agent_id": &id}),
    )
    .expect("delete");
    let scheduled: serde_json::Value = serde_json::from_str(&scheduled).unwrap();
    assert_eq!(scheduled["status"], "scheduled");
    assert_eq!(removals, vec![id]);
    let _ = std::fs::remove_dir_all(data.parent().unwrap());
}

#[test]
fn delete_without_an_id_is_refused() {
    let data = data_dir();
    let mut store = Store::open(&data.join("polymux.db")).expect("store");
    bot(&mut store, "keeper", "Keeper");
    let mut removals = Vec::new();
    let error = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "delete_agent",
        json!({}),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "provide the bot ID to delete");
    assert!(removals.is_empty());
    let _ = std::fs::remove_dir_all(data.parent().unwrap());
}

#[test]
fn create_and_update_group_chat() {
    let data = data_dir();
    let mut store = Store::open(&data.join("polymux.db")).expect("store");
    bot(&mut store, "keeper", "Keeper");
    bot(&mut store, "grove", "Grove");
    let mut removals = Vec::new();
    let created = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "create_group_chat",
        json!({"agent_ids": ["grove"], "title": "Orchard"}),
    )
    .expect("create group");
    let created: serde_json::Value = serde_json::from_str(&created).unwrap();
    let id = created["chat_id"].as_str().unwrap().to_owned();
    assert_eq!(created["title"], "Orchard");
    let invited = created["agent_ids"].as_array().unwrap();
    assert_eq!(invited.len(), 2, "the caller joins automatically");
    let updated = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "update_group_chat",
        json!({"chat_id": &id, "title": "Basket"}),
    )
    .expect("update group");
    let updated: serde_json::Value = serde_json::from_str(&updated).unwrap();
    assert_eq!(updated["title"], "Basket");
    let _ = std::fs::remove_dir_all(data.parent().unwrap());
}

#[test]
fn organize_chats_creates_and_lists_a_section() {
    let data = data_dir();
    let mut store = Store::open(&data.join("polymux.db")).expect("store");
    bot(&mut store, "keeper", "Keeper");
    let mut removals = Vec::new();
    let created = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "organize_chats",
        json!({"action": "create_section", "name": "Travel"}),
    )
    .expect("create section");
    let created: serde_json::Value = serde_json::from_str(&created).unwrap();
    assert_eq!(created["name"], "Travel");
    assert_eq!(created["created"], true);
    let listed = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "organize_chats",
        json!({"action": "list_sections"}),
    )
    .expect("list sections");
    let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|section| section["name"] == "Travel")
    );
    let _ = std::fs::remove_dir_all(data.parent().unwrap());
}

#[test]
fn update_agent_patches_another_bot_and_writes_the_card() {
    let data = data_dir();
    let mut store = Store::open(&data.join("polymux.db")).expect("store");
    bot(&mut store, "keeper", "Keeper");
    bot(&mut store, "grove", "Grove");
    let mut removals = Vec::new();
    let updated = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "update_agent",
        json!({"agent_id": "grove", "name": "Notebook", "prompt": "Tend the trees."}),
    )
    .expect("update");
    let updated: serde_json::Value = serde_json::from_str(&updated).unwrap();
    assert_eq!(updated["agent"]["name"], "Notebook");
    assert_eq!(updated["prompt"], "Tend the trees.");
    let profile = store.profile("grove").unwrap().expect("profile");
    assert_eq!(profile.agent.name(), "Notebook");
    assert_eq!(profile.prompt, "Tend the trees.");
    let _ = std::fs::remove_dir_all(data.parent().unwrap());
}

#[test]
fn organize_chats_pins_and_moves_a_chat() {
    let data = data_dir();
    let mut store = Store::open(&data.join("polymux.db")).expect("store");
    bot(&mut store, "keeper", "Keeper");
    let mut removals = Vec::new();
    let created = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "organize_chats",
        json!({"action": "create_section", "name": "Travel"}),
    )
    .expect("create section");
    let section = serde_json::from_str::<serde_json::Value>(&created).unwrap()["section_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pinned = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "organize_chats",
        json!({"action": "pin_chat", "chat_id": "keeper"}),
    )
    .expect("pin");
    let pinned: serde_json::Value = serde_json::from_str(&pinned).unwrap();
    assert_eq!(pinned["pinned"], true);
    assert_eq!(pinned["changed"], true);
    let moved = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "organize_chats",
        json!({"action": "move_chat", "chat_id": "keeper", "section_id": section}),
    );
    // A pinned chat must be unpinned first, exactly as Go refuses it.
    assert!(moved.is_err(), "a pinned chat must not move");
    call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "organize_chats",
        json!({"action": "unpin_chat", "chat_id": "keeper"}),
    )
    .expect("unpin");
    let moved = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "organize_chats",
        json!({"action": "move_chat", "chat_id": "keeper", "section_id": section}),
    )
    .expect("move");
    let moved: serde_json::Value = serde_json::from_str(&moved).unwrap();
    assert_eq!(moved["section_id"], section.as_str());
    assert_eq!(moved["changed"], true);
    // Repeating a state is a no-op, exactly as Go reports it.
    let again = call(
        &mut store,
        &data,
        "keeper",
        &mut removals,
        "organize_chats",
        json!({"action": "move_chat", "chat_id": "keeper", "section_id": section}),
    )
    .expect("move again");
    let again: serde_json::Value = serde_json::from_str(&again).unwrap();
    assert_eq!(again["changed"], false);
    let _ = std::fs::remove_dir_all(data.parent().unwrap());
}
