use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClaudeWireError {
    #[error("Claude NDJSON frame contains embedded line breaks")]
    EmbeddedNewline,
    #[error("failed to serialize Claude NDJSON frame: {source}")]
    Serialize {
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to deserialize Claude NDJSON frame: {source}")]
    Deserialize {
        #[source]
        source: serde_json::Error,
    },
}

// ============================================================================
// Outbound Stdin Messages (Plugin -> Claude CLI)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClaudeStdinMessage {
    User {
        message: AnthropicUserMessage,
        parent_tool_use_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        priority: Option<String>,
    },
    ControlRequest {
        request_id: String,
        request: OutboundControlRequest,
    },
    ControlResponse {
        response: OutboundControlResponseBody,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AnthropicUserMessage {
    pub role: &'static str,
    pub content: Vec<AnthropicUserBlock>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnthropicUserBlock {
    Text { text: String },
    Image { source: AnthropicImageSource },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AnthropicImageSource {
    #[serde(rename = "type")]
    pub source_type: &'static str,
    pub media_type: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub enum OutboundControlRequest {
    Initialize {
        #[serde(rename = "appendSystemPrompt", skip_serializing_if = "Option::is_none")]
        append_system_prompt: Option<String>,
    },
    SetModel {
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    SetPermissionMode {
        mode: String,
    },
    Interrupt,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub enum OutboundControlResponseBody {
    Success { request_id: String, response: Value },
    Error { request_id: String, error: String },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "behavior", rename_all = "snake_case")]
pub enum PermissionToolResponse {
    Allow {
        #[serde(rename = "updatedInput")]
        updated_input: Map<String, Value>,
        #[serde(rename = "toolUseID", skip_serializing_if = "Option::is_none")]
        tool_use_id: Option<String>,
        #[serde(
            rename = "decisionClassification",
            skip_serializing_if = "Option::is_none"
        )]
        decision_classification: Option<String>,
    },
    Deny {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        interrupt: Option<bool>,
        #[serde(rename = "toolUseID", skip_serializing_if = "Option::is_none")]
        tool_use_id: Option<String>,
        #[serde(
            rename = "decisionClassification",
            skip_serializing_if = "Option::is_none"
        )]
        decision_classification: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ElicitationToolResponse {
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<BTreeMap<String, Value>>,
}

// ============================================================================
// Inbound Stdout Messages (Claude CLI -> Plugin)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClaudeStdoutMessage {
    System(ClaudeSystemMessage),
    ControlResponse {
        response: InboundControlResponseBody,
    },
    ControlRequest {
        request_id: String,
        request: InboundControlRequest,
    },
    ControlCancelRequest {
        request_id: String,
    },
    StreamEvent {
        event: Value,
        #[serde(default)]
        parent_tool_use_id: Option<String>,
        #[serde(default)]
        session_id: Option<String>,
    },
    Assistant {
        message: Value,
        #[serde(default)]
        parent_tool_use_id: Option<String>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        session_id: Option<String>,
    },
    User {
        message: Value,
        #[serde(default)]
        parent_tool_use_id: Option<String>,
        #[serde(default)]
        tool_use_result: Option<Value>,
        #[serde(default)]
        session_id: Option<String>,
    },
    Result(ClaudeResultMessage),
    KeepAlive,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ClaudeSystemMessage {
    #[serde(default)]
    pub subtype: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub claude_code_version: Option<String>,
    #[serde(default)]
    pub slash_commands: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(rename = "permissionMode", default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub output_style: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub enum InboundControlResponseBody {
    Success {
        request_id: String,
        #[serde(default)]
        response: Option<Value>,
    },
    Error {
        request_id: String,
        error: String,
    },
}

impl InboundControlResponseBody {
    pub fn request_id(&self) -> &str {
        match self {
            Self::Success { request_id, .. } | Self::Error { request_id, .. } => request_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub enum InboundControlRequest {
    CanUseTool(CanUseToolRequest),
    Elicitation(ElicitationControlRequest),
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CanUseToolRequest {
    pub tool_name: String,
    #[serde(default)]
    pub input: Map<String, Value>,
    pub tool_use_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub decision_reason: Option<String>,
    #[serde(default)]
    pub blocked_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ElicitationControlRequest {
    #[serde(default)]
    pub mcp_server_name: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub elicitation_id: Option<String>,
    #[serde(default)]
    pub requested_schema: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct InitializeResponseData {
    #[serde(default)]
    pub commands: Vec<ClaudeSlashCommand>,
    #[serde(default)]
    pub output_style: String,
    #[serde(default)]
    pub available_output_styles: Vec<String>,
    #[serde(default)]
    pub models: Vec<ClaudeModelInfo>,
    #[serde(default)]
    pub current_permission_mode: Option<String>,
    #[serde(default)]
    pub claude_code_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeSlashCommand {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub argument_hint: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeModelInfo {
    pub value: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub supported_effort_levels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ClaudeResultMessage {
    #[serde(default)]
    pub subtype: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub total_cost_usd: Option<f64>,
    #[serde(default)]
    pub usage: Option<Value>,
    #[serde(rename = "modelUsage", default)]
    pub model_usage: BTreeMap<String, ClaudeModelUsage>,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClaudeModelUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub context_window: Option<u64>,
}

pub fn encode_claude_stdin(msg: &ClaudeStdinMessage) -> Result<String, ClaudeWireError> {
    let mut encoded =
        serde_json::to_string(msg).map_err(|source| ClaudeWireError::Serialize { source })?;
    if encoded.contains('\n') || encoded.contains('\r') {
        return Err(ClaudeWireError::EmbeddedNewline);
    }
    encoded.push('\n');
    Ok(encoded)
}

pub fn decode_claude_stdout(line: &str) -> Result<ClaudeStdoutMessage, ClaudeWireError> {
    serde_json::from_str(line.trim()).map_err(|source| ClaudeWireError::Deserialize { source })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn encodes_control_requests_and_decodes_interleaved_hooks_before_init_response() {
        let init_req = ClaudeStdinMessage::ControlRequest {
            request_id: "req-1".into(),
            request: OutboundControlRequest::Initialize {
                append_system_prompt: Some("Stay concise.".into()),
            },
        };
        let encoded = encode_claude_stdin(&init_req).unwrap();
        let parsed: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(parsed["type"], "control_request");
        assert_eq!(parsed["request_id"], "req-1");
        assert_eq!(parsed["request"]["subtype"], "initialize");
        assert_eq!(parsed["request"]["appendSystemPrompt"], "Stay concise.");

        let hook_started = decode_claude_stdout(
            r#"{"type":"system","subtype":"hook_started","hook_id":"h1","session_id":"sid-7"}"#,
        )
        .unwrap();
        assert!(matches!(
            hook_started,
            ClaudeStdoutMessage::System(ClaudeSystemMessage {
                ref subtype,
                ref session_id,
                ..
            }) if subtype == "hook_started" && session_id.as_deref() == Some("sid-7")
        ));

        let init_resp = decode_claude_stdout(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{"commands":[],"agents":[],"output_style":"default","available_output_styles":["default","Concise"],"models":[{"value":"sonnet","displayName":"Sonnet","description":"Fast"}],"account":{}}}}"#,
        )
        .unwrap();
        match init_resp {
            ClaudeStdoutMessage::ControlResponse {
                response:
                    InboundControlResponseBody::Success {
                        request_id,
                        response: Some(body),
                    },
            } => {
                assert_eq!(request_id, "req-1");
                let data: InitializeResponseData = serde_json::from_value(body).unwrap();
                assert_eq!(data.output_style, "default");
                assert_eq!(data.models.len(), 1);
                assert_eq!(data.models[0].display_name, "Sonnet");
            }
            other => panic!("unexpected parsed init response: {other:?}"),
        }
    }

    #[test]
    fn encodes_permission_allow_and_deny_responses_matching_zod_schema() {
        let mut original = Map::new();
        original.insert("command".into(), json!("git status"));
        let allow = PermissionToolResponse::Allow {
            updated_input: original,
            tool_use_id: Some("toolu_1".into()),
            decision_classification: Some("user_temporary".into()),
        };
        let val = serde_json::to_value(&allow).unwrap();
        assert_eq!(val["behavior"], "allow");
        assert!(val["updatedInput"].is_object());
        assert_eq!(val["updatedInput"]["command"], "git status");
        assert_eq!(val["toolUseID"], "toolu_1");
        assert_eq!(val["decisionClassification"], "user_temporary");

        let deny = PermissionToolResponse::Deny {
            message: "nope".into(),
            interrupt: Some(true),
            tool_use_id: Some("toolu_1".into()),
            decision_classification: Some("user_reject".into()),
        };
        let dval = serde_json::to_value(&deny).unwrap();
        assert_eq!(dval["behavior"], "deny");
        assert_eq!(dval["message"], "nope");
        assert_eq!(dval["interrupt"], true);
        assert_eq!(dval["decisionClassification"], "user_reject");
    }
}
