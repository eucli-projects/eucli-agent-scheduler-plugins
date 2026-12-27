use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::claude_wire::{
    AnthropicImageSource, AnthropicUserBlock, ClaudeResultMessage, ClaudeSystemMessage,
};
use crate::protocol::{WireContentBlock, WireEventBody, WirePlanEntry, WireUsage};

#[derive(Debug, Default)]
pub struct TurnStreamState {
    pub saw_stream_deltas: bool,
    pub emitted_tool_starts: HashSet<String>,
    pub active_blocks: HashMap<usize, ActiveStreamBlock>,
}

#[derive(Debug, Clone)]
pub enum ActiveStreamBlock {
    Text,
    Thinking,
    ToolUse {
        id: String,
        name: String,
        input_json: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct MappedTurnResult {
    pub stop_reason: String,
    pub usage: Option<WireUsage>,
    pub error: Option<String>,
}

pub fn map_content_blocks(blocks: &[WireContentBlock]) -> Vec<AnthropicUserBlock> {
    blocks.iter().map(map_single_content_block).collect()
}

fn map_single_content_block(block: &WireContentBlock) -> AnthropicUserBlock {
    match block {
        WireContentBlock::Text { text } => AnthropicUserBlock::Text { text: text.clone() },
        WireContentBlock::Image {
            mime_type,
            data_base64,
            ..
        } => AnthropicUserBlock::Image {
            source: AnthropicImageSource {
                source_type: "base64",
                media_type: mime_type.clone(),
                data: data_base64.clone(),
            },
        },
        WireContentBlock::Resource {
            uri,
            mime_type,
            text,
        } => {
            let header = match mime_type {
                Some(mime) if !mime.is_empty() => format!("[Resource: {uri} ({mime})]"),
                _ => format!("[Resource: {uri}]"),
            };
            let body = match text {
                Some(content) if !content.is_empty() => format!("{header}\n{content}"),
                _ => header,
            };
            AnthropicUserBlock::Text { text: body }
        }
    }
}

pub fn map_system_event(sys: &ClaudeSystemMessage) -> Vec<WireEventBody> {
    if sys.subtype != "init" || sys.slash_commands.is_empty() {
        return Vec::new();
    }
    vec![WireEventBody::Notice {
        level: "info".into(),
        message: format!(
            "Available slash commands: {}",
            sys.slash_commands.join(", ")
        ),
    }]
}

pub fn map_stream_event(state: &mut TurnStreamState, event: &Value) -> Vec<WireEventBody> {
    let Some(event_type) = event.get("type").and_then(Value::as_str) else {
        return Vec::new();
    };
    match event_type {
        "message_start" => {
            state.saw_stream_deltas = false;
            state.active_blocks.clear();
            Vec::new()
        }
        "content_block_start" => map_content_block_start(state, event),
        "content_block_delta" => map_content_block_delta(state, event),
        "content_block_stop" => {
            if let Some(index) = event.get("index").and_then(Value::as_u64) {
                state.active_blocks.remove(&(index as usize));
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn map_content_block_start(state: &mut TurnStreamState, event: &Value) -> Vec<WireEventBody> {
    let Some(index) = event.get("index").and_then(Value::as_u64) else {
        return Vec::new();
    };
    let Some(block) = event.get("content_block") else {
        return Vec::new();
    };
    let idx = index as usize;
    match block.get("type").and_then(Value::as_str) {
        Some("tool_use") => map_stream_tool_start(state, idx, block),
        Some("text") => {
            state.active_blocks.insert(idx, ActiveStreamBlock::Text);
            emit_initial_text(state, block.get("text").and_then(Value::as_str), false)
        }
        Some("thinking") => {
            state.active_blocks.insert(idx, ActiveStreamBlock::Thinking);
            emit_initial_text(state, block.get("thinking").and_then(Value::as_str), true)
        }
        _ => Vec::new(),
    }
}

fn map_stream_tool_start(
    state: &mut TurnStreamState,
    idx: usize,
    block: &Value,
) -> Vec<WireEventBody> {
    let id = block
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let name = block
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string();
    state.active_blocks.insert(
        idx,
        ActiveStreamBlock::ToolUse {
            id: id.clone(),
            name: name.clone(),
            input_json: String::new(),
        },
    );
    if id.is_empty() || !state.emitted_tool_starts.insert(id.clone()) {
        return Vec::new();
    }
    state.saw_stream_deltas = true;
    let input = block
        .get("input")
        .filter(|v| !matches!(v, Value::Object(m) if m.is_empty()))
        .cloned();
    vec![WireEventBody::ToolStarted {
        id,
        title: name.clone(),
        kind: Some(classify_tool_kind(&name)),
        input,
    }]
}

fn emit_initial_text(
    state: &mut TurnStreamState,
    text: Option<&str>,
    is_thinking: bool,
) -> Vec<WireEventBody> {
    let Some(content) = text.filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    state.saw_stream_deltas = true;
    if is_thinking {
        vec![WireEventBody::ThoughtDelta {
            text: content.to_string(),
        }]
    } else {
        vec![WireEventBody::MessageDelta {
            text: content.to_string(),
        }]
    }
}

fn map_content_block_delta(state: &mut TurnStreamState, event: &Value) -> Vec<WireEventBody> {
    let Some(delta) = event.get("delta") else {
        return Vec::new();
    };
    match delta.get("type").and_then(Value::as_str) {
        Some("text_delta") => {
            let Some(text) = delta
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Vec::new();
            };
            state.saw_stream_deltas = true;
            vec![WireEventBody::MessageDelta {
                text: text.to_string(),
            }]
        }
        Some("thinking_delta") => {
            let Some(thinking) = delta
                .get("thinking")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Vec::new();
            };
            state.saw_stream_deltas = true;
            vec![WireEventBody::ThoughtDelta {
                text: thinking.to_string(),
            }]
        }
        Some("input_json_delta") => {
            if let (Some(idx), Some(chunk)) = (
                event.get("index").and_then(Value::as_u64),
                delta.get("partial_json").and_then(Value::as_str),
            ) && let Some(ActiveStreamBlock::ToolUse { input_json, .. }) =
                state.active_blocks.get_mut(&(idx as usize))
            {
                input_json.push_str(chunk);
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

pub fn map_assistant_message(
    state: &mut TurnStreamState,
    message: &Value,
    error: Option<&str>,
) -> Vec<WireEventBody> {
    let mut events = Vec::new();
    if let Some(code) = error {
        events.push(WireEventBody::Error {
            code: Some(code.to_string()),
            message: format!("Claude assistant error: {code}"),
        });
    }

    if let Some(content) = message.get("content").and_then(Value::as_array) {
        for block in content {
            map_assistant_block(state, block, &mut events);
        }
    }

    state.saw_stream_deltas = false;
    events
}

fn map_assistant_block(
    state: &mut TurnStreamState,
    block: &Value,
    events: &mut Vec<WireEventBody>,
) {
    match block.get("type").and_then(Value::as_str) {
        Some("text") if !state.saw_stream_deltas => {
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
        Some("thinking") if !state.saw_stream_deltas => {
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
        Some("tool_use") => map_assistant_tool_use(state, block, events),
        _ => {}
    }
}

fn map_assistant_tool_use(
    state: &mut TurnStreamState,
    block: &Value,
    events: &mut Vec<WireEventBody>,
) {
    let id = block.get("id").and_then(Value::as_str).unwrap_or("");
    let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
    let input = block.get("input").cloned();

    if !id.is_empty() && state.emitted_tool_starts.insert(id.to_string()) {
        events.push(WireEventBody::ToolStarted {
            id: id.to_string(),
            title: name.to_string(),
            kind: Some(classify_tool_kind(name)),
            input: input.clone(),
        });
    }

    if name == "TodoWrite"
        && let Some(entries) = input.as_ref().and_then(extract_todo_entries)
    {
        events.push(WireEventBody::PlanUpdated { entries });
    }
}

fn extract_todo_entries(input: &Value) -> Option<Vec<WirePlanEntry>> {
    let todos = input.get("todos")?.as_array()?;
    let mut entries = Vec::with_capacity(todos.len());
    for item in todos {
        let Some(content) = item.get("content").and_then(Value::as_str) else {
            continue;
        };
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending")
            .to_string();
        let priority = item
            .get("priority")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        entries.push(WirePlanEntry {
            content: content.to_string(),
            status,
            priority,
        });
    }
    (!entries.is_empty()).then_some(entries)
}

pub fn map_user_tool_results(
    message: &Value,
    tool_use_result: Option<&Value>,
) -> Vec<WireEventBody> {
    let Some(content) = message.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut events = Vec::new();
    for block in content {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
            continue;
        };
        let is_error = block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let summary = block
            .get("content")
            .and_then(extract_tool_result_text)
            .or_else(|| tool_use_result.and_then(extract_tool_result_text));
        events.push(WireEventBody::ToolCompleted {
            id: id.to_string(),
            status: if is_error {
                "failed".into()
            } else {
                "completed".into()
            },
            output: (!is_error).then_some(summary.clone()).flatten(),
            error: is_error.then_some(summary).flatten(),
        });
    }
    events
}

fn extract_tool_result_text(value: &Value) -> Option<String> {
    match value {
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
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

pub fn map_result_message(res: &ClaudeResultMessage) -> (Vec<WireEventBody>, MappedTurnResult) {
    let usage = extract_usage(res);
    let mut events = Vec::new();
    if let Some(u) = &usage {
        events.push(WireEventBody::UsageUpdated { usage: u.clone() });
    }

    let is_err = res.is_error || res.subtype.starts_with("error_");
    let stop_reason = map_stop_reason(res, is_err);
    let error = if is_err {
        Some(extract_result_error(res))
    } else {
        None
    };

    (
        events,
        MappedTurnResult {
            stop_reason,
            usage,
            error,
        },
    )
}

fn extract_usage(res: &ClaudeResultMessage) -> Option<WireUsage> {
    let usage_obj = res.usage.as_ref().and_then(Value::as_object);
    let input = usage_obj
        .and_then(|u| u.get("input_tokens"))
        .and_then(Value::as_u64);
    let output = usage_obj
        .and_then(|u| u.get("output_tokens"))
        .and_then(Value::as_u64);
    let cache_read = usage_obj
        .and_then(|u| u.get("cache_read_input_tokens"))
        .and_then(Value::as_u64);
    let cache_creation = usage_obj
        .and_then(|u| u.get("cache_creation_input_tokens"))
        .and_then(Value::as_u64);

    let total_tokens = match (input, output) {
        (Some(i), Some(o)) => Some(i + o + cache_read.unwrap_or(0) + cache_creation.unwrap_or(0)),
        _ => None,
    };
    let context_used = input.map(|i| i + cache_read.unwrap_or(0) + cache_creation.unwrap_or(0));
    let context_size = res
        .model_usage
        .values()
        .filter_map(|m| m.context_window)
        .max();

    let wire = WireUsage {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cache_read,
        total_tokens,
        context_used,
        context_size,
        cost_usd: res.total_cost_usd,
    };
    (!wire.is_empty()).then_some(wire)
}

fn map_stop_reason(res: &ClaudeResultMessage, is_err: bool) -> String {
    if matches!(
        res.stop_reason.as_deref(),
        Some("interrupted" | "cancelled")
    ) {
        return "cancelled".into();
    }
    if is_err {
        return match res.subtype.as_str() {
            "error_max_turns" => "max_turns".into(),
            "error_max_budget_usd" => "max_budget".into(),
            _ => "error".into(),
        };
    }
    match res.stop_reason.as_deref() {
        Some("max_tokens") => "max_tokens".into(),
        Some("tool_use") => "tool_use".into(),
        Some(other) if !other.is_empty() => other.to_string(),
        _ => "end_turn".into(),
    }
}

fn extract_result_error(res: &ClaudeResultMessage) -> String {
    if !res.errors.is_empty() {
        return res.errors.join("; ");
    }
    if let Some(text) = res.result.as_deref().filter(|s| !s.is_empty()) {
        return text.to_string();
    }
    if !res.subtype.is_empty() {
        return res.subtype.clone();
    }
    "claude turn failed".into()
}

fn classify_tool_kind(tool_name: &str) -> String {
    match tool_name {
        "Bash" | "PowerShell" => "execute".into(),
        "Read" | "Glob" | "Grep" => "read".into(),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => "edit".into(),
        "WebFetch" | "WebSearch" => "search".into(),
        "TodoWrite" => "plan".into(),
        _ => "tool".into(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::claude_wire::ClaudeModelUsage;
    use serde_json::json;

    #[test]
    fn translates_text_image_and_resource_blocks_to_anthropic_format() {
        let blocks = vec![
            WireContentBlock::Text {
                text: "describe image".into(),
            },
            WireContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: "AAAA".into(),
                filename: Some("a.png".into()),
            },
            WireContentBlock::Resource {
                uri: "file:///a.rs".into(),
                mime_type: Some("text/plain".into()),
                text: Some("fn main() {}".into()),
            },
        ];
        let mapped = map_content_blocks(&blocks);
        assert_eq!(mapped.len(), 3);
        assert_eq!(
            mapped[0],
            AnthropicUserBlock::Text {
                text: "describe image".into()
            }
        );
        assert_eq!(
            mapped[1],
            AnthropicUserBlock::Image {
                source: AnthropicImageSource {
                    source_type: "base64",
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                }
            }
        );
        match &mapped[2] {
            AnthropicUserBlock::Text { text } => {
                assert!(text.contains("file:///a.rs") && text.contains("fn main() {}"));
            }
            other => panic!("expected resource mapped to text, got {other:?}"),
        }
    }

    #[test]
    fn maps_stream_deltas_without_duplicating_assistant_and_extracts_todowrite_plan() {
        let mut st = TurnStreamState::default();
        let e1 = map_stream_event(
            &mut st,
            &json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}),
        );
        let e2 = map_stream_event(
            &mut st,
            &json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hi"}}),
        );
        let e3 = map_stream_event(
            &mut st,
            &json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tu-1","name":"TodoWrite","input":{}}}),
        );
        assert_eq!(e1, vec![WireEventBody::ThoughtDelta { text: "hmm".into() }]);
        assert_eq!(e2, vec![WireEventBody::MessageDelta { text: "hi".into() }]);
        assert!(matches!(
            e3.as_slice(),
            [WireEventBody::ToolStarted { id, title, .. }] if id == "tu-1" && title == "TodoWrite"
        ));

        let asst_events = map_assistant_message(
            &mut st,
            &json!({
                "role": "assistant",
                "content": [
                    {"type":"thinking","thinking":"hmm"},
                    {"type":"text","text":"hi"},
                    {"type":"tool_use","id":"tu-1","name":"TodoWrite","input":{"todos":[{"content":"Step 1","status":"completed","priority":"high"}]}}
                ]
            }),
            None,
        );
        assert_eq!(
            asst_events.len(),
            1,
            "must only emit PlanUpdated, no duplicates: {asst_events:?}"
        );
        assert!(matches!(
            &asst_events[0],
            WireEventBody::PlanUpdated { entries } if entries.len() == 1 && entries[0].content == "Step 1"
        ));
    }

    #[test]
    fn maps_result_usage_and_stop_reasons() {
        let res = ClaudeResultMessage {
            subtype: "success".into(),
            is_error: false,
            result: Some("ok".into()),
            stop_reason: Some("end_turn".into()),
            total_cost_usd: Some(0.05),
            usage: Some(json!({
                "input_tokens": 100,
                "output_tokens": 50,
                "cache_read_input_tokens": 20,
                "cache_creation_input_tokens": 10
            })),
            model_usage: BTreeMap::from([(
                "claude-sonnet-4-6".into(),
                ClaudeModelUsage {
                    context_window: Some(200_000),
                    ..Default::default()
                },
            )]),
            errors: vec![],
            session_id: Some("s1".into()),
        };
        let (events, mapped) = map_result_message(&res);
        assert_eq!(mapped.stop_reason, "end_turn");
        assert_eq!(mapped.error, None);
        let usage = mapped.usage.expect("usage present");
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(50));
        assert_eq!(usage.cached_input_tokens, Some(20));
        assert_eq!(usage.total_tokens, Some(180));
        assert_eq!(usage.context_used, Some(130));
        assert_eq!(usage.context_size, Some(200_000));
        assert_eq!(usage.cost_usd, Some(0.05));
        assert!(matches!(
            events.as_slice(),
            [WireEventBody::UsageUpdated { .. }]
        ));
    }
}
