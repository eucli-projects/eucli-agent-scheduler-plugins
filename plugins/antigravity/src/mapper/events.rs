use serde_json::Value;

use crate::mapper::{parse_acp_options, str_at};
use crate::protocol::{WireEventBody, WireOptionDescriptor, WirePlanEntry, WireUsage};

/// Maximum captured tool output bytes before UTF-8 safe truncation.
pub const OUTPUT_LIMIT: usize = 16 * 1024;

pub fn map_session_update(update: &Value) -> Vec<WireEventBody> {
    let kind = str_at(update, "sessionUpdate").unwrap_or_default();
    let mut events = match kind {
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
        "available_commands_update" => map_available_commands_update(update),
        "usage_update" => map_usage_update(update),
        "notice" => map_notice_update(update),
        _ => Vec::new(),
    };

    if kind != "usage_update"
        && let Some(meta_usage) = extract_meta_turn_usage(update)
    {
        events.push(WireEventBody::UsageUpdated { usage: meta_usage });
    }
    events
}

pub fn map_turn_usage(result: &Value) -> Option<WireUsage> {
    let from_meta = extract_meta_turn_usage(result);
    let from_std = extract_standard_usage(result.get("usage"));
    match (from_meta, from_std) {
        (Some(meta), Some(std_usage)) => Some(merge_usage(meta, std_usage)),
        (Some(meta), None) => Some(meta),
        (None, Some(std_usage)) => Some(std_usage),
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
        Some("failed") => events.push(WireEventBody::ToolCompleted {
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
    let options: Vec<WireOptionDescriptor> = parse_acp_options(update)
        .into_iter()
        .map(|opt| opt.to_wire())
        .collect();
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
            message: format!("mode updated to {mode_id}"),
        }],
        _ => Vec::new(),
    }
}

fn map_available_commands_update(update: &Value) -> Vec<WireEventBody> {
    let names: Vec<&str> = update
        .get("availableCommands")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|cmd| str_at(cmd, "name"))
        .collect();
    vec![WireEventBody::Notice {
        level: "info".into(),
        message: if names.is_empty() {
            "available commands updated".into()
        } else {
            format!("available commands: {}", names.join(", "))
        },
    }]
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
    let merged = match extract_meta_turn_usage(update) {
        Some(meta) => merge_usage(meta, base),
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

fn extract_meta_turn_usage(value: &Value) -> Option<WireUsage> {
    let turn_usage = value.get("_meta")?.get("antigravity")?.get("turnUsage")?;
    extract_standard_usage(Some(turn_usage))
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
    let texts: Vec<&str> = update
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| str_at(item, "type") == Some("content"))
        .filter_map(|item| {
            item.get("content")
                .filter(|block| str_at(block, "type") == Some("text"))
                .and_then(|block| str_at(block, "text"))
        })
        .collect();
    let output = if texts.is_empty() {
        match update.get("rawOutput") {
            None | Some(Value::Null) => return None,
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
        }
    } else {
        texts.join("\n")
    };
    (!output.trim().is_empty()).then_some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_usage_update_and_current_mode_update() {
        let update = json!({
            "sessionUpdate": "usage_update",
            "used": 100,
            "size": 8000,
            "cost": { "amount": 0.01, "currency": "USD" },
            "_meta": {
                "antigravity": {
                    "turnUsage": { "inputTokens": 50, "outputTokens": 25, "totalTokens": 75 }
                }
            }
        });
        assert_eq!(
            map_session_update(&update),
            vec![WireEventBody::UsageUpdated {
                usage: WireUsage {
                    input_tokens: Some(50),
                    output_tokens: Some(25),
                    total_tokens: Some(75),
                    context_used: Some(100),
                    context_size: Some(8000),
                    cost_usd: Some(0.01),
                    ..WireUsage::default()
                }
            }]
        );

        let mode_events = map_session_update(&json!({
            "sessionUpdate": "current_mode_update",
            "currentModeId": "auto"
        }));
        assert_eq!(
            mode_events,
            vec![WireEventBody::Notice {
                level: "info".into(),
                message: "mode updated to auto".into(),
            }]
        );
    }
}
