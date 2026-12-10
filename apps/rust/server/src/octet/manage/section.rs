//! Go's `organize_chats`: sections, pins and chat placement.
use super::{Manage, Result};
use polymux_store::{PlacementRequest, SidebarActor, SidebarError, SidebarOrder, Store};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

const ACTIONS: [&str; 8] = [
    "list_sections",
    "create_section",
    "rename_section",
    "delete_section",
    "pin_chat",
    "unpin_chat",
    "move_chat",
    "reorder",
];

#[derive(Default, Deserialize)]
#[serde(default)]
struct Input {
    action: String,
    name: String,
    #[serde(deserialize_with = "present")]
    section_id: Option<Value>,
    after_section_id: Option<String>,
    chat_id: String,
    kind: String,
    id: String,
    before_id: Option<String>,
    after_id: Option<String>,
}

pub(super) fn execute(manage: &mut Manage<'_>, args: &RawValue) -> Result<String> {
    let input: Input = serde_json::from_str(args.get())?;
    let section_id = match &input.section_id {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(id)) => Some(Some(id.clone())),
        Some(_) => {
            return failure(
                "section_not_found",
                "Choose a section ID or null for the main list.",
            );
        }
    };
    if !manage
        .store
        .member(&manage.run.agent_id, &manage.run.conversation_id)?
    {
        return Err("invalid group members".into());
    }
    let store = &mut *manage.store;
    store.sidebar_actor(Some(SidebarActor {
        agent: manage.run.agent_id.clone(),
        run: manage.run.id.clone(),
    }));
    let outcome = act(store, &input, section_id);
    store.sidebar_actor(None);
    outcome
}

fn act(store: &mut Store, input: &Input, section_id: Option<Option<String>>) -> Result<String> {
    // Go records a sidebar change when an action actually moves something; the
    // event cursor before and after tells whether it did.
    let before = sidebar_cursor(store);
    let result: Value = match input.action.as_str() {
        "list_sections" => {
            let sections = store.sections()?;
            let out: Vec<Value> = sections
                .into_iter()
                .map(|section| {
                    json!({
                        "section_id": section.id(),
                        "name": section.name(),
                        "chat_count": section.chat_count(),
                        "collapsed": section.collapsed(),
                    })
                })
                .collect();
            return super::emit(&super::sorted(Value::Array(out)));
        }
        "create_section" => {
            if input.name.is_empty() {
                return failure("invalid_name", "Give the section a name.");
            }
            let (section, created) = store
                .create_section(
                    &polymux_store::new_id(),
                    &input.name,
                    input.after_section_id.as_deref(),
                )
                .map_err(sidebar_error)?;
            json!({"section_id": section.id(), "name": section.name(), "created": created})
        }
        "rename_section" => {
            let Some(Some(section)) = section_id else {
                return failure("not_found", "Choose a section ID.");
            };
            let renamed = store
                .update_section(&section, Some(&input.name), None)
                .map_err(sidebar_error)?;
            json!({"section_id": renamed.id(), "name": renamed.name()})
        }
        "delete_section" => {
            let Some(Some(section)) = section_id else {
                return failure("not_found", "Choose a section ID.");
            };
            match store.delete_section(&section) {
                Ok(ids) => json!({"deleted": section, "returned_chat_ids": ids}),
                Err(SidebarError::Missing) => {
                    return super::emit(&super::sorted(
                        json!({"deleted": section, "already_deleted": true, "changed": false}),
                    ));
                }
                Err(error) => Err(sidebar_error(error))?,
            }
        }
        "pin_chat" | "unpin_chat" => {
            if input.chat_id.is_empty() {
                return failure("not_found", "Choose a chat ID.");
            }
            let pinned = input.action == "pin_chat";
            store
                .place_thread(
                    &input.chat_id,
                    &PlacementRequest {
                        pinned: Some(pinned),
                        section_id: None,
                        section_set: false,
                        before_id: None,
                        after_id: None,
                    },
                )
                .map_err(sidebar_error)?;
            json!({"chat_id": input.chat_id, "pinned": pinned})
        }
        "move_chat" => {
            let Some(section) = section_id else {
                return failure(
                    "section_not_found",
                    "Provide a section ID or explicit null for the main list.",
                );
            };
            store
                .place_thread(
                    &input.chat_id,
                    &PlacementRequest {
                        pinned: None,
                        section_id: section.as_deref(),
                        section_set: true,
                        before_id: None,
                        after_id: None,
                    },
                )
                .map_err(sidebar_error)?;
            json!({"chat_id": input.chat_id, "section_id": section})
        }
        "reorder" => {
            let order = store
                .reorder_sidebar(&SidebarOrder {
                    kind: &input.kind,
                    id: &input.id,
                    section_id: section_id.flatten().as_deref(),
                    before_id: input.before_id.as_deref(),
                    after_id: input.after_id.as_deref(),
                })
                .map_err(sidebar_error)?;
            json!({"id": input.id, "order": order})
        }
        _ => {
            return failure(
                "invalid_action",
                &format!("Choose one of: {}.", ACTIONS.join(", ")),
            );
        }
    };
    let mut result = result;
    if let Value::Object(map) = &mut result {
        // Every action above reports whether the sidebar changed.
        let moved = sidebar_cursor(store) != before;
        map.entry("changed").or_insert(Value::Bool(moved));
    }
    super::emit(&super::sorted(result))
}

/// A field that was sent at all, null included.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// The newest sidebar event sequence, used to tell whether an action changed it.
fn sidebar_cursor(store: &mut Store) -> i64 {
    store
        .sidebar()
        .map(|snapshot| snapshot.cursor())
        .unwrap_or_default()
}

/// Go's `sidebarFailure`: an error tool result that still carries the saved error code.
fn failure(code: &str, message: &str) -> Result<String> {
    super::failure(code, message)
}

/// Go's mapping from the store's sidebar errors to saved codes and messages.
fn sidebar_error(error: SidebarError) -> Box<dyn std::error::Error + Send + Sync> {
    let (code, message) = match error {
        SidebarError::Missing => ("not_found", "The sidebar item could not be found."),
        SidebarError::SectionMissing => ("section_not_found", "The section could not be found."),
        SidebarError::ChatPinned => ("chat_pinned", "Unpin the chat before moving it."),
        SidebarError::Fixed => ("fixed_section", "Unassigned cannot be renamed or removed."),
        SidebarError::Name => (
            "invalid_name",
            "Use a section name within forty characters.",
        ),
        SidebarError::Taken => ("name_taken", "A section already uses this name."),
        SidebarError::Limit => ("limit_reached", "You can create up to thirty sections."),
        SidebarError::PinLimit => ("pin_limit", "You can pin up to twelve chats."),
        SidebarError::Rate => ("rate_limit", "Try again in a minute."),
        SidebarError::Anchor | SidebarError::Placement => {
            ("bad_anchor", "Choose an item in the same sidebar list.")
        }
        other => return other.to_string().into(),
    };
    match super::failure(code, message) {
        Err(error) => error,
        Ok(_) => unreachable!(),
    }
}
