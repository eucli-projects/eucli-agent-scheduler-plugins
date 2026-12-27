use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Handles Go's JSON `null` encoding for nil slices and nil maps transparently.
fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Deserialize)]
pub struct BoxSuccessEnvelope<T> {
    pub data: T,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BoxErrorEnvelope {
    pub error: BoxErrorPayload,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxErrorPayload {
    pub code: String,
    pub message: String,
    pub system: String,
    pub cause: Option<Box<BoxErrorPayload>>,
}

impl BoxErrorPayload {
    pub fn display_message(&self) -> String {
        let mut msg = self.message.trim().to_string();
        if let Some(cause) = &self.cause {
            let inner = cause.display_message();
            if !inner.is_empty() && inner != msg {
                if msg.is_empty() {
                    msg = inner;
                } else {
                    msg.push_str(": ");
                    msg.push_str(&inner);
                }
            }
        }
        if msg.is_empty() && !self.code.is_empty() {
            return self.code.clone();
        }
        msg
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxRoleSummary {
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxProviderSummary {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub connection_mode: String,
    #[serde(default)]
    pub protocol: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxProviderRegisteredModel {
    pub id: String,
    #[serde(default)]
    pub source_model_id: String,
    #[serde(default)]
    pub supports_reasoning: bool,
    #[serde(default)]
    pub default_reasoning_effort: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxProvider {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub registered_models: Vec<BoxProviderRegisteredModel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxModelGroupModel {
    pub id: String,
    #[serde(default)]
    pub strategy: String,
    #[serde(default)]
    pub supports_reasoning: bool,
    #[serde(default)]
    pub default_reasoning_effort: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxModelGroup {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub models: Vec<BoxModelGroupModel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxCapabilityOption {
    pub value: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxCapabilities {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub reasoning_efforts: Vec<BoxCapabilityOption>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub permission_modes: Vec<BoxCapabilityOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxWorkspaceSummary {
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxWorkspaceDirectory {
    pub path: String,
    #[serde(default)]
    pub alias: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxWorkspace {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub directories: Vec<BoxWorkspaceDirectory>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub registered_role_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxModelCoordinate {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_name: String,
    pub model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxSession {
    pub id: String,
    pub role_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxCreateSessionRequest {
    pub title: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxUpdateSessionSettingsRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_override: Option<BoxModelCoordinate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxRunAttachment {
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data_url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxRunRequest {
    pub role_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub session_id: String,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<BoxRunAttachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_override: Option<BoxModelCoordinate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxRunRetryInfo {
    pub attempt: u32,
    pub max_attempts: u32,
    pub delay_ms: u64,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxRunState {
    pub id: String,
    pub role_id: String,
    pub workspace_id: String,
    pub session_id: String,
    pub status: String,
    pub reason: String,
    pub retry: Option<BoxRunRetryInfo>,
    pub error: Option<BoxErrorPayload>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxRunEvent {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(rename = "type", default)]
    pub event_type: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxRunMessageDelta {
    pub run_id: String,
    pub session_id: String,
    pub message_id: String,
    pub content_delta: String,
    pub content_reset: bool,
    pub reasoning_delta: String,
    pub reasoning_reset: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub parts_delta: Vec<BoxMessagePart>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxRunAssistantMessageUpdate {
    pub run_id: String,
    pub session_id: String,
    pub status: String,
    pub reason: String,
    pub error: Option<BoxErrorPayload>,
    pub message: BoxMessage,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxMessage {
    pub id: String,
    #[serde(rename = "type")]
    pub message_type: String,
    pub content: String,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub parts: Vec<BoxMessagePart>,
    pub context_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxMessagePart {
    pub id: String,
    #[serde(rename = "type")]
    pub part_type: String,
    pub text: String,
    pub call_id: String,
    pub tool_name: String,
    pub input: Option<Value>,
    pub state: String,
    pub decision: Option<BoxToolDecision>,
    pub result: Option<BoxToolPartResult>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxToolDecision {
    pub id: String,
    pub action_id: String,
    pub tool_name: String,
    pub status: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxToolPartResult {
    pub id: String,
    pub action_id: String,
    pub tool_name: String,
    pub status: String,
    pub content: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxToolAction {
    pub id: String,
    pub call_ref: String,
    pub tool_name: String,
    pub arguments: Option<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxPermissionDecision {
    pub id: String,
    pub action_id: String,
    pub tool_name: String,
    pub status: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxToolRunPlan {
    pub id: String,
    pub action: BoxToolAction,
    pub decision: BoxPermissionDecision,
    pub plan_status: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxToolOutputUpdatePayload {
    pub run_id: String,
    pub session_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub bytes: u64,
    pub preview: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxTokenUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BoxModelResponse {
    pub id: String,
    pub content: String,
    pub usage: Option<BoxTokenUsage>,
    pub context_tokens: Option<u64>,
    pub context_total_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxToolConfirmation {
    pub id: String,
    pub decision_id: String,
    pub approved: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remember_for_session: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    pub created_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deserializes_go_null_slices_and_maps_gracefully() {
        let provider: BoxProvider = serde_json::from_value(json!({
            "id": "p1",
            "name": "Provider",
            "registeredModels": null
        }))
        .unwrap();
        assert!(provider.registered_models.is_empty());

        let workspace: BoxWorkspace = serde_json::from_value(json!({
            "id": "w1",
            "name": "WS",
            "directories": null,
            "registeredRoleIds": null
        }))
        .unwrap();
        assert!(workspace.directories.is_empty());
        assert!(workspace.registered_role_ids.is_empty());

        let session: BoxSession = serde_json::from_value(json!({
            "id": "s1",
            "roleId": "dev",
            "metadata": null
        }))
        .unwrap();
        assert!(session.metadata.is_empty());

        let msg: BoxMessage = serde_json::from_value(json!({
            "id": "m1",
            "type": "assistant",
            "content": "ok",
            "parts": null
        }))
        .unwrap();
        assert!(msg.parts.is_empty());
    }
}
