use serde_json::{Value, json};

use crate::config::AntigravityConfig;
use crate::mapper::str_at;
use crate::models::build_baseline_options;
use crate::protocol::{WireOptionChoice, WireOptionDescriptor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpPromptCapabilities {
    pub image: bool,
    pub embedded_context: bool,
}

impl Default for AcpPromptCapabilities {
    fn default() -> Self {
        Self {
            image: true,
            embedded_context: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AcpSessionCapabilities {
    pub resume: bool,
    pub load: bool,
    pub close: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AcpCapabilities {
    pub prompt: AcpPromptCapabilities,
    pub session: AcpSessionCapabilities,
}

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
    pub choices: Vec<WireOptionChoice>,
    pub current: String,
    pub dispatch: OptionDispatchKind,
}

impl AcpConfigOption {
    pub fn is_boolean(&self) -> bool {
        self.option_type == "boolean"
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
            choices: self.choices.clone(),
            default_value: current_value.clone(),
            current_value,
        }
    }
}

pub fn build_initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientInfo": {
            "name": "eucli-plugin-antigravity",
            "version": env!("CARGO_PKG_VERSION")
        },
        "clientCapabilities": {},
        "_meta": {
            "antigravity": {
                "turnUsage": true,
                "autoReview": true,
                "systemPrompt": { "append": true }
            }
        }
    })
}

pub fn parse_initialize_capabilities(result: &Value) -> AcpCapabilities {
    let caps = result.get("agentCapabilities").unwrap_or(&Value::Null);
    let prompt_obj = caps.get("promptCapabilities");
    let session_obj = caps.get("sessionCapabilities");

    let image = prompt_obj
        .and_then(|p| p.get("image"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let embedded_context = prompt_obj
        .and_then(|p| p.get("embeddedContext"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let load_top = caps
        .get("loadSession")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let load_cap = session_obj
        .and_then(|s| s.get("load"))
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
    let resume = session_obj
        .and_then(|s| s.get("resume"))
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
    let close = session_obj
        .and_then(|s| s.get("close"))
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false));

    AcpCapabilities {
        prompt: AcpPromptCapabilities {
            image,
            embedded_context,
        },
        session: AcpSessionCapabilities {
            resume,
            load: load_top || load_cap,
            close,
        },
    }
}

pub fn parse_acp_options(result: &Value) -> Vec<AcpConfigOption> {
    let mut options: Vec<AcpConfigOption> = result
        .get("configOptions")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(parse_single_config_option).collect())
        .unwrap_or_default();

    append_legacy_mode_option(result, &mut options);
    append_legacy_model_option(result, &mut options);
    options
}

pub fn find_acp_option<'a>(
    options: &'a [AcpConfigOption],
    key: &str,
) -> Option<&'a AcpConfigOption> {
    options.iter().find(|opt| opt.id == key).or_else(|| {
        let target_category = match key {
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

pub fn merge_wire_options(
    acp_options: &[AcpConfigOption],
    cfg: &AntigravityConfig,
    sandbox_active: bool,
    auto_review_active: bool,
) -> Vec<WireOptionDescriptor> {
    let mut out: Vec<WireOptionDescriptor> =
        acp_options.iter().map(AcpConfigOption::to_wire).collect();

    for mut base in build_baseline_options(Vec::new(), cfg) {
        if base.id == "sandbox" {
            base.current_value = Some(Value::Bool(sandbox_active));
        } else if base.id == "auto_review" {
            base.current_value = Some(Value::Bool(auto_review_active));
        }
        if !out.iter().any(|existing| existing.id == base.id) {
            out.push(base);
        }
    }
    out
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
    let choices: Vec<WireOptionChoice> = modes
        .get("availableModes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|mode| {
            let id = str_at(mode, "id")?.to_string();
            let label = str_at(mode, "name").unwrap_or(&id).to_string();
            let description = str_at(mode, "description").map(str::to_string);
            Some(WireOptionChoice {
                value: id,
                label,
                description,
            })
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
    let choices: Vec<WireOptionChoice> = models
        .get("availableModels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = str_at(item, "modelId")
                .or_else(|| str_at(item, "id"))?
                .to_string();
            let label = str_at(item, "name").unwrap_or(&id).to_string();
            let description = str_at(item, "description").map(str::to_string);
            Some(WireOptionChoice {
                value: id,
                label,
                description,
            })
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

    if str_at(value, "type") == Some("boolean") {
        let current = value
            .get("currentValue")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .to_string();
        return Some(AcpConfigOption {
            id,
            name,
            description,
            category,
            option_type: "boolean".into(),
            choices: Vec::new(),
            current,
            dispatch: OptionDispatchKind::ConfigOption,
        });
    }

    let choices = parse_option_choices(value);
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

fn parse_option_choices(value: &Value) -> Vec<WireOptionChoice> {
    let mut choices = Vec::new();
    for entry in value
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(group) = entry.get("options").and_then(Value::as_array) {
            choices.extend(group.iter().filter_map(parse_choice_item));
        } else if let Some(choice) = parse_choice_item(entry) {
            choices.push(choice);
        }
    }
    choices
}

fn parse_choice_item(entry: &Value) -> Option<WireOptionChoice> {
    let val = str_at(entry, "value")?.to_string();
    let label = str_at(entry, "name").unwrap_or(&val).to_string();
    let description = str_at(entry, "description").map(str::to_string);
    Some(WireOptionChoice {
        value: val,
        label,
        description,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_modes_and_models_options() {
        let raw = json!({
            "modes": {
                "currentModeId": "plan",
                "availableModes": [
                    { "id": "auto", "name": "Auto" },
                    { "id": "plan", "name": "Plan" }
                ]
            },
            "models": {
                "currentModelId": "gemini-4-neon-high",
                "availableModels": [
                    { "modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)" }
                ]
            }
        });
        let opts = parse_acp_options(&raw);
        assert_eq!(opts.len(), 2);
        let mode = find_acp_option(&opts, "mode").unwrap();
        assert_eq!(mode.dispatch, OptionDispatchKind::LegacyMode);
        assert_eq!(mode.current, "plan");
        let model = find_acp_option(&opts, "model").unwrap();
        assert_eq!(model.dispatch, OptionDispatchKind::LegacyModel);
        assert_eq!(model.current, "gemini-4-neon-high");
    }
}
