use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::pi_wire::{PiAssistantMessageEvent, PiImageContent, PiInboundRecord, PiUsage};
use crate::protocol::{WireContentBlock, WireEventBody, WireUsage};

#[derive(Debug, Default)]
pub struct TurnStreamState {
    pub saw_text_delta: bool,
    pub saw_thinking_delta: bool,
    pub emitted_tool_starts: HashSet<String>,
    pub tool_partial_outputs: HashMap<String, String>,
    pub last_usage: Option<WireUsage>,
    pub last_stop_reason: Option<String>,
    pub last_error: Option<String>,
    pub cancel_requested: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompletedTurnSummary {
    pub stop_reason: String,
    pub usage: Option<WireUsage>,
    pub error: Option<String>,
}

/// Convert central protocol content blocks into Pi RPC `(message, images)` payload.
pub fn map_content_blocks(blocks: &[WireContentBlock]) -> (String, Vec<PiImageContent>) {
    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    for block in blocks {
        match block {
            WireContentBlock::Text { text } => {
                if !text.is_empty() {
                    text_parts.push(text.clone());
                }
            }
            WireContentBlock::Image {
                mime_type,
                data_base64,
                ..
            } => {
                images.push(PiImageContent::new(mime_type.clone(), data_base64.clone()));
            }
            WireContentBlock::Resource {
                uri,
                mime_type,
                text,
            } => {
                text_parts.push(format_resource_block(
                    uri,
                    mime_type.as_deref(),
                    text.as_deref(),
                ));
            }
        }
    }

    (text_parts.join("\n\n"), images)
}

/// Map a Pi session event during an active turn into zero or more central wire events.
pub fn map_pi_turn_event(
    state: &mut TurnStreamState,
    record: &PiInboundRecord,
    context_window: Option<u64>,
) -> Vec<WireEventBody> {
    match record {
        PiInboundRecord::MessageStart { message } => {
            if message.get("role").and_then(Value::as_str) == Some("assistant") {
                state.saw_text_delta = false;
                state.saw_thinking_delta = false;
            }
            Vec::new()
        }
        PiInboundRecord::MessageUpdate {
            usage,
            assistant_message_event,
        } => map_message_update(
            state,
            usage.as_ref(),
            assistant_message_event,
            context_window,
        ),
        PiInboundRecord::MessageEnd { message } => map_message_end(state, message, context_window),
        PiInboundRecord::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => map_tool_start(state, tool_call_id, tool_name, args.clone()),
        PiInboundRecord::ToolExecutionUpdate {
            tool_call_id,
            partial_result,
            ..
        } => map_tool_update(state, tool_call_id, partial_result.as_ref()),
        PiInboundRecord::ToolExecutionEnd {
            tool_call_id,
            result,
            is_error,
            ..
        } => map_tool_end(state, tool_call_id, result.as_ref(), *is_error),
        PiInboundRecord::TurnEnd { message, .. } => {
            update_usage_from_message(state, message, context_window);
            Vec::new()
        }
        PiInboundRecord::AgentEnd { messages, .. } => {
            capture_agent_end_error(state, messages);
            Vec::new()
        }
        PiInboundRecord::AutoRetryStart {
            attempt,
            max_attempts,
            delay_ms,
            error_message,
        } => vec![WireEventBody::Notice {
            level: "warn".into(),
            message: format!(
                "Pi auto-retry {attempt}/{max_attempts} in {delay_ms}ms: {error_message}"
            ),
        }],
        PiInboundRecord::AutoRetryEnd {
            success: false,
            attempt,
            final_error,
        } => {
            let msg = final_error
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Pi auto-retry failed after {attempt} attempts"));
            state.last_error = Some(msg.clone());
            vec![WireEventBody::Error {
                code: Some("auto_retry_failed".into()),
                message: msg,
            }]
        }
        PiInboundRecord::CompactionStart { reason } => vec![WireEventBody::Notice {
            level: "info".into(),
            message: format!("Pi context compaction started ({reason})"),
        }],
        PiInboundRecord::CompactionEnd {
            reason,
            aborted,
            error_message,
        } => {
            if let Some(err) = error_message.as_deref().filter(|s| !s.trim().is_empty()) {
                vec![WireEventBody::Notice {
                    level: "warn".into(),
                    message: format!("Pi context compaction failed ({reason}): {err}"),
                }]
            } else if *aborted {
                vec![WireEventBody::Notice {
                    level: "info".into(),
                    message: format!("Pi context compaction aborted ({reason})"),
                }]
            } else {
                vec![WireEventBody::Notice {
                    level: "info".into(),
                    message: format!("Pi context compaction completed ({reason})"),
                }]
            }
        }
        PiInboundRecord::ExtensionError {
            extension_path,
            event,
            error,
        } => vec![WireEventBody::Notice {
            level: "warn".into(),
            message: format!("Pi extension error ({event} in {extension_path}): {error}"),
        }],
        _ => Vec::new(),
    }
}

pub fn resolve_turn_completion(state: &TurnStreamState, aborted: bool) -> CompletedTurnSummary {
    let stop_reason = if aborted || state.cancel_requested {
        "cancelled".to_string()
    } else if state.last_error.is_some() {
        "error".to_string()
    } else {
        state
            .last_stop_reason
            .clone()
            .unwrap_or_else(|| "end_turn".to_string())
    };
    let error = if stop_reason == "cancelled" {
        None
    } else {
        state.last_error.clone()
    };
    CompletedTurnSummary {
        stop_reason,
        usage: state.last_usage.clone(),
        error,
    }
}

fn map_message_update(
    state: &mut TurnStreamState,
    usage: Option<&PiUsage>,
    ev: &PiAssistantMessageEvent,
    context_window: Option<u64>,
) -> Vec<WireEventBody> {
    if let Some(u) = usage.and_then(|u| convert_usage(u, context_window)) {
        state.last_usage = Some(u);
    }
    match ev {
        PiAssistantMessageEvent::TextDelta { delta, .. } if !delta.is_empty() => {
            state.saw_text_delta = true;
            vec![WireEventBody::MessageDelta {
                text: delta.clone(),
            }]
        }
        PiAssistantMessageEvent::ThinkingDelta { delta, .. } if !delta.is_empty() => {
            state.saw_thinking_delta = true;
            vec![WireEventBody::ThoughtDelta {
                text: delta.clone(),
            }]
        }
        PiAssistantMessageEvent::Error { reason, error } => {
            let msg = extract_error_text(error)
                .unwrap_or_else(|| format!("Pi stream ended with error ({reason})"));
            if reason == "aborted" {
                state.last_stop_reason = Some("cancelled".into());
                Vec::new()
            } else {
                state.last_error = Some(msg.clone());
                vec![WireEventBody::Error {
                    code: (!reason.is_empty()).then(|| reason.clone()),
                    message: msg,
                }]
            }
        }
        _ => Vec::new(),
    }
}

fn map_message_end(
    state: &mut TurnStreamState,
    message: &Value,
    context_window: Option<u64>,
) -> Vec<WireEventBody> {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return Vec::new();
    }
    let mut events = Vec::new();

    if let Some(content) = message.get("content").and_then(Value::as_array) {
        for block in content {
            match block.get("type").and_then(Value::as_str) {
                Some("text") if !state.saw_text_delta => {
                    if let Some(text) = block
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        events.push(WireEventBody::MessageDelta {
                            text: text.to_string(),
                        });
                    }
                }
                Some("thinking") if !state.saw_thinking_delta => {
                    if let Some(thinking) = block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        events.push(WireEventBody::ThoughtDelta {
                            text: thinking.to_string(),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(wire_usage) = update_usage_from_message(state, message, context_window) {
        events.push(WireEventBody::UsageUpdated { usage: wire_usage });
    }

    capture_assistant_stop_and_error(state, message, &mut events);
    state.saw_text_delta = false;
    state.saw_thinking_delta = false;
    events
}

fn update_usage_from_message(
    state: &mut TurnStreamState,
    message: &Value,
    context_window: Option<u64>,
) -> Option<WireUsage> {
    let usage_val = message.get("usage")?;
    let parsed: PiUsage = serde_json::from_value(usage_val.clone()).ok()?;
    let wire = convert_usage(&parsed, context_window)?;
    state.last_usage = Some(wire.clone());
    Some(wire)
}

fn capture_assistant_stop_and_error(
    state: &mut TurnStreamState,
    message: &Value,
    events: &mut Vec<WireEventBody>,
) {
    let stop_reason = message.get("stopReason").and_then(Value::as_str);
    let err_msg = message
        .get("errorMessage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match stop_reason {
        Some("aborted") => state.last_stop_reason = Some("cancelled".into()),
        Some("length") => state.last_stop_reason = Some("max_tokens".into()),
        Some("error") => {
            let msg = err_msg.unwrap_or("Pi assistant turn failed").to_string();
            state.last_error = Some(msg.clone());
            events.push(WireEventBody::Error {
                code: Some("assistant_error".into()),
                message: msg,
            });
        }
        _ => {
            if let Some(msg) = err_msg {
                state.last_error = Some(msg.to_string());
                events.push(WireEventBody::Error {
                    code: Some("assistant_error".into()),
                    message: msg.to_string(),
                });
            }
        }
    }
}

fn capture_agent_end_error(state: &mut TurnStreamState, messages: &[Value]) {
    if state.last_error.is_some() {
        return;
    }
    for msg in messages.iter().rev() {
        if msg.get("role").and_then(Value::as_str) == Some("assistant")
            && msg.get("stopReason").and_then(Value::as_str) == Some("error")
        {
            let text = msg
                .get("errorMessage")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Pi agent run failed");
            state.last_error = Some(text.to_string());
            break;
        }
    }
}

fn map_tool_start(
    state: &mut TurnStreamState,
    id: &str,
    tool_name: &str,
    args: Option<Value>,
) -> Vec<WireEventBody> {
    if id.is_empty() || !state.emitted_tool_starts.insert(id.to_string()) {
        return Vec::new();
    }
    state.tool_partial_outputs.remove(id);
    vec![WireEventBody::ToolStarted {
        id: id.to_string(),
        title: tool_name.to_string(),
        kind: Some(classify_tool_kind(tool_name)),
        input: args,
    }]
}

fn map_tool_update(
    state: &mut TurnStreamState,
    id: &str,
    partial_result: Option<&Value>,
) -> Vec<WireEventBody> {
    let Some(text) = partial_result.and_then(extract_tool_text) else {
        return Vec::new();
    };
    let delta = match state.tool_partial_outputs.get(id) {
        Some(prev) if text.starts_with(prev.as_str()) => text[prev.len()..].to_string(),
        _ => text.clone(),
    };
    state.tool_partial_outputs.insert(id.to_string(), text);
    if delta.is_empty() {
        return Vec::new();
    }
    vec![WireEventBody::ToolOutput {
        id: id.to_string(),
        stream: Some("stdout".into()),
        delta,
    }]
}

fn map_tool_end(
    state: &mut TurnStreamState,
    id: &str,
    result: Option<&Value>,
    is_error: bool,
) -> Vec<WireEventBody> {
    state.tool_partial_outputs.remove(id);
    let summary = result.and_then(extract_tool_text);
    vec![WireEventBody::ToolCompleted {
        id: id.to_string(),
        status: if is_error {
            "failed".into()
        } else {
            "completed".into()
        },
        output: (!is_error).then_some(summary.clone()).flatten(),
        error: is_error.then_some(summary).flatten(),
    }]
}

fn convert_usage(u: &PiUsage, context_window: Option<u64>) -> Option<WireUsage> {
    let has_tokens = u.input.is_some_and(|v| v > 0)
        || u.output.is_some_and(|v| v > 0)
        || u.total_tokens.is_some_and(|v| v > 0)
        || u.cost
            .as_ref()
            .and_then(|c| c.total)
            .is_some_and(|v| v > 0.0);
    if !has_tokens {
        return None;
    }
    let total_tokens = u.total_tokens.or_else(|| match (u.input, u.output) {
        (Some(i), Some(o)) => Some(i + o + u.cache_read.unwrap_or(0) + u.cache_write.unwrap_or(0)),
        _ => None,
    });
    let context_used = u
        .input
        .map(|i| i + u.cache_read.unwrap_or(0) + u.cache_write.unwrap_or(0));
    let wire = WireUsage {
        input_tokens: u.input,
        output_tokens: u.output,
        cached_input_tokens: u.cache_read,
        total_tokens,
        context_used,
        context_size: context_window,
        cost_usd: u.cost.as_ref().and_then(|c| c.total),
    };
    (!wire.is_empty()).then_some(wire)
}

fn extract_tool_text(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        return (!s.is_empty()).then(|| s.to_string());
    }
    if let Some(content) = val.get("content") {
        return extract_content_blocks_text(content);
    }
    None
}

fn extract_content_blocks_text(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => (!s.is_empty()).then(|| s.clone()),
        Value::Array(items) => {
            let parts: Vec<&str> = items
                .iter()
                .filter_map(|item| {
                    item.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| item.as_str())
                })
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

fn extract_error_text(val: &Value) -> Option<String> {
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            val.get("errorMessage")
                .or_else(|| val.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
}

fn format_resource_block(uri: &str, mime_type: Option<&str>, text: Option<&str>) -> String {
    let header = match mime_type {
        Some(mime) if !mime.is_empty() => format!("[Resource: {uri} ({mime})]"),
        _ => format!("[Resource: {uri}]"),
    };
    match text {
        Some(body) if !body.is_empty() => format!("{header}\n{body}"),
        _ => header,
    }
}

pub fn classify_tool_kind(tool_name: &str) -> String {
    match tool_name.to_ascii_lowercase().as_str() {
        "bash" | "powershell" | "codemode" => "execute".into(),
        "read" | "grep" | "find" | "ls" => "read".into(),
        "edit" | "write" => "edit".into(),
        "tool_search" => "search".into(),
        _ => "tool".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_text_image_and_resource_blocks() {
        let (msg, imgs) = map_content_blocks(&[
            WireContentBlock::Text {
                text: "inspect".into(),
            },
            WireContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: "AAAA".into(),
                filename: Some("a.png".into()),
            },
            WireContentBlock::Resource {
                uri: "file:///a.rs".into(),
                mime_type: Some("text/rust".into()),
                text: Some("fn x() {}".into()),
            },
        ]);
        assert!(msg.contains("inspect"));
        assert!(msg.contains("[Resource: file:///a.rs (text/rust)]"));
        assert!(msg.contains("fn x() {}"));
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].mime_type, "image/png");
        assert_eq!(imgs[0].data, "AAAA");
    }

    #[test]
    fn computes_incremental_tool_output_deltas_and_usage() {
        let mut st = TurnStreamState::default();
        let e1 = map_pi_turn_event(
            &mut st,
            &PiInboundRecord::ToolExecutionStart {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                args: Some(json!({"command": "ls"})),
            },
            Some(200_000),
        );
        assert!(matches!(
            e1.as_slice(),
            [WireEventBody::ToolStarted { id, kind: Some(k), .. }] if id == "c1" && k == "execute"
        ));

        let u1 = map_pi_turn_event(
            &mut st,
            &PiInboundRecord::ToolExecutionUpdate {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                partial_result: Some(json!({"content": [{"type": "text", "text": "a\n"}]})),
            },
            None,
        );
        let u2 = map_pi_turn_event(
            &mut st,
            &PiInboundRecord::ToolExecutionUpdate {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                partial_result: Some(json!({"content": [{"type": "text", "text": "a\nb\n"}]})),
            },
            None,
        );
        assert_eq!(
            u1,
            vec![WireEventBody::ToolOutput {
                id: "c1".into(),
                stream: Some("stdout".into()),
                delta: "a\n".into(),
            }]
        );
        assert_eq!(
            u2,
            vec![WireEventBody::ToolOutput {
                id: "c1".into(),
                stream: Some("stdout".into()),
                delta: "b\n".into(),
            }]
        );
    }
}
