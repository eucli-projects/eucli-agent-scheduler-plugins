use agent_client_protocol::v1::schema::{
    ContentBlock, EmbeddedResource, EmbeddedResourceResource, ImageContent, PermissionOption,
    PermissionOptionKind, PromptCapabilities, ResourceLink, TextContent, TextResourceContents,
};
use serde_json::Value;

use crate::protocol::{
    WireContentBlock, WireEventBody, WireOptionChoice, WireOptionDescriptor, WirePermissionOption,
    WirePlanEntry, WireUsage,
};

/// Maximum byte length of captured tool output before UTF-8 safe truncation.
pub const OUTPUT_LIMIT: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionDispatchKind {
    ConfigOption,
    LegacyMode,
    LegacyModel,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AcpConfigOption {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub category: Option<String>,
    pub option_type: String,
    pub choices: Vec<(String, String, Option<String>)>,
    pub current: String,
    pub dispatch: OptionDispatchKind,
}

impl AcpConfigOption {
    pub fn is_boolean(&self) -> bool {
        self.option_type == "boolean"
    }

    pub fn allows(&self, value: &str) -> bool {
        if self.is_boolean() {
            matches!(value, "true" | "false")
        } else if self.choices.is_empty() {
            true
        } else {
            self.choices.iter().any(|(v, _, _)| v == value)
        }
    }

    pub fn to_wire(&self) -> WireOptionDescriptor {
        let category = match self.category.as_deref() {
            Some("model") => "model",
            Some("thought_level" | "effort") => "effort",
            Some("mode") => "mode",
            _ => "other",
        };
        let current_value = if self.is_boolean() {
            Some(Value::Bool(self.current == "true"))
        } else if self.current.is_empty() {
            None
        } else {
            Some(Value::String(self.current.clone()))
        };
        WireOptionDescriptor {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            category: category.to_string(),
            option_type: self.option_type.clone(),
            choices: self
                .choices
                .iter()
                .map(|(value, label, description)| WireOptionChoice {
                    value: value.clone(),
                    label: label.clone(),
                    description: description.clone(),
                })
                .collect(),
            default_value: current_value.clone(),
            current_value,
        }
    }
}

fn str_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub fn parse_config_options(result: &Value) -> Vec<AcpConfigOption> {
    let mut options: Vec<AcpConfigOption> = result
        .get("configOptions")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(parse_single_config_option).collect())
        .unwrap_or_default();

    append_legacy_mode_option(result, &mut options);
    append_legacy_model_option(result, &mut options);
    options
}

fn append_legacy_mode_option(result: &Value, options: &mut Vec<AcpConfigOption>) {
    let has_mode = options
        .iter()
        .any(|opt| opt.id == "mode" || opt.category.as_deref() == Some("mode"));
    if has_mode {
        return;
    }
    let Some(modes) = result.get("modes") else {
        return;
    };
    let choices: Vec<(String, String, Option<String>)> = modes
        .get("availableModes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|mode| {
            let id = str_at(mode, "id")?.to_string();
            let name = str_at(mode, "name").unwrap_or(&id).to_string();
            let desc = str_at(mode, "description").map(str::to_string);
            Some((id, name, desc))
        })
        .collect();
    if !choices.is_empty() {
        options.push(AcpConfigOption {
            id: "mode".into(),
            name: "Mode".into(),
            description: None,
            category: Some("mode".into()),
            option_type: "select".into(),
            choices,
            current: str_at(modes, "currentModeId")
                .unwrap_or_default()
                .to_string(),
            dispatch: OptionDispatchKind::LegacyMode,
        });
    }
}

fn append_legacy_model_option(result: &Value, options: &mut Vec<AcpConfigOption>) {
    let has_model = options
        .iter()
        .any(|opt| opt.id == "model" || opt.category.as_deref() == Some("model"));
    if has_model {
        return;
    }
    let Some(models) = result.get("models") else {
        return;
    };
    let choices: Vec<(String, String, Option<String>)> = models
        .get("availableModels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = str_at(item, "modelId")
                .or_else(|| str_at(item, "id"))?
                .to_string();
            let name = str_at(item, "name").unwrap_or(&id).to_string();
            let desc = str_at(item, "description").map(str::to_string);
            Some((id, name, desc))
        })
        .collect();
    if !choices.is_empty() {
        options.push(AcpConfigOption {
            id: "model".into(),
            name: "Model".into(),
            description: None,
            category: Some("model".into()),
            option_type: "select".into(),
            choices,
            current: str_at(models, "currentModelId")
                .unwrap_or_default()
                .to_string(),
            dispatch: OptionDispatchKind::LegacyModel,
        });
    }
}

fn parse_single_config_option(value: &Value) -> Option<AcpConfigOption> {
    let id = str_at(value, "id")?.to_string();
    let name = str_at(value, "name").unwrap_or(&id).to_string();
    let description = str_at(value, "description").map(str::to_string);
    let category = str_at(value, "category").map(str::to_string);

    match str_at(value, "type") {
        Some("boolean") => {
            let current = value
                .get("currentValue")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                .to_string();
            Some(AcpConfigOption {
                id,
                name,
                description,
                category,
                option_type: "boolean".into(),
                choices: Vec::new(),
                current,
                dispatch: OptionDispatchKind::ConfigOption,
            })
        }
        _ => {
            let mut choices = Vec::new();
            for entry in value
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(group) = entry.get("options").and_then(Value::as_array) {
                    for opt in group {
                        if let Some(choice) = parse_select_choice(opt) {
                            choices.push(choice);
                        }
                    }
                } else if let Some(choice) = parse_select_choice(entry) {
                    choices.push(choice);
                }
            }
            let current = str_at(value, "currentValue")
                .unwrap_or_default()
                .to_string();
            let option_type = if choices.is_empty() {
                "string"
            } else {
                "select"
            };
            Some(AcpConfigOption {
                id,
                name,
                description,
                category,
                option_type: option_type.into(),
                choices,
                current,
                dispatch: OptionDispatchKind::ConfigOption,
            })
        }
    }
}

fn parse_select_choice(entry: &Value) -> Option<(String, String, Option<String>)> {
    let val = str_at(entry, "value")?.to_string();
    let label = str_at(entry, "name").unwrap_or(&val).to_string();
    let desc = str_at(entry, "description").map(str::to_string);
    Some((val, label, desc))
}

pub fn find_option<'a>(
    options: &'a [AcpConfigOption],
    requested_key: &str,
    aliased_id: &str,
) -> Option<&'a AcpConfigOption> {
    options
        .iter()
        .find(|opt| opt.id == aliased_id)
        .or_else(|| options.iter().find(|opt| opt.id == requested_key))
        .or_else(|| {
            let target_category = match requested_key {
                "model" => Some("model"),
                "effort" | "thought_level" => Some("thought_level"),
                "mode" => Some("mode"),
                _ => None,
            }?;
            options
                .iter()
                .find(|opt| opt.category.as_deref() == Some(target_category))
        })
}

pub fn map_content_blocks(
    blocks: &[WireContentBlock],
    caps: &PromptCapabilities,
) -> Result<Vec<ContentBlock>, String> {
    if blocks.is_empty() {
        return Err("prompt must contain at least one content block".to_string());
    }

    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            WireContentBlock::Text { text } => {
                out.push(ContentBlock::Text(TextContent::new(text.clone())));
            }
            WireContentBlock::Image {
                mime_type,
                data_base64,
                filename,
            } => {
                if !caps.image {
                    return Err(
                        "ACP agent does not advertise promptCapabilities.image for image blocks"
                            .to_string(),
                    );
                }
                if mime_type.trim().is_empty() || data_base64.trim().is_empty() {
                    return Err(
                        "image content block requires non-empty mimeType and dataBase64"
                            .to_string(),
                    );
                }
                let mut img = ImageContent::new(data_base64.clone(), mime_type.clone());
                if let Some(name) = filename
                    && !name.trim().is_empty()
                {
                    img = img.uri(name.clone());
                }
                out.push(ContentBlock::Image(img));
            }
            WireContentBlock::Resource {
                uri,
                mime_type,
                text,
            } => {
                if uri.trim().is_empty() {
                    return Err("resource content block requires a non-empty uri".to_string());
                }
                match (text, caps.embedded_context) {
                    (Some(body), true) => {
                        let res = TextResourceContents::new(body.clone(), uri.clone())
                            .mime_type(mime_type.clone());
                        out.push(ContentBlock::Resource(EmbeddedResource::new(
                            EmbeddedResourceResource::TextResourceContents(res),
                        )));
                    }
                    (Some(body), false) => {
                        let name = uri.rsplit('/').next().unwrap_or(uri).to_string();
                        out.push(ContentBlock::ResourceLink(
                            ResourceLink::new(name, uri.clone()).mime_type(mime_type.clone()),
                        ));
                        out.push(ContentBlock::Text(TextContent::new(format!(
                            "[resource {uri}]\n{body}"
                        ))));
                    }
                    (None, _) => {
                        let name = uri.rsplit('/').next().unwrap_or(uri).to_string();
                        out.push(ContentBlock::ResourceLink(
                            ResourceLink::new(name, uri.clone()).mime_type(mime_type.clone()),
                        ));
                    }
                }
            }
        }
    }
    Ok(out)
}

pub fn map_session_update(update: &Value) -> Vec<WireEventBody> {
    let kind = str_at(update, "sessionUpdate").unwrap_or_default();
    let content_text = || {
        update
            .get("content")
            .filter(|c| str_at(c, "type") == Some("text"))
            .and_then(|c| str_at(c, "text"))
            .map(str::to_string)
    };
    let tool_id = || str_at(update, "toolCallId").unwrap_or_default().to_string();

    match kind {
        "agent_message_chunk" => content_text()
            .map(|text| WireEventBody::MessageDelta { text })
            .into_iter()
            .collect(),
        "agent_thought_chunk" => content_text()
            .map(|text| WireEventBody::ThoughtDelta { text })
            .into_iter()
            .collect(),
        "tool_call" => vec![WireEventBody::ToolStarted {
            id: tool_id(),
            title: str_at(update, "title").unwrap_or("tool").to_string(),
            kind: str_at(update, "kind").map(str::to_string),
            input: tool_input(update),
        }],
        "tool_call_update" => map_tool_call_update(update),
        "plan" | "plan_update" => map_plan_update(update),
        "usage_update" => map_usage_update(update),
        "config_option_update" => {
            let options: Vec<WireOptionDescriptor> = parse_config_options(update)
                .into_iter()
                .map(|o| o.to_wire())
                .collect();
            if options.is_empty() {
                Vec::new()
            } else {
                vec![WireEventBody::OptionsUpdated { options }]
            }
        }
        "available_commands_update" => Vec::new(),
        "notice" => {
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
        _ => Vec::new(),
    }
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
        Some("completed") => {
            events.push(WireEventBody::ToolCompleted {
                id,
                status: "completed".into(),
                output: tool_output(update).map(|text| cap_output(&text, 0)),
                error: None,
            });
        }
        Some("failed") => {
            let text = tool_output(update).map(|t| cap_output(&t, 0));
            events.push(WireEventBody::ToolCompleted {
                id,
                status: "failed".into(),
                output: None,
                error: text,
            });
        }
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

fn map_usage_update(update: &Value) -> Vec<WireEventBody> {
    let cost = update
        .get("cost")
        .filter(|cost| str_at(cost, "currency").is_none_or(|currency| currency == "USD"));
    let usage = WireUsage {
        context_used: update.get("used").and_then(Value::as_u64),
        context_size: update.get("size").and_then(Value::as_u64),
        cost_usd: cost.and_then(|c| c.get("amount")).and_then(Value::as_f64),
        ..WireUsage::default()
    };
    if usage.is_empty() {
        Vec::new()
    } else {
        vec![WireEventBody::UsageUpdated { usage }]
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

pub fn map_prompt_usage(result: &Value) -> Option<WireUsage> {
    let usage = result.get("usage")?;
    let count = |key: &str| usage.get(key).and_then(Value::as_u64);
    let mapped = WireUsage {
        input_tokens: count("inputTokens"),
        output_tokens: count("outputTokens"),
        cached_input_tokens: count("cachedReadTokens"),
        total_tokens: count("totalTokens"),
        ..WireUsage::default()
    };
    (!mapped.is_empty()).then_some(mapped)
}

pub fn map_stop_reason(result: &Value) -> String {
    match str_at(result, "stopReason") {
        Some(
            reason @ ("end_turn" | "max_tokens" | "max_turn_requests" | "refusal" | "cancelled"),
        ) => reason.to_string(),
        Some(other) if !other.trim().is_empty() => other.to_string(),
        _ => "end_turn".to_string(),
    }
}

pub fn map_permission_options(options: &[PermissionOption]) -> Vec<WirePermissionOption> {
    options
        .iter()
        .map(|opt| WirePermissionOption {
            id: opt.option_id.to_string(),
            name: opt.name.clone(),
            kind: serde_json::to_value(opt.kind)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default(),
        })
        .collect()
}

pub fn pick_permission_option(
    preferred_reject_ids: &[String],
    options: &[PermissionOption],
    allow: bool,
) -> Option<String> {
    let kinds: &[PermissionOptionKind] = if allow {
        &[
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        ]
    } else {
        &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ]
    };
    let preferred = if allow {
        None
    } else {
        preferred_reject_ids.iter().find_map(|id| {
            options
                .iter()
                .find(|opt| kinds.contains(&opt.kind) && opt.option_id.0.as_ref() == id)
        })
    };
    preferred
        .or_else(|| {
            kinds
                .iter()
                .find_map(|kind| options.iter().find(|opt| opt.kind == *kind))
        })
        .map(|opt| opt.option_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_updates_config_options_and_usage() {
        let msg = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hello"}});
        assert_eq!(
            map_session_update(&msg),
            vec![WireEventBody::MessageDelta {
                text: "hello".into()
            }]
        );

        let thought = json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking"}});
        assert_eq!(
            map_session_update(&thought),
            vec![WireEventBody::ThoughtDelta {
                text: "thinking".into()
            }]
        );

        let tool_done = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "t1",
            "status": "completed",
            "rawOutput": "ok"
        });
        assert_eq!(
            map_session_update(&tool_done),
            vec![WireEventBody::ToolCompleted {
                id: "t1".into(),
                status: "completed".into(),
                output: Some("ok".into()),
                error: None,
            }]
        );

        let usage = json!({
            "sessionUpdate": "usage_update",
            "used": 100,
            "size": 8000,
            "cost": {"amount": 0.02, "currency": "USD"}
        });
        assert_eq!(
            map_session_update(&usage),
            vec![WireEventBody::UsageUpdated {
                usage: WireUsage {
                    context_used: Some(100),
                    context_size: Some(8000),
                    cost_usd: Some(0.02),
                    ..WireUsage::default()
                }
            }]
        );

        let cfg_raw = json!({
            "configOptions": [
                {
                    "id": "reasoning_effort",
                    "name": "Effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "medium",
                    "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"}]
                }
            ],
            "modes": {
                "currentModeId": "default",
                "availableModes": [{"id": "default", "name": "Default"}, {"id": "plan", "name": "Plan"}]
            }
        });
        let opts = parse_config_options(&cfg_raw);
        assert_eq!(opts.len(), 2);
        assert_eq!(opts[0].to_wire().category, "effort");
        assert_eq!(
            find_option(&opts, "effort", "effort").map(|o| o.id.as_str()),
            Some("reasoning_effort")
        );
        assert_eq!(
            find_option(&opts, "mode", "mode").map(|o| o.id.as_str()),
            Some("mode")
        );
    }

    #[test]
    fn maps_multimodal_blocks_and_checks_image_capability() {
        let blocks = vec![
            WireContentBlock::Text {
                text: "describe".into(),
            },
            WireContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: "iVBORw0KGgo=".into(),
                filename: Some("shot.png".into()),
            },
            WireContentBlock::Resource {
                uri: "file:///a.rs".into(),
                mime_type: Some("text/plain".into()),
                text: Some("fn main() {}".into()),
            },
        ];

        let no_image = PromptCapabilities::new()
            .image(false)
            .embedded_context(true);
        assert!(map_content_blocks(&blocks, &no_image).is_err());

        let full = PromptCapabilities::new().image(true).embedded_context(true);
        let mapped = map_content_blocks(&blocks, &full).unwrap();
        assert_eq!(mapped.len(), 3);
        assert!(matches!(mapped[0], ContentBlock::Text(_)));
        assert!(matches!(mapped[1], ContentBlock::Image(_)));
        assert!(matches!(mapped[2], ContentBlock::Resource(_)));
    }

    #[test]
    fn picks_preferred_reject_permission_option() {
        let opts = vec![
            PermissionOption::new("allow_once", "Allow once", PermissionOptionKind::AllowOnce),
            PermissionOption::new(
                "reject_once",
                "Reject once",
                PermissionOptionKind::RejectOnce,
            ),
            PermissionOption::new(
                "reject_custom",
                "Reject custom",
                PermissionOptionKind::RejectOnce,
            ),
        ];
        assert_eq!(
            pick_permission_option(&["reject_custom".into()], &opts, false).as_deref(),
            Some("reject_custom")
        );
        assert_eq!(
            pick_permission_option(&[], &opts, true).as_deref(),
            Some("allow_once")
        );
    }

    #[test]
    fn suppresses_available_commands_update_and_parses_legacy_models() {
        let cmds = json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [{ "name": "help" }, { "name": "plan" }]
        });
        assert!(map_session_update(&cmds).is_empty());

        let legacy = json!({
            "models": {
                "currentModelId": "m1",
                "availableModels": [{ "modelId": "m1", "name": "Model 1" }]
            }
        });
        let opts = parse_config_options(&legacy);
        assert_eq!(opts.len(), 1);
        assert_eq!(opts[0].id, "model");
        assert_eq!(opts[0].dispatch, OptionDispatchKind::LegacyModel);
        assert_eq!(opts[0].current, "m1");
    }
}
