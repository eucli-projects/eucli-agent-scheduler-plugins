use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WireError {
    #[error("failed to serialize Pi RPC command: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("Pi RPC record must not contain embedded CR/LF")]
    EmbeddedLineBreak,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiImageContent {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub data: String,
    pub mime_type: String,
}

impl PiImageContent {
    pub fn new(mime_type: String, data: String) -> Self {
        Self {
            kind: "image",
            data,
            mime_type,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PiRpcCommand {
    GetState {
        id: String,
    },
    GetAvailableModels {
        id: String,
    },
    GetAvailableThinkingLevels {
        id: String,
    },
    GetCommands {
        id: String,
    },
    #[serde(rename_all = "camelCase")]
    SetModel {
        id: String,
        provider: String,
        model_id: String,
    },
    SetThinkingLevel {
        id: String,
        level: String,
    },
    SetSteeringMode {
        id: String,
        mode: String,
    },
    #[serde(rename_all = "camelCase")]
    Prompt {
        id: String,
        message: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<PiImageContent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        streaming_behavior: Option<String>,
    },
    Steer {
        id: String,
        message: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<PiImageContent>,
    },
    FollowUp {
        id: String,
        message: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<PiImageContent>,
    },
    Abort {
        id: String,
    },
    ExtensionUiResponse {
        id: String,
        #[serde(flatten)]
        body: PiExtensionUiResponseBody,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum PiExtensionUiResponseBody {
    Value { value: String },
    Confirm { confirmed: bool },
    Cancelled { cancelled: bool },
}

pub fn encode_pi_command(cmd: &PiRpcCommand) -> Result<String, WireError> {
    let mut raw = serde_json::to_string(cmd)?;
    if raw.contains('\n') || raw.contains('\r') {
        return Err(WireError::EmbeddedLineBreak);
    }
    raw.push('\n');
    Ok(raw)
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PiModelInfo {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub reasoning: bool,
    pub input: Vec<String>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
}

impl PiModelInfo {
    pub fn qualified_id(&self) -> String {
        if self.provider.trim().is_empty() {
            self.id.clone()
        } else {
            format!("{}/{}", self.provider, self.id)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PiSessionState {
    pub model: Option<PiModelInfo>,
    pub thinking_level: Option<String>,
    pub is_streaming: bool,
    pub is_compacting: bool,
    pub steering_mode: Option<String>,
    pub follow_up_mode: Option<String>,
    pub session_file: Option<String>,
    pub session_id: Option<String>,
    pub session_name: Option<String>,
    pub message_count: u64,
    pub pending_message_count: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PiCommandInfo {
    pub name: String,
    pub description: Option<String>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PiUsageCost {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub total: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PiUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cost: Option<PiUsageCost>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiRpcResponse {
    #[serde(default)]
    pub id: Option<String>,
    pub command: String,
    pub success: bool,
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiExtensionUiRequest {
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub placeholder: Option<String>,
    #[serde(default)]
    pub prefill: Option<String>,
    #[serde(default)]
    pub notify_type: Option<String>,
    #[serde(default)]
    pub timeout: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PiAssistantMessageEvent {
    Start,
    TextStart {
        #[serde(rename = "contentIndex", default)]
        content_index: usize,
    },
    TextDelta {
        #[serde(rename = "contentIndex", default)]
        content_index: usize,
        #[serde(default)]
        delta: String,
    },
    TextEnd {
        #[serde(rename = "contentIndex", default)]
        content_index: usize,
        #[serde(default)]
        content: String,
    },
    ThinkingStart {
        #[serde(rename = "contentIndex", default)]
        content_index: usize,
    },
    ThinkingDelta {
        #[serde(rename = "contentIndex", default)]
        content_index: usize,
        #[serde(default)]
        delta: String,
    },
    ThinkingEnd {
        #[serde(rename = "contentIndex", default)]
        content_index: usize,
        #[serde(default)]
        content: String,
    },
    ToolcallStart {
        #[serde(rename = "contentIndex", default)]
        content_index: usize,
        #[serde(default)]
        id: String,
        #[serde(rename = "toolName", default)]
        tool_name: String,
    },
    ToolcallDelta {
        #[serde(rename = "contentIndex", default)]
        content_index: usize,
        #[serde(default)]
        delta: String,
    },
    ToolcallEnd {
        #[serde(rename = "contentIndex", default)]
        content_index: usize,
        #[serde(rename = "toolCall", default)]
        tool_call: Value,
    },
    Done {
        #[serde(default)]
        reason: String,
        #[serde(default)]
        message: Value,
    },
    Error {
        #[serde(default)]
        reason: String,
        #[serde(default)]
        error: Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PiInboundRecord {
    Response(PiRpcResponse),
    ExtensionUiRequest(PiExtensionUiRequest),
    AgentStart,
    #[serde(rename_all = "camelCase")]
    AgentEnd {
        #[serde(default)]
        messages: Vec<Value>,
        #[serde(default)]
        will_retry: bool,
    },
    AgentSettled {
        #[serde(default)]
        aborted: bool,
    },
    TurnStart,
    #[serde(rename_all = "camelCase")]
    TurnEnd {
        #[serde(default)]
        message: Value,
        #[serde(default)]
        tool_results: Vec<Value>,
    },
    MessageStart {
        #[serde(default)]
        message: Value,
    },
    #[serde(rename_all = "camelCase")]
    MessageUpdate {
        #[serde(default)]
        usage: Option<PiUsage>,
        assistant_message_event: PiAssistantMessageEvent,
    },
    MessageEnd {
        #[serde(default)]
        message: Value,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        #[serde(default)]
        args: Option<Value>,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        #[serde(default)]
        partial_result: Option<Value>,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        #[serde(default)]
        result: Option<Value>,
        #[serde(default)]
        is_error: bool,
    },
    ThinkingLevelChanged {
        level: String,
    },
    #[serde(rename_all = "camelCase")]
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        #[serde(default)]
        error_message: String,
    },
    #[serde(rename_all = "camelCase")]
    AutoRetryEnd {
        success: bool,
        attempt: u32,
        #[serde(default)]
        final_error: Option<String>,
    },
    CompactionStart {
        #[serde(default)]
        reason: String,
    },
    #[serde(rename_all = "camelCase")]
    CompactionEnd {
        #[serde(default)]
        reason: String,
        #[serde(default)]
        aborted: bool,
        #[serde(default)]
        error_message: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ExtensionError {
        #[serde(default)]
        extension_path: String,
        #[serde(default)]
        event: String,
        #[serde(default)]
        error: String,
    },
    #[serde(other)]
    Other,
}

pub fn decode_pi_record(line: &str) -> Result<PiInboundRecord, serde_json::Error> {
    serde_json::from_str(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_commands_and_decodes_events_cleanly() {
        let cmd = PiRpcCommand::Prompt {
            id: "req-1".into(),
            message: "hi".into(),
            images: vec![PiImageContent::new("image/png".into(), "AAAA".into())],
            streaming_behavior: None,
        };
        let encoded = encode_pi_command(&cmd).expect("encode prompt");
        assert!(encoded.ends_with('\n'));
        assert!(encoded.contains(r#""type":"prompt""#));
        assert!(encoded.contains(r#""mimeType":"image/png""#));
        assert!(!encoded.contains("streamingBehavior"));

        let parsed = decode_pi_record(
            r#"{"type":"message_update","usage":{"input":10,"output":2,"totalTokens":12},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"hi"}}"#,
        )
        .expect("decode message_update");
        assert!(matches!(
            parsed,
            PiInboundRecord::MessageUpdate {
                assistant_message_event: PiAssistantMessageEvent::TextDelta { ref delta, .. },
                ..
            } if delta == "hi"
        ));

        let unknown = decode_pi_record(r#"{"type":"future_event_xyz","foo":1}"#).expect("other");
        assert_eq!(unknown, PiInboundRecord::Other);
    }
}
