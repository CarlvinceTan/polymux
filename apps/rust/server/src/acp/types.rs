//! Wire types for the subset of ACP v1 this client speaks. Field names follow
//! the protocol's JSON keys; only the pieces Polymux uses are modelled.
use serde::Deserialize;
use serde_json::Value;

/// The ACP revision this client speaks.
pub(super) const PROTOCOL_VERSION: i64 = 1;

#[derive(Deserialize)]
pub(super) struct RpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "acp: {} (code {})", self.message, self.code)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct AgentCapabilities {
    pub load_session: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct InitializeResponse {
    pub protocol_version: i64,
    #[serde(rename = "agentCapabilities")]
    pub capabilities: AgentCapabilities,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct NewSessionResponse {
    #[serde(rename = "sessionId")]
    pub session_id: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct PromptResponse {
    #[serde(rename = "stopReason")]
    pub stop_reason: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct ContentBlock {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

// Covers the union of session/update variants. Content is raw because it is a
// single block for message chunks but an array for tool calls.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct SessionUpdate {
    pub session_update: String,
    pub content: Option<Value>,
    pub tool_call_id: String,
    pub title: String,
    pub name: Option<String>,
    pub status: String,
    pub raw_input: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct ToolCallContent {
    #[serde(rename = "type")]
    pub kind: String,
    pub content: ContentBlock,
}

#[derive(Deserialize)]
pub(super) struct PermissionOption {
    #[serde(rename = "optionId")]
    pub id: String,
    pub kind: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct PermissionRequest {
    pub options: Vec<PermissionOption>,
}
