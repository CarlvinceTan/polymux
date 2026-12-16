//! The four chat tools a roster turn declares to the model, as Go's
//! `status_tool.go`, `chat_tools.go` and `reaction.go` build their schemas.
use serde_json::{Value, json};

use crate::octet::chat;

/// Declares the tools this turn offers: `set_status` and `send_to_user` and
/// friends for one message, only `ask_user` for an introduction.
pub(crate) fn schemas(tools: &[&str]) -> Vec<Value> {
    let mut out = Vec::new();
    for name in tools {
        match *name {
            chat::STATUS => out.push(json!({
                "name": chat::STATUS,
                "description": "Set the short line shown to the user while you work, for example \"Searching for launch dates\". Call it when you start a distinct step, in a few plain present-tense words. Don't repeat a status, narrate every tool call, or use it for quick work.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "status": {"type": "string", "minLength": 1, "maxLength": 120}
                    },
                    "required": ["status"]
                }
            })),
            chat::SEND => out.push(json!({
                "name": chat::SEND,
                "description": "Send a short message bubble to the user's chat immediately, then continue. Usually one bubble per reply; a blank line starts a second for a genuinely separate idea. Use it for an acknowledgement before real work, a real update or a result.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "text": {"type": "string", "minLength": 1, "maxLength": 8192}
                    },
                    "required": ["text"]
                }
            })),
            chat::ASK => out.push(ask()),
            chat::REACT => out.push(json!({
                "name": chat::REACT,
                "description": "Add or remove your emoji reaction on a message in this chat. Omit message_id to react to the user's current message; use an ID from recall_history for an older message. Repeating the same request does not toggle it. A reaction can acknowledge a message without a text reply.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "emoji": {"type": "string", "minLength": 1, "maxLength": 32, "description": "One emoji, including skin tones and joined emoji"},
                        "message_id": {"type": "string", "minLength": 1, "maxLength": 128},
                        "remove": {"type": "boolean", "description": "Remove your reaction instead of adding it; defaults to false"}
                    },
                    "required": ["emoji"]
                }
            })),
            _ => {}
        }
    }
    out
}

fn ask() -> Value {
    json!({
        "name": chat::ASK,
        "description": "Post a question card with choices and optional free text. Continue independent work; the user's answer starts a new turn in this chat. Use stable unique option IDs. Only ask when the answer is needed.",
        "parameters": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "question": {"type": "string", "minLength": 1, "maxLength": 4096},
                "options": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 8,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "id": {"type": "string", "maxLength": 64},
                            "label": {"type": "string", "maxLength": 256}
                        },
                        "required": ["id", "label"]
                    }
                },
                "allow_text": {"type": "boolean", "description": "Allow an alternative answer; defaults to true"}
            },
            "required": ["question", "options"]
        }
    })
}
