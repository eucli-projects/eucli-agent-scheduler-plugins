use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub const PLUGIN_PROTOCOL_VERSION: u32 = 1;
pub const PLUGIN_ID: &str = "codex";
pub const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("unsupported protocol version {actual} (expected {expected})")]
    InvalidProtocolVersion { expected: u32, actual: u32 },
    #[error("NDJSON frame must not contain embedded line breaks")]
    EmbeddedNewline,
    #[error("NDJSON line is empty")]
    EmptyLine,
    #[error("failed to serialize protocol message: {source}")]
    Serialize {
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to deserialize protocol message: {source}")]
    Deserialize {
        #[source]
        source: serde_json::Error,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PluginCapabilities {
    pub resume: bool,
    pub multimodal_image: bool,
    pub steering: bool,
    pub elicitation: bool,
    pub config_options: bool,
    pub commands: bool,
    pub plan: bool,
    pub usage: bool,
}

impl PluginCapabilities {
    pub fn codex_native() -> Self {
        Self {
            resume: true,
            multimodal_image: true,
            steering: true,
            elicitation: true,
            config_options: true,
            commands: false,
            plan: true,
            usage: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MigrationStatus {
    Success,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MigrationState {
    DataUnchanged,
    Migrated,
    Recovered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationReport {
    pub status: MigrationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration_state: Option<MigrationState>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOpenMode {
    New,
    Resume,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WireContentBlock {
    Text {
        text: String,
    },
    Image {
        mime_type: String,
        data_base64: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    Resource {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireOptionChoice {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireOptionDescriptor {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub category: String,
    pub option_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<WireOptionChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_value: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePermissionOption {
    pub id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireElicitationFieldOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireElicitationField {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub kind: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<WireElicitationFieldOption>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WireUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePlanEntry {
    pub content: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WireEventBody {
    MessageDelta {
        text: String,
    },
    ThoughtDelta {
        text: String,
    },
    ToolStarted {
        id: String,
        title: String,
        #[serde(rename = "toolKind", default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
    },
    ToolOutput {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream: Option<String>,
        delta: String,
    },
    ToolCompleted {
        id: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    PlanUpdated {
        entries: Vec<WirePlanEntry>,
    },
    UsageUpdated {
        usage: WireUsage,
    },
    OptionsUpdated {
        options: Vec<WireOptionDescriptor>,
    },
    Notice {
        level: String,
        message: String,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireManagedProcessKind {
    Shared,
    Session,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireManagedProcess {
    pub process_id: String,
    pub kind: WireManagedProcessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub session_ids: Vec<String>,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostEnvelope {
    pub protocol_version: u32,
    #[serde(flatten)]
    pub message: HostMessage,
}

impl HostEnvelope {
    pub fn new(message: HostMessage) -> Self {
        Self {
            protocol_version: PLUGIN_PROTOCOL_VERSION,
            message,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum HostMessage {
    Hello {
        request_id: String,
        plugin_id: String,
        host_version: String,
        data_directory: String,
        #[serde(default)]
        plugin_config: BTreeMap<String, Value>,
    },
    Ping {
        sequence: u64,
    },
    Stop {
        request_id: String,
    },
    SessionOptions {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin_config: Option<BTreeMap<String, Value>>,
    },
    SessionOpen {
        request_id: String,
        session_id: String,
        mode: SessionOpenMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_session_id: Option<String>,
        cwd: String,
        #[serde(default)]
        options: BTreeMap<String, Value>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        permission_policy: String,
        #[serde(default)]
        plugin_config: BTreeMap<String, Value>,
    },
    SessionUpdate {
        request_id: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        options: BTreeMap<String, Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_policy: Option<String>,
    },
    SessionClose {
        request_id: String,
        session_id: String,
        reason: String,
    },
    Prompt {
        request_id: String,
        session_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    },
    Steer {
        request_id: String,
        session_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    },
    Cancel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_request_id: Option<String>,
    },
    PermissionResponse {
        request_id: String,
        session_id: String,
        allow: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    ElicitationResponse {
        request_id: String,
        session_id: String,
        status: String,
        #[serde(default)]
        answers: BTreeMap<String, Value>,
    },
    ProcessStop {
        request_id: String,
        process_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginEnvelope {
    pub protocol_version: u32,
    #[serde(flatten)]
    pub message: PluginMessage,
}

impl PluginEnvelope {
    pub fn new(message: PluginMessage) -> Self {
        Self {
            protocol_version: PLUGIN_PROTOCOL_VERSION,
            message,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PluginMessage {
    Ready {
        request_id: String,
        plugin_id: String,
        #[serde(default)]
        capabilities: PluginCapabilities,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<WireOptionDescriptor>,
    },
    Pong {
        sequence: u64,
    },
    Stopped {
        request_id: String,
    },
    SessionOptionsResult {
        request_id: String,
        #[serde(default)]
        options: Vec<WireOptionDescriptor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    SessionOpened {
        request_id: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_session_id: Option<String>,
        #[serde(default)]
        applied_options: BTreeMap<String, Value>,
        #[serde(default)]
        options: Vec<WireOptionDescriptor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    SessionUpdated {
        request_id: String,
        session_id: String,
        #[serde(default)]
        applied_options: BTreeMap<String, Value>,
        #[serde(default)]
        options: Vec<WireOptionDescriptor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    SessionClosed {
        request_id: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    TurnCompleted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        session_id: String,
        turn: u64,
        stop_reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<WireUsage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    SteerAck {
        request_id: String,
        session_id: String,
        turn: u64,
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Event {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<u64>,
        body: WireEventBody,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<Value>,
    },
    PermissionRequest {
        request_id: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
        #[serde(default)]
        options: Vec<WirePermissionOption>,
    },
    ElicitationRequest {
        request_id: String,
        session_id: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default)]
        fields: Vec<WireElicitationField>,
    },
    ProcessesUpdated {
        #[serde(default)]
        processes: Vec<WireManagedProcess>,
    },
    ProcessStopped {
        request_id: String,
        process_id: String,
        stopped: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        code: String,
        message: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProtocolVersionHeader {
    protocol_version: u32,
}

fn encode_framed_line<T: Serialize>(
    protocol_version: u32,
    envelope: &T,
) -> Result<String, ProtocolError> {
    if protocol_version != PLUGIN_PROTOCOL_VERSION {
        return Err(ProtocolError::InvalidProtocolVersion {
            expected: PLUGIN_PROTOCOL_VERSION,
            actual: protocol_version,
        });
    }
    let mut encoded =
        serde_json::to_string(envelope).map_err(|source| ProtocolError::Serialize { source })?;
    if encoded.contains('\n') || encoded.contains('\r') {
        return Err(ProtocolError::EmbeddedNewline);
    }
    encoded.push('\n');
    Ok(encoded)
}

fn sanitize_ndjson_line(line: &str) -> Result<&str, ProtocolError> {
    let without_lf = line.strip_suffix('\n').unwrap_or(line);
    let without_crlf = without_lf.strip_suffix('\r').unwrap_or(without_lf);
    if without_crlf.contains('\n') || without_crlf.contains('\r') {
        return Err(ProtocolError::EmbeddedNewline);
    }
    let trimmed = without_crlf.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::EmptyLine);
    }
    Ok(trimmed)
}

fn decode_versioned_line<T: serde::de::DeserializeOwned>(line: &str) -> Result<T, ProtocolError> {
    let trimmed = sanitize_ndjson_line(line)?;
    let header: ProtocolVersionHeader =
        serde_json::from_str(trimmed).map_err(|source| ProtocolError::Deserialize { source })?;
    if header.protocol_version != PLUGIN_PROTOCOL_VERSION {
        return Err(ProtocolError::InvalidProtocolVersion {
            expected: PLUGIN_PROTOCOL_VERSION,
            actual: header.protocol_version,
        });
    }
    serde_json::from_str(trimmed).map_err(|source| ProtocolError::Deserialize { source })
}

pub fn decode_host_line(line: &str) -> Result<HostEnvelope, ProtocolError> {
    decode_versioned_line(line)
}

pub fn encode_plugin_line(envelope: &PluginEnvelope) -> Result<String, ProtocolError> {
    encode_framed_line(envelope.protocol_version, envelope)
}

pub fn decode_plugin_line(line: &str) -> Result<PluginEnvelope, ProtocolError> {
    decode_versioned_line(line)
}

pub fn encode_host_line(envelope: &HostEnvelope) -> Result<String, ProtocolError> {
    encode_framed_line(envelope.protocol_version, envelope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_host_and_plugin_envelopes() {
        let host = HostEnvelope::new(HostMessage::Prompt {
            request_id: "r1".into(),
            session_id: "s1".into(),
            turn: 1,
            blocks: vec![
                WireContentBlock::Text {
                    text: "line1\nline2".into(),
                },
                WireContentBlock::Image {
                    mime_type: "image/png".into(),
                    data_base64: "iVBORw0KGgo=".into(),
                    filename: Some("demo.png".into()),
                },
            ],
        });
        let encoded_host = encode_host_line(&host).expect("encode host");
        assert!(encoded_host.ends_with('\n'));
        assert!(!encoded_host[..encoded_host.len() - 1].contains('\n'));
        assert_eq!(decode_host_line(&encoded_host).expect("decode host"), host);

        let plugin = PluginEnvelope::new(PluginMessage::Event {
            session_id: "s1".into(),
            turn: Some(1),
            body: WireEventBody::ToolStarted {
                id: "t1".into(),
                title: "cargo test".into(),
                kind: Some("execute".into()),
                input: Some(json!({"command": "cargo test"})),
            },
            raw: None,
        });
        let encoded_plugin = encode_plugin_line(&plugin).expect("encode plugin");
        assert!(encoded_plugin.contains(r#""toolKind":"execute""#));
        assert_eq!(
            decode_plugin_line(&encoded_plugin).expect("decode plugin"),
            plugin
        );

        let update = HostEnvelope::new(HostMessage::SessionUpdate {
            request_id: "upd-1".into(),
            session_id: "s1".into(),
            options: BTreeMap::from([("effort".into(), json!("xhigh"))]),
            permission_policy: Some("auto_approve".into()),
        });
        let encoded_upd = encode_host_line(&update).expect("encode update");
        assert!(encoded_upd.contains(r#""type":"session_update""#));
        assert_eq!(
            decode_host_line(&encoded_upd).expect("decode update"),
            update
        );

        let updated = PluginEnvelope::new(PluginMessage::SessionUpdated {
            request_id: "upd-1".into(),
            session_id: "s1".into(),
            applied_options: BTreeMap::from([("effort".into(), json!("xhigh"))]),
            options: Vec::new(),
            error: None,
        });
        let encoded_updated = encode_plugin_line(&updated).expect("encode updated");
        assert!(encoded_updated.contains(r#""type":"session_updated""#));
        assert_eq!(
            decode_plugin_line(&encoded_updated).expect("decode updated"),
            updated
        );

        let proc_stop = HostEnvelope::new(HostMessage::ProcessStop {
            request_id: "pstop-1".into(),
            process_id: "shared:default".into(),
            reason: Some("restart".into()),
        });
        let encoded_pstop = encode_host_line(&proc_stop).expect("encode process_stop");
        assert!(encoded_pstop.contains(r#""type":"process_stop""#));
        assert_eq!(
            decode_host_line(&encoded_pstop).expect("decode process_stop"),
            proc_stop
        );

        let procs_updated = PluginEnvelope::new(PluginMessage::ProcessesUpdated {
            processes: vec![WireManagedProcess {
                process_id: "shared:default".into(),
                kind: WireManagedProcessKind::Shared,
                pid: Some(1234),
                command: "codex app-server".into(),
                cwd: Some("/repo".into()),
                session_ids: vec!["s1".into(), "s2".into()],
                started_at: "2026-04-17T12:00:00.000Z".into(),
            }],
        });
        let encoded_procs = encode_plugin_line(&procs_updated).expect("encode processes_updated");
        assert!(encoded_procs.contains(r#""type":"processes_updated""#));
        assert_eq!(
            decode_plugin_line(&encoded_procs).expect("decode processes_updated"),
            procs_updated
        );

        let proc_stopped = PluginEnvelope::new(PluginMessage::ProcessStopped {
            request_id: "pstop-1".into(),
            process_id: "shared:default".into(),
            stopped: true,
            error: None,
        });
        let encoded_pstopped = encode_plugin_line(&proc_stopped).expect("encode process_stopped");
        assert!(encoded_pstopped.contains(r#""type":"process_stopped""#));
        assert_eq!(
            decode_plugin_line(&encoded_pstopped).expect("decode process_stopped"),
            proc_stopped
        );
    }

    #[test]
    fn rejects_invalid_version_empty_and_embedded_newline() {
        assert!(matches!(
            decode_host_line(r#"{"protocolVersion":2,"type":"ping","sequence":1}"#),
            Err(ProtocolError::InvalidProtocolVersion {
                expected: 1,
                actual: 2
            })
        ));
        assert!(matches!(
            decode_host_line("   \r\n"),
            Err(ProtocolError::EmptyLine)
        ));
        assert!(matches!(
            decode_host_line(
                "{\"protocolVersion\":1,\"type\":\"ping\",\"sequence\":1}\n{\"protocolVersion\":1,\"type\":\"ping\",\"sequence\":2}"
            ),
            Err(ProtocolError::EmbeddedNewline)
        ));
    }
}
