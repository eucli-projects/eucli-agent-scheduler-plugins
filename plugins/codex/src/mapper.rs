use std::collections::HashSet;

use serde_json::{Value, json};

use crate::protocol::{WireEventBody, WirePlanEntry, WireUsage};

#[derive(Debug, Clone, PartialEq)]
pub struct TurnCompletedOutcome {
    pub codex_turn_id: String,
    pub stop_reason: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MappedNotification {
    Event(WireEventBody),
    Usage(WireUsage),
    TurnStarted { codex_turn_id: String },
    TurnCompleted(TurnCompletedOutcome),
    Ignore,
}

pub fn map_notification(
    method: &str,
    params: &Value,
    streamed_agent_items: &mut HashSet<String>,
) -> MappedNotification {
    match method {
        "turn/started" => map_turn_started(params),
        "turn/completed" => map_turn_completed(params),
        "item/agentMessage/delta" => map_agent_message_delta(params, streamed_agent_items),
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" | "item/plan/delta" => {
            map_thought_delta(params)
        }
        "item/started" => map_item_started(params),
        "item/commandExecution/outputDelta" => map_tool_output(params, "stdout", "delta"),
        "item/fileChange/outputDelta" => map_tool_output(params, "diff", "delta"),
        "item/mcpToolCall/progress" => map_tool_output(params, "progress", "message"),
        "item/completed" => map_item_completed(params, streamed_agent_items),
        "turn/plan/updated" => map_plan_updated(params),
        "thread/tokenUsage/updated" => map_token_usage(params),
        "error" => map_error_notification(params),
        "configWarning" => map_config_warning(params),
        "warning" => map_warning(params),
        _ => MappedNotification::Ignore,
    }
}

fn map_turn_started(params: &Value) -> MappedNotification {
    match non_empty_str(params.pointer("/turn/id")) {
        Some(id) => MappedNotification::TurnStarted {
            codex_turn_id: id.to_string(),
        },
        None => MappedNotification::Ignore,
    }
}

fn map_turn_completed(params: &Value) -> MappedNotification {
    let turn = params.get("turn").unwrap_or(&Value::Null);
    let codex_turn_id = non_empty_str(turn.get("id")).unwrap_or("").to_string();
    let status = non_empty_str(turn.get("status")).unwrap_or("completed");
    let (stop_reason, error) = match status {
        "interrupted" => ("cancelled".to_string(), None),
        "failed" => (
            "error".to_string(),
            Some(extract_turn_error(turn.get("error"))),
        ),
        _ => ("end_turn".to_string(), None),
    };
    MappedNotification::TurnCompleted(TurnCompletedOutcome {
        codex_turn_id,
        stop_reason,
        error,
    })
}

fn extract_turn_error(err: Option<&Value>) -> String {
    let Some(obj) = err.and_then(Value::as_object) else {
        return "Codex turn failed".to_string();
    };
    let msg = obj
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Codex turn failed");
    match obj
        .get("additionalDetails")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(details) => format!("{msg} ({details})"),
        None => msg.to_string(),
    }
}

fn map_agent_message_delta(
    params: &Value,
    streamed_agent_items: &mut HashSet<String>,
) -> MappedNotification {
    if let Some(id) = non_empty_str(params.get("itemId")) {
        streamed_agent_items.insert(id.to_string());
    }
    match params.get("delta").and_then(Value::as_str) {
        Some(text) if !text.is_empty() => MappedNotification::Event(WireEventBody::MessageDelta {
            text: text.to_string(),
        }),
        _ => MappedNotification::Ignore,
    }
}

fn map_thought_delta(params: &Value) -> MappedNotification {
    match params.get("delta").and_then(Value::as_str) {
        Some(text) if !text.is_empty() => MappedNotification::Event(WireEventBody::ThoughtDelta {
            text: text.to_string(),
        }),
        _ => MappedNotification::Ignore,
    }
}

fn map_tool_output(params: &Value, stream: &str, text_field: &str) -> MappedNotification {
    let Some(id) = non_empty_str(params.get("itemId")) else {
        return MappedNotification::Ignore;
    };
    let Some(delta) = params.get(text_field).and_then(Value::as_str) else {
        return MappedNotification::Ignore;
    };
    if delta.is_empty() {
        return MappedNotification::Ignore;
    }
    MappedNotification::Event(WireEventBody::ToolOutput {
        id: id.to_string(),
        stream: Some(stream.to_string()),
        delta: delta.to_string(),
    })
}

fn map_item_started(params: &Value) -> MappedNotification {
    let Some(item) = params.get("item").and_then(Value::as_object) else {
        return MappedNotification::Ignore;
    };
    let Some(item_type) = item.get("type").and_then(Value::as_str) else {
        return MappedNotification::Ignore;
    };
    let Some(id) = non_empty_str(item.get("id")).map(str::to_string) else {
        return MappedNotification::Ignore;
    };

    let started = match item_type {
        "commandExecution" => Some(WireEventBody::ToolStarted {
            id,
            title: non_empty_str(item.get("command"))
                .unwrap_or("Command Execution")
                .to_string(),
            kind: Some("execute".to_string()),
            input: Some(json!({
                "command": item.get("command").cloned().unwrap_or(Value::Null),
                "cwd": item.get("cwd").cloned().unwrap_or(Value::Null),
                "commandActions": item.get("commandActions").cloned().unwrap_or(json!([])),
            })),
        }),
        "fileChange" => Some(WireEventBody::ToolStarted {
            id,
            title: summarize_file_changes(item.get("changes")),
            kind: Some("edit".to_string()),
            input: Some(json!({ "changes": item.get("changes").cloned().unwrap_or(json!([])) })),
        }),
        "mcpToolCall" => {
            let server = non_empty_str(item.get("server")).unwrap_or("mcp");
            let tool = non_empty_str(item.get("tool")).unwrap_or("tool");
            Some(WireEventBody::ToolStarted {
                id,
                title: format!("{server}/{tool}"),
                kind: Some("mcp".to_string()),
                input: item.get("arguments").cloned(),
            })
        }
        "dynamicToolCall" => Some(WireEventBody::ToolStarted {
            id,
            title: non_empty_str(item.get("tool"))
                .unwrap_or("Dynamic Tool")
                .to_string(),
            kind: Some("tool".to_string()),
            input: item.get("arguments").cloned(),
        }),
        "webSearch" => {
            let query = non_empty_str(item.get("query")).unwrap_or("");
            Some(WireEventBody::ToolStarted {
                id,
                title: format!("Web Search: {query}"),
                kind: Some("search".to_string()),
                input: Some(json!({
                    "query": query,
                    "action": item.get("action").cloned().unwrap_or(Value::Null),
                })),
            })
        }
        "collabAgentToolCall" => Some(WireEventBody::ToolStarted {
            id,
            title: non_empty_str(item.get("tool"))
                .unwrap_or("Sub-Agent")
                .to_string(),
            kind: Some("agent".to_string()),
            input: Some(json!({
                "prompt": item.get("prompt").cloned().unwrap_or(Value::Null),
                "model": item.get("model").cloned().unwrap_or(Value::Null),
            })),
        }),
        "imageView" => {
            let path = non_empty_str(item.get("path")).unwrap_or("");
            Some(WireEventBody::ToolStarted {
                id,
                title: format!("View Image: {path}"),
                kind: Some("read".to_string()),
                input: Some(json!({ "path": path })),
            })
        }
        _ => None,
    };

    started.map_or(MappedNotification::Ignore, MappedNotification::Event)
}

fn map_item_completed(
    params: &Value,
    streamed_agent_items: &HashSet<String>,
) -> MappedNotification {
    let Some(item) = params.get("item").and_then(Value::as_object) else {
        return MappedNotification::Ignore;
    };
    let Some(item_type) = item.get("type").and_then(Value::as_str) else {
        return MappedNotification::Ignore;
    };
    let Some(id) = non_empty_str(item.get("id")).map(str::to_string) else {
        return MappedNotification::Ignore;
    };

    if item_type == "agentMessage" {
        if !streamed_agent_items.contains(&id)
            && let Some(text) = non_empty_str(item.get("text"))
        {
            return MappedNotification::Event(WireEventBody::MessageDelta {
                text: text.to_string(),
            });
        }
        return MappedNotification::Ignore;
    }

    let status = normalize_tool_status(non_empty_str(item.get("status")).unwrap_or("completed"));
    let completed = match item_type {
        "commandExecution" => {
            let exit_code = item.get("exitCode").and_then(Value::as_i64);
            let error = if status == "failed" || exit_code.is_some_and(|c| c != 0) {
                exit_code.map(|c| format!("command exited with status {c}"))
            } else {
                None
            };
            Some(WireEventBody::ToolCompleted {
                id,
                status,
                output: non_empty_str(item.get("aggregatedOutput")).map(str::to_string),
                error,
            })
        }
        "fileChange" => Some(WireEventBody::ToolCompleted {
            id,
            status,
            output: Some(summarize_file_changes(item.get("changes"))),
            error: None,
        }),
        "mcpToolCall" => Some(WireEventBody::ToolCompleted {
            id,
            status,
            output: item
                .get("result")
                .filter(|v| !v.is_null())
                .map(Value::to_string),
            error: non_empty_str(item.get("error").and_then(|e| e.get("message")))
                .map(str::to_string),
        }),
        "dynamicToolCall" => Some(WireEventBody::ToolCompleted {
            id,
            status,
            output: item
                .get("contentItems")
                .filter(|v| !v.is_null())
                .map(Value::to_string),
            error: None,
        }),
        "webSearch" => Some(WireEventBody::ToolCompleted {
            id,
            status: "completed".to_string(),
            output: item
                .get("results")
                .filter(|v| !v.is_null())
                .map(Value::to_string),
            error: None,
        }),
        "collabAgentToolCall" | "imageView" => Some(WireEventBody::ToolCompleted {
            id,
            status,
            output: non_empty_str(item.get("path")).map(str::to_string),
            error: None,
        }),
        _ => None,
    };

    completed.map_or(MappedNotification::Ignore, MappedNotification::Event)
}

fn summarize_file_changes(changes: Option<&Value>) -> String {
    let paths: Vec<&str> = changes
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| non_empty_str(c.get("path")))
        .collect();
    if paths.is_empty() {
        "File Change".to_string()
    } else {
        format!("File Change: {}", paths.join(", "))
    }
}

fn normalize_tool_status(raw: &str) -> String {
    match raw {
        "completed" => "completed".to_string(),
        "failed" => "failed".to_string(),
        "declined" => "declined".to_string(),
        "interrupted" => "cancelled".to_string(),
        "inProgress" => "in_progress".to_string(),
        other => other.to_string(),
    }
}

fn map_plan_updated(params: &Value) -> MappedNotification {
    let Some(steps) = params.get("plan").and_then(Value::as_array) else {
        return MappedNotification::Ignore;
    };
    let entries = steps
        .iter()
        .filter_map(|s| {
            let content = non_empty_str(s.get("step"))?.to_string();
            let status = match non_empty_str(s.get("status")).unwrap_or("pending") {
                "inProgress" => "in_progress",
                "completed" => "completed",
                _ => "pending",
            }
            .to_string();
            Some(WirePlanEntry {
                content,
                status,
                priority: None,
            })
        })
        .collect();
    MappedNotification::Event(WireEventBody::PlanUpdated { entries })
}

fn map_token_usage(params: &Value) -> MappedNotification {
    let Some(tu) = params.get("tokenUsage").and_then(Value::as_object) else {
        return MappedNotification::Ignore;
    };
    let total = tu.get("total");
    let last = tu.get("last");
    let usage = WireUsage {
        input_tokens: opt_u64(total.and_then(|t| t.get("inputTokens"))),
        output_tokens: opt_u64(total.and_then(|t| t.get("outputTokens"))),
        cached_input_tokens: opt_u64(total.and_then(|t| t.get("cachedInputTokens"))),
        total_tokens: opt_u64(total.and_then(|t| t.get("totalTokens"))),
        context_used: opt_u64(last.and_then(|l| l.get("totalTokens"))),
        context_size: opt_u64(tu.get("modelContextWindow")),
        cost_usd: None,
    };
    MappedNotification::Usage(usage)
}

fn map_error_notification(params: &Value) -> MappedNotification {
    let message = extract_turn_error(params.get("error"));
    let code = params
        .pointer("/error/codexErrorInfo")
        .filter(|v| !v.is_null())
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        });
    MappedNotification::Event(WireEventBody::Error { code, message })
}

fn map_config_warning(params: &Value) -> MappedNotification {
    let Some(summary) = non_empty_str(params.get("summary")) else {
        return MappedNotification::Ignore;
    };
    let message = match non_empty_str(params.get("details")) {
        Some(details) => format!("{summary}: {details}"),
        None => summary.to_string(),
    };
    MappedNotification::Event(WireEventBody::Notice {
        level: "warning".to_string(),
        message,
    })
}

fn map_warning(params: &Value) -> MappedNotification {
    let Some(message) = non_empty_str(params.get("message")) else {
        return MappedNotification::Ignore;
    };
    MappedNotification::Event(WireEventBody::Notice {
        level: "warning".to_string(),
        message: message.to_string(),
    })
}

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn opt_u64(val: Option<&Value>) -> Option<u64> {
    val.and_then(Value::as_i64)
        .and_then(|n| u64::try_from(n).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_streaming_notifications_tools_plan_usage_and_completion() {
        let mut streamed = HashSet::new();

        assert_eq!(
            map_notification(
                "item/agentMessage/delta",
                &json!({"itemId": "m1", "delta": "Hello"}),
                &mut streamed
            ),
            MappedNotification::Event(WireEventBody::MessageDelta {
                text: "Hello".into()
            })
        );
        assert_eq!(
            map_notification(
                "item/reasoning/summaryTextDelta",
                &json!({"itemId": "r1", "delta": "Thinking..."}),
                &mut streamed
            ),
            MappedNotification::Event(WireEventBody::ThoughtDelta {
                text: "Thinking...".into()
            })
        );
        assert_eq!(
            map_notification(
                "item/started",
                &json!({"item": {"type": "commandExecution", "id": "c1", "command": "cargo test", "cwd": "/repo", "status": "inProgress", "commandActions": []}}),
                &mut streamed
            ),
            MappedNotification::Event(WireEventBody::ToolStarted {
                id: "c1".into(),
                title: "cargo test".into(),
                kind: Some("execute".into()),
                input: Some(json!({"command": "cargo test", "cwd": "/repo", "commandActions": []})),
            })
        );
        assert_eq!(
            map_notification(
                "item/commandExecution/outputDelta",
                &json!({"itemId": "c1", "delta": "running 2 tests\n"}),
                &mut streamed
            ),
            MappedNotification::Event(WireEventBody::ToolOutput {
                id: "c1".into(),
                stream: Some("stdout".into()),
                delta: "running 2 tests\n".into(),
            })
        );
        assert_eq!(
            map_notification(
                "item/completed",
                &json!({"item": {"type": "commandExecution", "id": "c1", "command": "cargo test", "cwd": "/repo", "status": "completed", "aggregatedOutput": "ok", "exitCode": 0, "commandActions": []}}),
                &mut streamed
            ),
            MappedNotification::Event(WireEventBody::ToolCompleted {
                id: "c1".into(),
                status: "completed".into(),
                output: Some("ok".into()),
                error: None,
            })
        );
        assert_eq!(
            map_notification(
                "turn/plan/updated",
                &json!({"plan": [{"step": "Run tests", "status": "inProgress"}, {"step": "Ship", "status": "pending"}]}),
                &mut streamed
            ),
            MappedNotification::Event(WireEventBody::PlanUpdated {
                entries: vec![
                    WirePlanEntry {
                        content: "Run tests".into(),
                        status: "in_progress".into(),
                        priority: None,
                    },
                    WirePlanEntry {
                        content: "Ship".into(),
                        status: "pending".into(),
                        priority: None,
                    },
                ],
            })
        );
        assert_eq!(
            map_notification(
                "thread/tokenUsage/updated",
                &json!({
                    "tokenUsage": {
                        "total": {"inputTokens": 120, "cachedInputTokens": 20, "outputTokens": 45, "reasoningOutputTokens": 10, "totalTokens": 165},
                        "last": {"inputTokens": 100, "cachedInputTokens": 20, "outputTokens": 45, "reasoningOutputTokens": 10, "totalTokens": 145},
                        "modelContextWindow": 200000
                    }
                }),
                &mut streamed
            ),
            MappedNotification::Usage(WireUsage {
                input_tokens: Some(120),
                output_tokens: Some(45),
                cached_input_tokens: Some(20),
                total_tokens: Some(165),
                context_used: Some(145),
                context_size: Some(200000),
                cost_usd: None,
            })
        );
        assert_eq!(
            map_notification(
                "turn/completed",
                &json!({"turn": {"id": "turn-1", "status": "interrupted", "items": []}}),
                &mut streamed
            ),
            MappedNotification::TurnCompleted(TurnCompletedOutcome {
                codex_turn_id: "turn-1".into(),
                stop_reason: "cancelled".into(),
                error: None,
            })
        );
    }

    #[test]
    fn emits_unstreamed_agent_message_once_and_skips_already_streamed() {
        let mut streamed = HashSet::new();
        let _ = map_notification(
            "item/agentMessage/delta",
            &json!({"itemId": "m-streamed", "delta": "part"}),
            &mut streamed,
        );
        assert_eq!(
            map_notification(
                "item/completed",
                &json!({"item": {"type": "agentMessage", "id": "m-streamed", "text": "part"}}),
                &mut streamed
            ),
            MappedNotification::Ignore
        );
        assert_eq!(
            map_notification(
                "item/completed",
                &json!({"item": {"type": "agentMessage", "id": "m-direct", "text": "full"}}),
                &mut streamed
            ),
            MappedNotification::Event(WireEventBody::MessageDelta {
                text: "full".into()
            })
        );
    }
}
