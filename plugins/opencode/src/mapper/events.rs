use serde_json::Value;

use crate::mapper::{deduplicate_wire_options, parse_acp_options, str_at};
use crate::protocol::{WireEventBody, WireOptionDescriptor, WirePlanEntry, WireUsage};

/// Maximum captured tool output bytes before UTF-8 safe truncation.
pub const OUTPUT_LIMIT: usize = 16 * 1024;

pub fn map_session_update(update: &Value) -> Vec<WireEventBody> {
    let kind = str_at(update, "sessionUpdate").unwrap_or_default();
    match kind {
        "agent_message_chunk" => content_text(update)
            .map(|text| WireEventBody::MessageDelta { text })
            .into_iter()
            .collect(),
        "agent_thought_chunk" => content_text(update)
            .map(|text| WireEventBody::ThoughtDelta { text })
            .into_iter()
            .collect(),
        "tool_call" => vec![WireEventBody::ToolStarted {
            id: str_at(update, "toolCallId").unwrap_or_default().to_string(),
            title: str_at(update, "title").unwrap_or("tool").to_string(),
            kind: str_at(update, "kind").map(str::to_string),
            input: tool_input(update),
        }],
        "tool_call_update" => map_tool_call_update(update),
        "plan" | "plan_update" => map_plan_update(update),
        "config_option_update" => map_config_option_update(update),
        "current_mode_update" => map_current_mode_update(update),
        // Silently ignore slash-command list broadcasts so chat UI is never spammed with notices.
        "available_commands_update" => Vec::new(),
        "usage_update" => map_usage_update(update),
        "notice" => map_notice_update(update),
        _ => Vec::new(),
    }
}

pub fn map_turn_usage(result: &Value) -> Option<WireUsage> {
    let primary = extract_standard_usage(result.get("usage"));
    let meta = extract_standard_usage(result.get("_meta").and_then(|m| m.get("usage")));
    match (primary, meta) {
        (Some(a), Some(b)) => Some(merge_usage(a, b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub fn map_stop_reason(result: &Value) -> String {
    match str_at(result, "stopReason") {
        Some(other) if !other.trim().is_empty() => other.trim().to_string(),
        _ => "end_turn".to_string(),
    }
}

pub fn cap_output(text: &str, dropped: usize) -> String {
    let mut end = text.len().min(OUTPUT_LIMIT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let more = text.len() - end + dropped;
    if more == 0 {
        text.to_string()
    } else {
        format!("{}… [{more} more bytes]", &text[..end])
    }
}

pub fn extract_terminal_output_delta(update: &Value) -> Option<(String, Option<String>, String)> {
    let delta = update.get("_meta")?.get("terminal_output_delta")?;
    let data = str_at(delta, "data")?;
    if data.is_empty() {
        return None;
    }
    let id = str_at(update, "toolCallId").unwrap_or_default().to_string();
    let stream = str_at(delta, "stream").map(str::to_string);
    Some((id, stream, data.to_string()))
}

fn content_text(update: &Value) -> Option<String> {
    update
        .get("content")
        .filter(|c| str_at(c, "type") == Some("text"))
        .and_then(|c| str_at(c, "text"))
        .map(str::to_string)
}

fn map_tool_call_update(update: &Value) -> Vec<WireEventBody> {
    let id = str_at(update, "toolCallId").unwrap_or_default().to_string();
    let mut events = Vec::new();

    if let Some((delta_id, stream, delta)) = extract_terminal_output_delta(update) {
        events.push(WireEventBody::ToolOutput {
            id: delta_id,
            stream,
            delta,
        });
    }

    match str_at(update, "status") {
        Some("completed") => events.push(WireEventBody::ToolCompleted {
            id,
            status: "completed".into(),
            output: tool_output(update).map(|text| cap_output(&text, 0)),
            error: None,
        }),
        Some("failed" | "error") => events.push(WireEventBody::ToolCompleted {
            id,
            status: "failed".into(),
            output: None,
            error: tool_output(update).map(|text| cap_output(&text, 0)),
        }),
        _ => {
            if events.is_empty()
                && let Some(delta) = tool_output(update)
            {
                events.push(WireEventBody::ToolOutput {
                    id,
                    stream: None,
                    delta: cap_output(&delta, 0),
                });
            }
        }
    }
    events
}

fn map_plan_update(update: &Value) -> Vec<WireEventBody> {
    let entries = update
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(WirePlanEntry {
                content: str_at(entry, "content")?.to_string(),
                status: str_at(entry, "status").unwrap_or("pending").to_string(),
                priority: str_at(entry, "priority").map(str::to_string),
            })
        })
        .collect();
    vec![WireEventBody::PlanUpdated { entries }]
}

fn map_config_option_update(update: &Value) -> Vec<WireEventBody> {
    let wire_opts: Vec<WireOptionDescriptor> = parse_acp_options(update)
        .into_iter()
        .map(|opt| opt.to_wire())
        .collect();
    let options = deduplicate_wire_options(wire_opts);
    if options.is_empty() {
        Vec::new()
    } else {
        vec![WireEventBody::OptionsUpdated { options }]
    }
}

fn map_current_mode_update(update: &Value) -> Vec<WireEventBody> {
    match str_at(update, "currentModeId") {
        Some(mode_id) if !mode_id.trim().is_empty() => vec![WireEventBody::Notice {
            level: "info".into(),
            message: format!("mode updated to {}", mode_id.trim()),
        }],
        _ => Vec::new(),
    }
}

fn map_usage_update(update: &Value) -> Vec<WireEventBody> {
    let cost = update
        .get("cost")
        .filter(|cost| str_at(cost, "currency").is_none_or(|c| c == "USD"));
    let base = WireUsage {
        context_used: update.get("used").and_then(Value::as_u64),
        context_size: update.get("size").and_then(Value::as_u64),
        cost_usd: cost.and_then(|c| c.get("amount")).and_then(Value::as_f64),
        ..WireUsage::default()
    };
    let nested = extract_standard_usage(update.get("usage"))
        .or_else(|| extract_standard_usage(Some(update)));
    let merged = match nested {
        Some(extra) => merge_usage(extra, base),
        None => base,
    };
    if merged.is_empty() {
        Vec::new()
    } else {
        vec![WireEventBody::UsageUpdated { usage: merged }]
    }
}

fn map_notice_update(update: &Value) -> Vec<WireEventBody> {
    let message = str_at(update, "message")
        .or_else(|| str_at(update, "text"))
        .unwrap_or_default()
        .to_string();
    if message.is_empty() {
        Vec::new()
    } else {
        vec![WireEventBody::Notice {
            level: str_at(update, "level").unwrap_or("info").to_string(),
            message,
        }]
    }
}

fn extract_standard_usage(value: Option<&Value>) -> Option<WireUsage> {
    let obj = value?.as_object()?;
    let u64_at = |key: &str| obj.get(key).and_then(Value::as_u64);
    let usage = WireUsage {
        input_tokens: u64_at("inputTokens"),
        output_tokens: u64_at("outputTokens"),
        cached_input_tokens: u64_at("cachedInputTokens").or_else(|| u64_at("cachedReadTokens")),
        total_tokens: u64_at("totalTokens"),
        context_used: u64_at("contextUsed").or_else(|| u64_at("used")),
        context_size: u64_at("contextSize").or_else(|| u64_at("size")),
        cost_usd: obj.get("costUsd").and_then(Value::as_f64),
    };
    (!usage.is_empty()).then_some(usage)
}

fn merge_usage(primary: WireUsage, fallback: WireUsage) -> WireUsage {
    WireUsage {
        input_tokens: primary.input_tokens.or(fallback.input_tokens),
        output_tokens: primary.output_tokens.or(fallback.output_tokens),
        cached_input_tokens: primary.cached_input_tokens.or(fallback.cached_input_tokens),
        total_tokens: primary.total_tokens.or(fallback.total_tokens),
        context_used: primary.context_used.or(fallback.context_used),
        context_size: primary.context_size.or(fallback.context_size),
        cost_usd: primary.cost_usd.or(fallback.cost_usd),
    }
}

fn tool_input(update: &Value) -> Option<Value> {
    update
        .get("rawInput")
        .filter(|input| !input.is_null() && input.as_object().is_none_or(|map| !map.is_empty()))
        .cloned()
}

fn tool_output(update: &Value) -> Option<String> {
    let blocks: Vec<String> = update
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(extract_tool_content_item)
        .collect();

    let output = if blocks.is_empty() {
        match update.get("rawOutput") {
            None | Some(Value::Null) => return None,
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
        }
    } else {
        blocks.join("\n")
    };
    (!output.trim().is_empty()).then_some(output)
}

fn extract_tool_content_item(item: &Value) -> Option<String> {
    match str_at(item, "type") {
        Some("content") => item
            .get("content")
            .filter(|block| str_at(block, "type") == Some("text"))
            .and_then(|block| str_at(block, "text"))
            .map(str::to_string),
        Some("text") => str_at(item, "text").map(str::to_string),
        Some("diff") => format_diff_content(item),
        _ => None,
    }
}

fn format_diff_content(item: &Value) -> Option<String> {
    let path = str_at(item, "path").unwrap_or("file");
    let old_text = str_at(item, "oldText").unwrap_or_default();
    let new_text = str_at(item, "newText").unwrap_or_default();
    if old_text.is_empty() && new_text.is_empty() {
        return Some(format!("diff {path}"));
    }
    Some(format!(
        "diff {path}\n--- old\n{old_text}\n+++ new\n{new_text}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn suppresses_available_commands_update_without_chat_spam() {
        let with_cmds = json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [{ "name": "init" }, { "name": "review" }]
        });
        assert!(map_session_update(&with_cmds).is_empty());

        let empty_cmds = json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": []
        });
        assert!(map_session_update(&empty_cmds).is_empty());
    }

    #[test]
    fn extracts_tool_content_diff_raw_output_and_usage() {
        let diff_update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-diff",
            "status": "completed",
            "content": [
                { "type": "diff", "path": "src/lib.rs", "oldText": "a", "newText": "b" }
            ]
        });
        let events = map_session_update(&diff_update);
        assert_eq!(events.len(), 1);
        match &events[0] {
            WireEventBody::ToolCompleted {
                id, status, output, ..
            } => {
                assert_eq!(id, "tc-diff");
                assert_eq!(status, "completed");
                let text = output.as_deref().unwrap();
                assert!(text.contains("src/lib.rs") && text.contains("+++ new\nb"));
            }
            other => panic!("expected ToolCompleted, got {other:?}"),
        }

        let failed_raw = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-err",
            "status": "failed",
            "rawOutput": { "exitCode": 1, "stderr": "boom" }
        });
        let err_events = map_session_update(&failed_raw);
        assert!(matches!(
            &err_events[0],
            WireEventBody::ToolCompleted { status, error: Some(err), .. }
            if status == "failed" && err.contains("boom")
        ));

        let usage = json!({
            "sessionUpdate": "usage_update",
            "used": 200,
            "size": 16000,
            "cost": { "amount": 0.02, "currency": "USD" }
        });
        assert_eq!(
            map_session_update(&usage),
            vec![WireEventBody::UsageUpdated {
                usage: WireUsage {
                    context_used: Some(200),
                    context_size: Some(16000),
                    cost_usd: Some(0.02),
                    ..WireUsage::default()
                }
            }]
        );
    }
}
