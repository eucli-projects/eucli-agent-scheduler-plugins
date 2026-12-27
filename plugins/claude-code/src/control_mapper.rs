use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value, json};

use crate::claude_wire::{
    CanUseToolRequest, ElicitationControlRequest, ElicitationToolResponse, InitializeResponseData,
    PermissionToolResponse,
};
use crate::config::{EffectiveSessionOptions, PluginConfig};
use crate::protocol::{
    WireElicitationField, WireElicitationFieldOption, WireOptionChoice, WireOptionDescriptor,
    WirePermissionOption,
};

pub fn build_option_descriptors(
    init: &InitializeResponseData,
    cfg: &PluginConfig,
    effective: Option<&EffectiveSessionOptions>,
) -> Vec<WireOptionDescriptor> {
    let mut options = vec![
        build_model_option(init, cfg, effective),
        build_effort_option(cfg, effective),
        build_permission_mode_option(init, cfg, effective),
    ];
    if let Some(style_opt) = build_output_style_option(init, effective) {
        options.push(style_opt);
    }
    options
}

fn build_model_option(
    init: &InitializeResponseData,
    cfg: &PluginConfig,
    effective: Option<&EffectiveSessionOptions>,
) -> WireOptionDescriptor {
    let choices: Vec<WireOptionChoice> = init
        .models
        .iter()
        .map(|m| WireOptionChoice {
            value: m.value.clone(),
            label: if m.display_name.is_empty() {
                m.value.clone()
            } else {
                m.display_name.clone()
            },
            description: (!m.description.is_empty()).then(|| m.description.clone()),
        })
        .collect();

    let default_val = non_empty_value(&cfg.default_model)
        .or_else(|| choices.first().map(|c| Value::String(c.value.clone())));
    let current_val = effective
        .and_then(|e| e.model.as_ref())
        .map(|m| Value::String(m.clone()))
        .or_else(|| default_val.clone());

    WireOptionDescriptor {
        id: "model".into(),
        name: "Model".into(),
        description: Some("Claude model alias or identifier".into()),
        category: "model".into(),
        option_type: "select".into(),
        choices,
        default_value: default_val,
        current_value: current_val,
    }
}

fn build_effort_option(
    cfg: &PluginConfig,
    effective: Option<&EffectiveSessionOptions>,
) -> WireOptionDescriptor {
    let choices = vec![
        choice("low", "Low", "Fastest responses with minimal reasoning"),
        choice("medium", "Medium", "Balanced speed and reasoning depth"),
        choice("high", "High", "Deeper reasoning for complex tasks"),
        choice("max", "Max", "Maximum reasoning effort"),
    ];
    let default_val = non_empty_value(&cfg.default_effort);
    let current_val = effective
        .and_then(|e| e.effort.as_ref())
        .map(|v| Value::String(v.clone()))
        .or_else(|| default_val.clone());

    WireOptionDescriptor {
        id: "effort".into(),
        name: "Effort".into(),
        description: Some("Reasoning effort level for Claude Code".into()),
        category: "reasoning".into(),
        option_type: "select".into(),
        choices,
        default_value: default_val,
        current_value: current_val,
    }
}

fn build_permission_mode_option(
    init: &InitializeResponseData,
    cfg: &PluginConfig,
    effective: Option<&EffectiveSessionOptions>,
) -> WireOptionDescriptor {
    let choices = vec![
        choice("default", "Default", "Prompt before sensitive tool actions"),
        choice("acceptEdits", "Accept Edits", "Auto-accept file edits"),
        choice(
            "plan",
            "Plan",
            "Planning mode without executing mutating tools",
        ),
        choice("dontAsk", "Don't Ask", "Deny actions not pre-approved"),
        choice(
            "bypassPermissions",
            "Bypass Permissions",
            "Bypass all permission checks (sandboxes only)",
        ),
    ];
    let default_mode = non_empty_value(&cfg.permission_mode)
        .or_else(|| {
            init.current_permission_mode
                .as_deref()
                .and_then(non_empty_value)
        })
        .unwrap_or_else(|| Value::String("default".into()));
    let current_mode = effective
        .and_then(|e| e.permission_mode.as_ref())
        .map(|v| Value::String(v.clone()))
        .unwrap_or_else(|| default_mode.clone());

    WireOptionDescriptor {
        id: "permission_mode".into(),
        name: "Permission Mode".into(),
        description: Some("How Claude Code handles tool permission checks".into()),
        category: "permission".into(),
        option_type: "select".into(),
        choices,
        default_value: Some(default_mode),
        current_value: Some(current_mode),
    }
}

fn build_output_style_option(
    init: &InitializeResponseData,
    effective: Option<&EffectiveSessionOptions>,
) -> Option<WireOptionDescriptor> {
    if init.available_output_styles.is_empty() {
        return None;
    }
    let choices: Vec<WireOptionChoice> = init
        .available_output_styles
        .iter()
        .map(|style| WireOptionChoice {
            value: style.clone(),
            label: style.clone(),
            description: None,
        })
        .collect();
    let default_val = non_empty_value(&init.output_style)
        .or_else(|| choices.first().map(|c| Value::String(c.value.clone())));
    let current_val = effective
        .and_then(|e| e.output_style.as_ref())
        .map(|v| Value::String(v.clone()))
        .or_else(|| default_val.clone());

    Some(WireOptionDescriptor {
        id: "output_style".into(),
        name: "Output Style".into(),
        description: Some("Response presentation style".into()),
        category: "style".into(),
        option_type: "select".into(),
        choices,
        default_value: default_val,
        current_value: current_val,
    })
}

pub fn build_applied_options(
    init: &InitializeResponseData,
    effective: &EffectiveSessionOptions,
) -> BTreeMap<String, Value> {
    let mut applied = BTreeMap::new();
    if let Some(model) = &effective.model {
        applied.insert("model".into(), Value::String(model.clone()));
    }
    if let Some(effort) = &effective.effort {
        applied.insert("effort".into(), Value::String(effort.clone()));
    }
    if let Some(mode) = effective
        .permission_mode
        .as_ref()
        .or(init.current_permission_mode.as_ref())
    {
        applied.insert("permission_mode".into(), Value::String(mode.clone()));
    }
    if let Some(style) = effective
        .output_style
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| (!init.output_style.is_empty()).then_some(init.output_style.as_str()))
    {
        applied.insert("output_style".into(), Value::String(style.to_string()));
    }
    applied
}

pub fn default_permission_options() -> Vec<WirePermissionOption> {
    vec![
        WirePermissionOption {
            id: "allow_once".into(),
            name: "Allow once".into(),
            kind: "allow_once".into(),
        },
        WirePermissionOption {
            id: "allow_always".into(),
            name: "Allow always".into(),
            kind: "allow_always".into(),
        },
        WirePermissionOption {
            id: "deny".into(),
            name: "Deny".into(),
            kind: "reject_once".into(),
        },
        WirePermissionOption {
            id: "deny_interrupt".into(),
            name: "Deny and interrupt".into(),
            kind: "reject_always".into(),
        },
    ]
}

pub fn permission_title(req: &CanUseToolRequest) -> String {
    for candidate in [
        req.title.as_deref(),
        req.display_name.as_deref(),
        req.description.as_deref(),
        req.decision_reason.as_deref(),
    ] {
        if let Some(text) = candidate.map(str::trim).filter(|s| !s.is_empty()) {
            return text.to_string();
        }
    }
    format!("Allow {}?", req.tool_name)
}

pub fn build_permission_response(
    allow: bool,
    option_id: Option<&str>,
    reason: Option<&str>,
    original_input: &Map<String, Value>,
    tool_use_id: &str,
) -> PermissionToolResponse {
    let tid = (!tool_use_id.is_empty()).then(|| tool_use_id.to_string());
    if allow {
        let classification = if option_id == Some("allow_always") {
            "user_permanent"
        } else {
            "user_temporary"
        };
        return PermissionToolResponse::Allow {
            updated_input: original_input.clone(),
            tool_use_id: tid,
            decision_classification: Some(classification.into()),
        };
    }

    let message = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Denied by user")
        .to_string();
    let interrupt = option_id == Some("deny_interrupt");
    PermissionToolResponse::Deny {
        message,
        interrupt: Some(interrupt),
        tool_use_id: tid,
        decision_classification: Some("user_reject".into()),
    }
}

pub fn map_elicitation_fields(req: &ElicitationControlRequest) -> Vec<WireElicitationField> {
    let Some(schema) = req.requested_schema.as_ref().and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };

    props
        .iter()
        .map(|(id, prop)| map_single_elicitation_field(id, prop, required.contains(id.as_str())))
        .collect()
}

fn map_single_elicitation_field(id: &str, prop: &Value, required: bool) -> WireElicitationField {
    let label = prop
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(id)
        .to_string();
    let description = prop
        .get("description")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let default_value = prop.get("default").cloned();
    let options = extract_field_options(prop);
    let kind = if !options.is_empty() {
        "select".into()
    } else {
        match prop.get("type").and_then(Value::as_str) {
            Some("boolean") => "boolean".into(),
            Some("integer" | "number") => "number".into(),
            _ => "text".into(),
        }
    };

    WireElicitationField {
        id: id.to_string(),
        label,
        description,
        kind,
        required,
        default_value,
        options,
    }
}

fn extract_field_options(prop: &Value) -> Vec<WireElicitationFieldOption> {
    if let Some(arr) = prop.get("enum").and_then(Value::as_array) {
        let names = prop.get("enumNames").and_then(Value::as_array);
        return arr
            .iter()
            .enumerate()
            .map(|(i, val)| {
                let raw = val
                    .as_str()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| val.to_string());
                let label = names
                    .and_then(|n| n.get(i))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| raw.clone());
                WireElicitationFieldOption {
                    value: raw,
                    label,
                    description: None,
                }
            })
            .collect();
    }
    if let Some(one_of) = prop.get("oneOf").and_then(Value::as_array) {
        return one_of
            .iter()
            .filter_map(|item| {
                let val = item.get("const")?.as_str()?.to_string();
                let label = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(&val)
                    .to_string();
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                Some(WireElicitationFieldOption {
                    value: val,
                    label,
                    description,
                })
            })
            .collect();
    }
    Vec::new()
}

pub fn build_elicitation_response(
    status: &str,
    answers: &BTreeMap<String, Value>,
) -> ElicitationToolResponse {
    match status {
        "submitted" | "accepted" | "accept" => ElicitationToolResponse {
            action: "accept".into(),
            content: Some(answers.clone()),
        },
        "declined" | "decline" | "rejected" => ElicitationToolResponse {
            action: "decline".into(),
            content: None,
        },
        _ => ElicitationToolResponse {
            action: "cancel".into(),
            content: None,
        },
    }
}

fn choice(value: &str, label: &str, description: &str) -> WireOptionChoice {
    WireOptionChoice {
        value: value.into(),
        label: label.into(),
        description: Some(description.into()),
    }
}

fn non_empty_value(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| json!(trimmed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_wire::ClaudeModelInfo;
    use serde_json::json;

    #[test]
    fn builds_options_from_initialize_response() {
        let init = InitializeResponseData {
            commands: vec![],
            output_style: "Concise".into(),
            available_output_styles: vec!["default".into(), "Concise".into()],
            models: vec![ClaudeModelInfo {
                value: "claude-sonnet-4-6".into(),
                display_name: "Sonnet 4.6".into(),
                description: "Balanced".into(),
                supported_effort_levels: vec![],
            }],
            current_permission_mode: Some("default".into()),
            claude_code_version: Some("2.1.332".into()),
        };
        let opts = build_option_descriptors(&init, &PluginConfig::default(), None);
        let ids: Vec<&str> = opts.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["model", "effort", "permission_mode", "output_style"]
        );
        assert_eq!(opts[0].choices[0].label, "Sonnet 4.6");
        assert_eq!(opts[1].choices.len(), 4);
        assert_eq!(opts[2].choices.len(), 5);
        assert_eq!(opts[3].current_value, Some(json!("Concise")));
    }

    #[test]
    fn maps_permission_and_elicitation_schemas_accurately() {
        let mut orig = Map::new();
        orig.insert("command".into(), json!("ls"));
        let allow = build_permission_response(true, Some("allow_once"), None, &orig, "tu-9");
        assert!(matches!(
            allow,
            PermissionToolResponse::Allow {
                ref updated_input,
                tool_use_id: Some(ref tid),
                decision_classification: Some(ref cls),
            } if updated_input.get("command") == Some(&json!("ls"))
                && tid == "tu-9"
                && cls == "user_temporary"
        ));

        let req = ElicitationControlRequest {
            mcp_server_name: "svc".into(),
            message: "Pick".into(),
            mode: Some("form".into()),
            url: None,
            elicitation_id: None,
            requested_schema: Some(json!({
                "type": "object",
                "required": ["env"],
                "properties": {
                    "env": {"type": "string", "title": "Env", "enum": ["dev", "prod"]},
                    "count": {"type": "integer"},
                    "flag": {"type": "boolean"}
                }
            })),
        };
        let fields = map_elicitation_fields(&req);
        assert_eq!(fields.len(), 3);
        let env_f = fields.iter().find(|f| f.id == "env").unwrap();
        assert_eq!(env_f.kind, "select");
        assert!(env_f.required);
        assert_eq!(env_f.options.len(), 2);

        let accepted = build_elicitation_response(
            "submitted",
            &BTreeMap::from([("env".into(), json!("prod"))]),
        );
        assert_eq!(accepted.action, "accept");
        assert_eq!(
            accepted.content.as_ref().and_then(|c| c.get("env")),
            Some(&json!("prod"))
        );

        let declined = build_elicitation_response("declined", &BTreeMap::new());
        assert_eq!(declined.action, "decline");
        assert_eq!(declined.content, None);
    }
}
