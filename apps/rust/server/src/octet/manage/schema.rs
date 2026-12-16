//! The management and output tool schemas a roster turn declares for bots,
//! group chats, the sidebar, model selection, HTML cards and attachments.
//! Copied byte for byte from Go's `agent_tools.go`, `group_tool.go`,
//! `section_tools.go`, `model_tool.go`, `html.go` and `output.go`; regenerate
//! rather than edit.
use serde_json::Value;

pub(crate) const CREATE_AGENT: &str = "create_agent";

const CREATE_AGENT_JSON: &str = r#"{"name":"create_agent","description":"Hire a persistent bot with its own direct chat. Set its role and instructions (prompt), which add to the default chat style; initial_task starts its first task after its introduction. Omit name for a random 4–5-letter name; only set name when the user requests a specific name. This is different from a temporary task.","parameters":{"additionalProperties":false,"properties":{"initial_task":{"maxLength":64000,"type":"string"},"model":{"maxLength":256,"type":"string"},"name":{"maxLength":128,"type":"string"},"prompt":{"maxLength":64000,"type":"string"},"provider":{"maxLength":128,"type":"string"},"role":{"description":"The bot's job title in Title Case, naming who it is, such as \"Polymux Maintainer\" or \"Travel Planner\"; never the duty or activity (not \"Polymux maintenance\")","maxLength":256,"type":"string"}},"required":[],"type":"object"}}"#;

pub(crate) const UPDATE_AGENT: &str = "update_agent";

const UPDATE_AGENT_JSON: &str = r#"{"name":"update_agent","description":"Update your own name, role, instructions (prompt), workspace, avatar or task delegation, or another bot by agent_id. Change task_delegation only when the user explicitly asks to enable or disable delegation. Omitted fields stay unchanged. A prompt replaces the whole of a bot's instructions, including the default chat style, so carry over what should stay. Changes persist; instructions and workspace take effect next turn. Avatar values use the application's shape, color and expression IDs.","parameters":{"additionalProperties":false,"properties":{"agent_id":{"maxLength":128,"type":"string"},"color":{"enum":["ambre","bleu","brun","creme","encre","gris","orange","rose","rouge","turquoise","vert","violet"],"type":"string"},"expression":{"enum":["attentif","blase","colere","confus","curieux","effraye","excite","fier","heureux","hilare","mefiant","neutre","somnolent","surpris","timide","triste"],"type":"string"},"name":{"maxLength":128,"type":"string"},"prompt":{"maxLength":64000,"type":"string"},"role":{"description":"The bot's job title in Title Case, naming who it is, such as \"Polymux Maintainer\" or \"Travel Planner\"; never the duty or activity (not \"Polymux maintenance\")","maxLength":256,"type":"string"},"shape":{"enum":["acorn","alpaca","apple","avocado","backpack","banana","beacon","bear","beaver","bell","blossom","book","bull","bun","burst","cactus","camera","candy","capsule","capybara","carrot","cat","cercle","cheese","cherry","chick","chinchilla","clock","clover","comet","cookie","coral","cow","crystal","cupcake","cushion","deer","dog","donut","duck","egg","fern","ferret","flower","fox","galet","gem","gift","goose","goutte","guinea_pig","guitar","gumdrop","hamster","headphones","heart","hedgehog","hexagone","house","ice_cream","key","lantern","leaf","lemon","lion","magnet","monkey","moon","mountain","mug","mushroom","nuage","orange_fruit","otter","owl","paintbrush","parrot","peanut","pear","pebbles","pencil","penguin","pentagon","pig","pinecone","pizza","planet","plus","pumpkin","rabbit","rainbow","ring","robot","rocket","rose","saucer","seal","sheep","shell","snowflake","sparkle","sprout","square","squircle","squirrel","star","strawberry","sun","sushi","tablet","teapot","telescope","tiger","toast","tree","triangle","tulip","umbrella","volcano","watermelon","wave","wedge","whale"],"type":"string"},"task_delegation":{"description":"Enable or disable this bot’s task delegation only at the user’s explicit request","type":"boolean"},"workspace":{"maxLength":4096,"type":"string"}},"required":[],"type":"object"}}"#;

pub(crate) const DELETE_AGENT: &str = "delete_agent";

const DELETE_AGENT_JSON: &str = r#"{"name":"delete_agent","description":"Remove a bot and its chat by stable agent_id. Deletion starts after your current reply finishes so active chats can close cleanly.","parameters":{"additionalProperties":false,"properties":{"agent_id":{"maxLength":128,"type":"string"}},"required":["agent_id"],"type":"object"}}"#;

pub(crate) const CREATE_GROUP_CHAT: &str = "create_group_chat";

const CREATE_GROUP_CHAT_JSON: &str = r#"{"name":"create_group_chat","description":"Create a group chat with you and other agents when the user asks for one. agent_ids are the other members' stable IDs from the peer roster; you join automatically. title is optional and defaults to the member names.","parameters":{"additionalProperties":false,"properties":{"agent_ids":{"items":{"maxLength":128,"type":"string"},"maxItems":15,"minItems":1,"type":"array"},"title":{"maxLength":128,"type":"string"}},"required":["agent_ids"],"type":"object"}}"#;

pub(crate) const UPDATE_GROUP_CHAT: &str = "update_group_chat";

const UPDATE_GROUP_CHAT_JSON: &str = r#"{"name":"update_group_chat","description":"Update a group chat's title or member list. chat_id defaults to the current conversation. agent_ids replaces the members; use existing stable bot IDs.","parameters":{"additionalProperties":false,"properties":{"agent_ids":{"items":{"type":"string"},"maxItems":16,"minItems":1,"type":"array"},"chat_id":{"maxLength":128,"type":"string"},"title":{"maxLength":128,"minLength":1,"type":"string"}},"type":"object"}}"#;

pub(crate) const ORGANIZE_CHATS: &str = "organize_chats";

const ORGANIZE_CHATS_JSON: &str = r#"{"name":"organize_chats","description":"Organize the user's chat list: sections, pins and placement. list_sections first to get stable IDs. Unassigned is built in and cannot be renamed or deleted. create_section needs name (after_section_id optional); rename_section needs section_id and name; delete_section needs section_id and returns its chats to the main list. pin_chat/unpin_chat need chat_id; move_chat needs chat_id and section_id (null for the main list), and a pinned chat must be unpinned first. reorder needs kind (sections or chats), id, and before_id or after_id in the same list. Repeating a state is a no-op; at most thirty changes a minute.","parameters":{"additionalProperties":false,"properties":{"action":{"enum":["list_sections","create_section","rename_section","delete_section","pin_chat","unpin_chat","move_chat","reorder"],"type":"string"},"after_id":{"type":"string"},"after_section_id":{"type":"string"},"before_id":{"type":"string"},"chat_id":{"type":"string"},"id":{"type":"string"},"kind":{"enum":["sections","chats"],"type":"string"},"name":{"type":"string"},"section_id":{"type":["string","null"]}},"required":["action"],"type":"object"}}"#;

pub(crate) const MANAGE_INTEGRATIONS: &str = "manage_integrations";

const MANAGE_INTEGRATIONS_JSON: &str = r#"{"name":"manage_integrations","description":"List shared MCP setup, attach or detach this agent by name, register shared MCP setup, or remove this agent's MCP connections and trusted Markdown skill paths, or enable CLI tools. MCP setup is shared, but use is enabled only for this agent; attach reuses shared setup without copying credentials. Hidden connections cannot be attached. agent_id sets up another bot, otherwise yourself. Changes persist; finish your turn after your own setup and you continue automatically with it loaded, while another bot gets it on its next turn. Prefer CLI plus a skill for occasional/simple work; MCP for frequent structured calls. Decide whether to ask in normal text from the user's task and established preferences. Inspect existing setup; never copy credentials into arguments, URLs, skills or memory. This does not install software or alter OS permissions.","parameters":{"additionalProperties":false,"properties":{"action":{"enum":["list","mcp","skill","remove","enable_cli","device","attach","detach"],"type":"string"},"agent_id":{"description":"Bot to set up; omit for yourself","maxLength":128,"type":"string"},"args":{"items":{"type":"string"},"maxItems":32,"type":"array"},"command":{"description":"Stdio executable, not a shell expression","type":"string"},"env":{"additionalProperties":{"type":"string"},"description":"Stdio MCP environment; give saved secrets as {{secret:name}} or {{vault:id:field}}, filled in on the wire for their bound origin","maxProperties":32,"type":"object"},"headers":{"additionalProperties":{"type":"string"},"description":"HTTP MCP headers; put saved secrets in as {{secret:name}} or {{vault:id:field}}, filled in at connect time for the URL's origin","maxProperties":16,"type":"object"},"host":{"description":"Existing SSH alias or user@tailnet-host; uses existing host keys","type":"string"},"name":{"description":"MCP connection name","type":"string"},"native_only":{"description":"Exclude browser tools from this MCP connection","type":"boolean"},"path":{"description":"Absolute path to an existing trusted .md skill","type":"string"},"url":{"description":"HTTP(S) MCP endpoint without inline credentials","type":"string"}},"required":["action"],"type":"object"}}"#;

pub(crate) const INSTALL_PLUGIN: &str = "install_plugin";

const INSTALL_PLUGIN_JSON: &str = r#"{"name":"install_plugin","description":"Check a plugin you built in a folder on this server and ask the user to install it. It stays out of the Marketplace. The user's answer starts a new turn; once installed it appears in this chat. Read the plugin-creator skill first.","parameters":{"additionalProperties":false,"properties":{"path":{"description":"Absolute path to the folder holding plugin.json","maxLength":2048,"type":"string"}},"required":["path"],"type":"object"}}"#;

pub(crate) const GENERATE_IMAGE: &str = "generate_image";

const GENERATE_IMAGE_JSON: &str = r#"{"name":"generate_image","description":"Generate one image using the configured image-generation provider and attach it to the conversation. This may incur provider charges. Do not automatically resubmit failed or uncertain requests. A missing provider credential can be collected with request_secret using the configured provider ID and origin.","parameters":{"additionalProperties":false,"properties":{"prompt":{"maxLength":4000,"minLength":1,"type":"string"}},"required":["prompt"],"type":"object"}}"#;

pub(crate) const GENERATE_VIDEO: &str = "generate_video";

const GENERATE_VIDEO_JSON: &str = r#"{"name":"generate_video","description":"Submit one video using the configured video-generation provider, or check an existing job. Supply exactly one of prompt or job_id. Pending jobs return immediately and finish in the background, including after restart; the completed video is attached here automatically. You may check job_id for status, never resubmit the prompt. This may incur provider charges. Do not automatically resubmit failed or uncertain requests.","parameters":{"additionalProperties":false,"properties":{"job_id":{"description":"Job ID returned by an earlier call in this conversation. Poll instead of submitting the prompt again.","type":"string"},"prompt":{"maxLength":4000,"minLength":1,"type":"string"}},"required":[],"type":"object"}}"#;

pub(crate) const SELECT_MODEL: &str = "select_model";

const SELECT_MODEL_JSON: &str = r#"{"name":"select_model","description":"Compare enabled models: context window, public price per million tokens, yours and the default. Use before choosing a model; prefer the cheapest that fits.","parameters":{"additionalProperties":false,"properties":{},"type":"object"}}"#;

pub(crate) const SHOW_HTML: &str = "show_html";

const SHOW_HTML_JSON: &str = r#"{"name":"show_html","description":"Display one self-contained HTML card inside the message bubble: a visualisation, a small tool, a simulation, a game, or an interactive answer. Cards are sandboxed mini-apps: canvas, WebGL, SVG, animation, Web Audio, Web Workers and WebAssembly all work; network and browser storage don't. The bubble supplies the card's background, radius and edge: write edge-to-edge inner content only (no outer wrapper, border, background, margins, radius or shadow, and don't wrap everything in a panel); pad your own content, 16px is typical. Inline CSS and JS only; images are data: URLs; external URLs, links, forms, popups and CDNs are blocked. A styled kit and Chart.js 4 are preloaded: read the card reference for its classes, colour tokens and chart rules before building anything beyond plain text.\n\npolymuxSend(textOrJSON) from a click or change handler sends the user's reply to this card (one per gesture, under 16 KB; sends without a real gesture are ignored). polymuxSave(value) keeps up to 64 KB of JSON state; restore from polymuxState when the card is shown again.\n\nSize: width 44-550 CSS px; omit to measure the content. The card grows to show all of its content and never scrolls as a whole, so keep it compact: aim for under 400 CSS px tall, and use tabs, paging, collapsible sections or a second card for more. Only small parts may scroll inside it, such as a wide table or code block; never the main content. height 44-400 sets a minimum, for a canvas or game that needs a set size. Size content in px, not vh. Keep layouts responsive; phones may narrow the width.\n\nThe tool returns a receipt only; never repeat the HTML as message text.","parameters":{"additionalProperties":false,"properties":{"height":{"description":"Optional minimum height in logical CSS pixels, for a canvas or game that needs a set size; taller content still grows the card. Omit to measure the content.","maximum":400,"minimum":44,"type":"number"},"html":{"description":"Inner HTML body content or fragment with inline resources; no outer card wrapper, body margins, outer rounded corners, or drop shadow.","maxLength":1048576,"minLength":1,"type":"string"},"title":{"description":"Short accessible card title.","maxLength":128,"type":"string"},"width":{"description":"Optional fixed native viewport width in logical CSS pixels. Omit to size the card to its rendered content, up to 550. Responsive content must fit narrower phone widths.","maximum":550,"minimum":44,"type":"number"}},"required":["html"],"type":"object"}}"#;

pub(crate) const ATTACH_FILE: &str = "attach_file";

const ATTACH_FILE_JSON: &str = r#"{"name":"attach_file","description":"Deliver a generated workspace file to the user as a downloadable attachment. Relative paths use your current workspace. Copies one regular file up to 128 MB; the source remains available. Use an optional readable filename. The tool returns a receipt, so do not paste binary content into chat.","parameters":{"additionalProperties":false,"properties":{"name":{"maxLength":255,"type":"string"},"path":{"maxLength":4096,"minLength":1,"type":"string"}},"required":["path"],"type":"object"}}"#;

/// Every management and output tool, in the order a roster turn offers them.
pub(crate) const HANDLED: [&str; 13] = [
    "create_agent",
    "update_agent",
    "delete_agent",
    "create_group_chat",
    "update_group_chat",
    "organize_chats",
    "manage_integrations",
    "install_plugin",
    "generate_image",
    "generate_video",
    "select_model",
    "show_html",
    "attach_file",
];

pub(crate) fn schemas(tools: &[&str]) -> Vec<Value> {
    let mut out = Vec::new();
    for name in tools {
        let source = match *name {
            "create_agent" => CREATE_AGENT_JSON,
            "update_agent" => UPDATE_AGENT_JSON,
            "delete_agent" => DELETE_AGENT_JSON,
            "create_group_chat" => CREATE_GROUP_CHAT_JSON,
            "update_group_chat" => UPDATE_GROUP_CHAT_JSON,
            "organize_chats" => ORGANIZE_CHATS_JSON,
            "manage_integrations" => MANAGE_INTEGRATIONS_JSON,
            "install_plugin" => INSTALL_PLUGIN_JSON,
            "generate_image" => GENERATE_IMAGE_JSON,
            "generate_video" => GENERATE_VIDEO_JSON,
            "select_model" => SELECT_MODEL_JSON,
            "show_html" => SHOW_HTML_JSON,
            "attach_file" => ATTACH_FILE_JSON,
            _ => continue,
        };
        if let Ok(value) = serde_json::from_str(source) {
            out.push(value);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_handled_tool_declares_its_schema() {
        let declared = schemas(&HANDLED);
        assert_eq!(declared.len(), HANDLED.len());
        for (value, name) in declared.iter().zip(HANDLED) {
            assert_eq!(value["name"], name);
        }
    }
}
