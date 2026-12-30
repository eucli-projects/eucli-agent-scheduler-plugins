use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::config::{PluginConfig, SessionLaunchOptions};
use crate::protocol::{WireContentBlock, WireOptionChoice, WireOptionDescriptor};

const CANONICAL_EFFORT_ORDER: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

pub fn build_option_descriptors(
    models_data: &[Value],
    config: &PluginConfig,
) -> Vec<WireOptionDescriptor> {
    build_option_descriptors_with_current(models_data, config, None)
}

pub fn build_option_descriptors_with_current(
    models_data: &[Value],
    config: &PluginConfig,
    current: Option<&SessionLaunchOptions>,
) -> Vec<WireOptionDescriptor> {
    let visible: Vec<&Value> = models_data
        .iter()
        .filter(|m| m.get("hidden").and_then(Value::as_bool) != Some(true))
        .collect();

    let mut options = Vec::with_capacity(4);
    if let Some(model_opt) = build_model_option(&visible, config, current) {
        options.push(model_opt);
    }
    if let Some(effort_opt) = build_effort_option(&visible, config, current) {
        options.push(effort_opt);
    }
    options.push(build_approval_policy_option(config, current));
    options.push(build_sandbox_option(config, current));
    options
}

pub fn map_content_blocks_to_user_input(blocks: &[WireContentBlock]) -> Vec<Value> {
    blocks
        .iter()
        .map(|block| match block {
            WireContentBlock::Text { text } => json!({ "type": "text", "text": text }),
            WireContentBlock::Image {
                mime_type,
                data_base64,
                ..
            } => json!({
                "type": "image",
                "url": format!("data:{mime_type};base64,{data_base64}"),
            }),
            WireContentBlock::Resource {
                uri,
                mime_type,
                text,
            } => json!({
                "type": "text",
                "text": format_resource_block(uri, mime_type.as_deref(), text.as_deref()),
            }),
        })
        .collect()
}

pub fn map_sandbox_mode_to_policy(mode: &str) -> Option<Value> {
    match mode {
        "read-only" => Some(json!({ "type": "readOnly" })),
        "workspace-write" => Some(json!({ "type": "workspaceWrite" })),
        "danger-full-access" => Some(json!({ "type": "dangerFullAccess" })),
        _ => None,
    }
}

fn build_model_option(
    visible: &[&Value],
    config: &PluginConfig,
    current: Option<&SessionLaunchOptions>,
) -> Option<WireOptionDescriptor> {
    let mut choices = Vec::new();
    let mut server_default: Option<String> = None;

    for m in visible {
        let Some(model_id) = non_empty_str(m.get("model")).or_else(|| non_empty_str(m.get("id")))
        else {
            continue;
        };
        let label = non_empty_str(m.get("displayName")).unwrap_or(model_id);
        let description = non_empty_str(m.get("description")).map(str::to_string);
        if server_default.is_none() && m.get("isDefault").and_then(Value::as_bool) == Some(true) {
            server_default = Some(model_id.to_string());
        }
        choices.push(WireOptionChoice {
            value: model_id.to_string(),
            label: label.to_string(),
            description,
        });
    }
    if choices.is_empty() {
        return None;
    }

    let default_id = config
        .default_model
        .clone()
        .or(server_default)
        .or_else(|| choices.first().map(|c| c.value.clone()));
    let default_val = default_id.map(Value::String);
    let current_val = current
        .and_then(|opts| opts.model.clone())
        .map(Value::String)
        .or_else(|| default_val.clone());

    Some(WireOptionDescriptor {
        id: "model".to_string(),
        name: "Model".to_string(),
        description: Some("Codex model to use for the session".to_string()),
        category: "model".to_string(),
        option_type: "select".to_string(),
        choices,
        default_value: default_val,
        current_value: current_val,
    })
}

fn build_effort_option(
    visible: &[&Value],
    config: &PluginConfig,
    current: Option<&SessionLaunchOptions>,
) -> Option<WireOptionDescriptor> {
    let mut descriptions: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut discovery_order: Vec<String> = Vec::new();
    let mut server_default: Option<String> = None;

    for m in visible {
        if server_default.is_none()
            && m.get("isDefault").and_then(Value::as_bool) == Some(true)
            && let Some(def) = non_empty_str(m.get("defaultReasoningEffort"))
        {
            server_default = Some(def.to_string());
        }
        let Some(arr) = m.get("supportedReasoningEfforts").and_then(Value::as_array) else {
            continue;
        };
        for item in arr {
            let Some(val) = non_empty_str(item.get("reasoningEffort")) else {
                continue;
            };
            let desc = non_empty_str(item.get("description")).map(str::to_string);
            if !descriptions.contains_key(val) {
                discovery_order.push(val.to_string());
                descriptions.insert(val.to_string(), desc);
            }
        }
    }
    if descriptions.is_empty() {
        return None;
    }

    let mut ordered: Vec<String> = Vec::with_capacity(descriptions.len());
    for canonical in CANONICAL_EFFORT_ORDER {
        if descriptions.contains_key(*canonical) {
            ordered.push((*canonical).to_string());
        }
    }
    for discovered in discovery_order {
        if !ordered.contains(&discovered) {
            ordered.push(discovered);
        }
    }

    let choices: Vec<WireOptionChoice> = ordered
        .into_iter()
        .map(|val| WireOptionChoice {
            label: format_effort_label(&val),
            description: descriptions.remove(&val).flatten(),
            value: val,
        })
        .collect();

    let default_id = config
        .default_effort
        .clone()
        .or(server_default)
        .or_else(|| choices.first().map(|c| c.value.clone()));
    let default_val = default_id.map(Value::String);
    let current_val = current
        .and_then(|opts| opts.effort.clone())
        .map(Value::String)
        .or_else(|| default_val.clone());

    Some(WireOptionDescriptor {
        id: "effort".to_string(),
        name: "Reasoning Effort".to_string(),
        description: Some("Reasoning effort advertised by available Codex models".to_string()),
        category: "effort".to_string(),
        option_type: "select".to_string(),
        choices,
        default_value: default_val,
        current_value: current_val,
    })
}

fn build_approval_policy_option(
    config: &PluginConfig,
    current: Option<&SessionLaunchOptions>,
) -> WireOptionDescriptor {
    let default = config
        .approval_policy
        .clone()
        .unwrap_or_else(|| "on-request".to_string());
    let default_val = Some(Value::String(default));
    let current_val = current
        .and_then(|opts| opts.approval_policy.clone())
        .map(Value::String)
        .or_else(|| default_val.clone());
    WireOptionDescriptor {
        id: "approval_policy".to_string(),
        name: "Approval Policy".to_string(),
        description: Some("When Codex requests approval before executing actions".to_string()),
        category: "mode".to_string(),
        option_type: "select".to_string(),
        choices: vec![
            choice("untrusted", "Untrusted", "Ask before untrusted commands"),
            choice(
                "on-failure",
                "On Failure",
                "Ask when sandboxed execution fails",
            ),
            choice(
                "on-request",
                "On Request",
                "Let the model decide when to ask for approval",
            ),
            choice("never", "Never", "Never prompt for approval"),
        ],
        default_value: default_val,
        current_value: current_val,
    }
}

fn build_sandbox_option(
    config: &PluginConfig,
    current: Option<&SessionLaunchOptions>,
) -> WireOptionDescriptor {
    let default = config
        .sandbox_mode
        .clone()
        .unwrap_or_else(|| "workspace-write".to_string());
    let default_val = Some(Value::String(default));
    let current_val = current
        .and_then(|opts| opts.sandbox_mode.clone())
        .map(Value::String)
        .or_else(|| default_val.clone());
    WireOptionDescriptor {
        id: "sandbox".to_string(),
        name: "Sandbox Mode".to_string(),
        description: Some("Filesystem and execution sandbox policy for Codex".to_string()),
        category: "other".to_string(),
        option_type: "select".to_string(),
        choices: vec![
            choice("read-only", "Read Only", "Restrict filesystem writes"),
            choice(
                "workspace-write",
                "Workspace Write",
                "Allow writes inside the workspace",
            ),
            choice(
                "danger-full-access",
                "Danger Full Access",
                "Disable sandbox restrictions",
            ),
        ],
        default_value: default_val,
        current_value: current_val,
    }
}

fn choice(value: &str, label: &str, desc: &str) -> WireOptionChoice {
    WireOptionChoice {
        value: value.to_string(),
        label: label.to_string(),
        description: Some(desc.to_string()),
    }
}

fn format_effort_label(effort: &str) -> String {
    match effort {
        "none" => "None".to_string(),
        "minimal" => "Minimal".to_string(),
        "low" => "Low".to_string(),
        "medium" => "Medium".to_string(),
        "high" => "High".to_string(),
        "xhigh" => "Extra High".to_string(),
        "max" => "Max".to_string(),
        "ultra" => "Ultra".to_string(),
        other => other.to_string(),
    }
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

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_model_effort_approval_and_sandbox_options() {
        let models = vec![
            json!({
                "id": "m-hidden",
                "model": "hidden-model",
                "displayName": "Hidden",
                "description": "Should be filtered out",
                "hidden": true,
                "isDefault": false,
                "defaultReasoningEffort": "low",
                "supportedReasoningEfforts": [{"reasoningEffort": "ultra", "description": "Ultra"}]
            }),
            json!({
                "id": "m1",
                "model": "gpt-5.3-codex",
                "displayName": "GPT-5.3 Codex",
                "description": "Flagship coding model",
                "hidden": false,
                "isDefault": true,
                "defaultReasoningEffort": "medium",
                "supportedReasoningEfforts": [
                    {"reasoningEffort": "high", "description": "Deep reasoning"},
                    {"reasoningEffort": "low", "description": "Fast responses"},
                    {"reasoningEffort": "medium", "description": "Balanced"}
                ]
            }),
            json!({
                "id": "m2",
                "model": "gpt-5.3-codex-max",
                "displayName": "GPT-5.3 Codex Max",
                "description": "Extended reasoning",
                "hidden": false,
                "isDefault": false,
                "defaultReasoningEffort": "high",
                "supportedReasoningEfforts": [
                    {"reasoningEffort": "xhigh", "description": "Extra high"},
                    {"reasoningEffort": "high", "description": "Deep"}
                ]
            }),
        ];

        let cfg = PluginConfig::default();
        let opts = build_option_descriptors(&models, &cfg);
        assert_eq!(opts.len(), 4);

        let model_opt = opts.iter().find(|o| o.id == "model").expect("model opt");
        assert_eq!(model_opt.choices.len(), 2);
        assert_eq!(
            model_opt.choices[0],
            WireOptionChoice {
                value: "gpt-5.3-codex".into(),
                label: "GPT-5.3 Codex".into(),
                description: Some("Flagship coding model".into()),
            }
        );
        assert_eq!(model_opt.default_value, Some(json!("gpt-5.3-codex")));

        let effort_opt = opts.iter().find(|o| o.id == "effort").expect("effort opt");
        let effort_vals: Vec<&str> = effort_opt
            .choices
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(effort_vals, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(effort_opt.default_value, Some(json!("medium")));

        let approval_opt = opts
            .iter()
            .find(|o| o.id == "approval_policy")
            .expect("approval opt");
        let approval_vals: Vec<&str> = approval_opt
            .choices
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(
            approval_vals,
            vec!["untrusted", "on-failure", "on-request", "never"]
        );

        let sandbox_opt = opts
            .iter()
            .find(|o| o.id == "sandbox")
            .expect("sandbox opt");
        let sandbox_vals: Vec<&str> = sandbox_opt
            .choices
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(
            sandbox_vals,
            vec!["read-only", "workspace-write", "danger-full-access"]
        );
    }

    #[test]
    fn maps_multimodal_content_blocks_and_sandbox_policies() {
        let blocks = vec![
            WireContentBlock::Text {
                text: "Inspect this screenshot".into(),
            },
            WireContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: "iVBORw0KGgo=".into(),
                filename: Some("ui.png".into()),
            },
            WireContentBlock::Resource {
                uri: "file:///src/lib.rs".into(),
                mime_type: Some("text/rust".into()),
                text: Some("pub fn hi() {}".into()),
            },
        ];

        let mapped = map_content_blocks_to_user_input(&blocks);
        assert_eq!(mapped.len(), 3);
        assert_eq!(
            mapped[0],
            json!({"type": "text", "text": "Inspect this screenshot"})
        );
        assert_eq!(
            mapped[1],
            json!({"type": "image", "url": "data:image/png;base64,iVBORw0KGgo="})
        );
        assert_eq!(mapped[2]["type"], "text");
        let res_text = mapped[2]["text"].as_str().expect("resource text");
        assert!(res_text.contains("file:///src/lib.rs"));
        assert!(res_text.contains("pub fn hi() {}"));

        assert_eq!(
            map_sandbox_mode_to_policy("read-only"),
            Some(json!({"type": "readOnly"}))
        );
        assert_eq!(
            map_sandbox_mode_to_policy("workspace-write"),
            Some(json!({"type": "workspaceWrite"}))
        );
        assert_eq!(
            map_sandbox_mode_to_policy("danger-full-access"),
            Some(json!({"type": "dangerFullAccess"}))
        );
    }
}
