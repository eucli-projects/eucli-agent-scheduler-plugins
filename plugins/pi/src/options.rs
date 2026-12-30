use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::config::{EffectiveSessionOptions, PluginConfig, VALID_THINKING_LEVELS};
use crate::pi_wire::{PiModelInfo, PiSessionState};
use crate::protocol::{WireOptionChoice, WireOptionDescriptor};

pub fn build_option_descriptors(
    models: &[PiModelInfo],
    thinking_levels: &[String],
    state: Option<&PiSessionState>,
    cfg: &PluginConfig,
    effective: Option<&EffectiveSessionOptions>,
) -> Vec<WireOptionDescriptor> {
    let mut options = Vec::with_capacity(4);
    if let Some(model_opt) = build_model_option(models, state, cfg, effective) {
        options.push(model_opt);
    }
    options.push(build_effort_option(thinking_levels, state, cfg, effective));
    options.push(build_steering_mode_option(state, effective));
    options.push(build_steer_delivery_option(effective));
    options
}

pub fn build_applied_options(
    state: &PiSessionState,
    effective: &EffectiveSessionOptions,
) -> BTreeMap<String, Value> {
    let mut applied = BTreeMap::new();
    let active_model = state
        .model
        .as_ref()
        .map(PiModelInfo::qualified_id)
        .filter(|s| !s.is_empty())
        .or_else(|| effective.model.clone());
    if let Some(model) = active_model {
        applied.insert("model".into(), Value::String(model));
    }
    let active_effort = state
        .thinking_level
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| effective.effort.clone());
    if let Some(effort) = active_effort {
        applied.insert("effort".into(), Value::String(effort));
    }
    let active_steering = state
        .steering_mode
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| effective.steering_mode.clone());
    if let Some(mode) = active_steering {
        applied.insert("steering_mode".into(), Value::String(mode));
    }
    applied.insert(
        "steer_delivery".into(),
        Value::String(effective.steer_delivery.as_str().to_string()),
    );
    applied
}

/// Resolve a requested model string (`provider/modelId` or bare `modelId`) into `(provider, modelId)`.
///
/// Handles model IDs containing slashes (such as `huggingface/moonshotai/Kimi-K2.7-Code`) by
/// checking discovered models first, then falling back to `split_once('/')` or `defaultProvider`.
pub fn resolve_model_target(
    requested: &str,
    models: &[PiModelInfo],
    default_provider: &str,
) -> Result<(String, String), String> {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return Err("model value must not be empty".into());
    }
    if let Some(exact) = models.iter().find(|m| m.qualified_id() == trimmed) {
        return Ok((exact.provider.clone(), exact.id.clone()));
    }
    if !default_provider.trim().is_empty()
        && let Some(by_def) = models
            .iter()
            .find(|m| m.provider == default_provider.trim() && m.id == trimmed)
    {
        return Ok((by_def.provider.clone(), by_def.id.clone()));
    }
    let id_matches: Vec<&PiModelInfo> = models.iter().filter(|m| m.id == trimmed).collect();
    if id_matches.len() == 1 {
        return Ok((id_matches[0].provider.clone(), id_matches[0].id.clone()));
    }
    if let Some((provider, model_id)) = trimmed.split_once('/')
        && !provider.trim().is_empty()
        && !model_id.trim().is_empty()
    {
        return Ok((provider.trim().to_string(), model_id.trim().to_string()));
    }
    if !default_provider.trim().is_empty() {
        return Ok((default_provider.trim().to_string(), trimmed.to_string()));
    }
    Err(format!(
        "cannot determine provider for model '{trimmed}'; specify 'provider/modelId' or configure defaultProvider"
    ))
}

/// Parse fallback tabular output from `pi --list-models` into [`PiModelInfo`] entries.
pub fn parse_list_models_output(raw: &str) -> Vec<PiModelInfo> {
    let mut models = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        if cols[0].eq_ignore_ascii_case("provider") && cols[1].eq_ignore_ascii_case("model") {
            continue;
        }
        let provider = cols[0].to_string();
        let id = cols[1].to_string();
        let context_window = cols.get(2).and_then(|v| parse_compact_count(v));
        let max_tokens = cols.get(3).and_then(|v| parse_compact_count(v));
        let reasoning = cols
            .get(4)
            .is_some_and(|v| v.eq_ignore_ascii_case("yes") || v.eq_ignore_ascii_case("true"));
        let mut input = vec!["text".to_string()];
        if cols
            .get(5)
            .is_some_and(|v| v.eq_ignore_ascii_case("yes") || v.eq_ignore_ascii_case("true"))
        {
            input.push("image".to_string());
        }
        models.push(PiModelInfo {
            name: id.clone(),
            id,
            provider,
            reasoning,
            input,
            context_window,
            max_tokens,
        });
    }
    models
}

fn build_model_option(
    models: &[PiModelInfo],
    state: Option<&PiSessionState>,
    cfg: &PluginConfig,
    effective: Option<&EffectiveSessionOptions>,
) -> Option<WireOptionDescriptor> {
    if models.is_empty() {
        return None;
    }
    let choices: Vec<WireOptionChoice> = models
        .iter()
        .filter(|m| !m.id.trim().is_empty())
        .map(|m| {
            let value = m.qualified_id();
            let base_name = if m.name.trim().is_empty() {
                m.id.as_str()
            } else {
                m.name.as_str()
            };
            let label = if m.provider.trim().is_empty() {
                base_name.to_string()
            } else {
                format!("{base_name} ({})", m.provider)
            };
            WireOptionChoice {
                value,
                label,
                description: Some(format_model_description(m)),
            }
        })
        .collect();
    if choices.is_empty() {
        return None;
    }

    let state_model = state
        .and_then(|s| s.model.as_ref())
        .map(PiModelInfo::qualified_id)
        .filter(|s| !s.is_empty());
    let cfg_default = configured_default_model(cfg, models);
    let default_val = cfg_default
        .or(state_model.clone())
        .or_else(|| choices.first().map(|c| c.value.clone()))
        .map(Value::String);
    let current_val = effective
        .and_then(|e| e.model.clone())
        .or(state_model)
        .map(Value::String)
        .or_else(|| default_val.clone());

    Some(WireOptionDescriptor {
        id: "model".into(),
        name: "Model".into(),
        description: Some("Pi provider/model identifier".into()),
        category: "model".into(),
        option_type: "select".into(),
        choices,
        default_value: default_val,
        current_value: current_val,
    })
}

fn configured_default_model(cfg: &PluginConfig, models: &[PiModelInfo]) -> Option<String> {
    let raw = cfg.default_model.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok((prov, id)) = resolve_model_target(raw, models, &cfg.default_provider) {
        return Some(format!("{prov}/{id}"));
    }
    Some(raw.to_string())
}

fn build_effort_option(
    thinking_levels: &[String],
    state: Option<&PiSessionState>,
    cfg: &PluginConfig,
    effective: Option<&EffectiveSessionOptions>,
) -> WireOptionDescriptor {
    let ordered: Vec<String> = if thinking_levels.is_empty() {
        VALID_THINKING_LEVELS.iter().map(|s| (*s).into()).collect()
    } else {
        order_thinking_levels(thinking_levels)
    };
    let choices = ordered
        .into_iter()
        .map(|lvl| WireOptionChoice {
            label: format_thinking_label(&lvl),
            description: Some(format_thinking_description(&lvl).into()),
            value: lvl,
        })
        .collect();

    let state_level = state
        .and_then(|s| s.thinking_level.clone())
        .filter(|s| !s.is_empty());
    let default_val = non_empty_value(&cfg.default_thinking)
        .or_else(|| state_level.clone().map(Value::String))
        .or_else(|| Some(json!("medium")));
    let current_val = effective
        .and_then(|e| e.effort.clone())
        .or(state_level)
        .map(Value::String)
        .or_else(|| default_val.clone());

    WireOptionDescriptor {
        id: "effort".into(),
        name: "Thinking Level".into(),
        description: Some("Pi reasoning/thinking depth (maps to Pi thinkingLevel)".into()),
        category: "effort".into(),
        option_type: "select".into(),
        choices,
        default_value: default_val,
        current_value: current_val,
    }
}

fn build_steering_mode_option(
    state: Option<&PiSessionState>,
    effective: Option<&EffectiveSessionOptions>,
) -> WireOptionDescriptor {
    let default_val = Some(Value::String("one-at-a-time".into()));
    let current_val = effective
        .and_then(|e| e.steering_mode.clone())
        .or_else(|| state.and_then(|s| s.steering_mode.clone()))
        .map(Value::String)
        .or_else(|| default_val.clone());

    WireOptionDescriptor {
        id: "steering_mode".into(),
        name: "Steering Mode".into(),
        description: Some("How Pi delivers queued steering messages during a run".into()),
        category: "mode".into(),
        option_type: "select".into(),
        choices: vec![
            WireOptionChoice {
                value: "one-at-a-time".into(),
                label: "One at a time".into(),
                description: Some("Deliver one steering message per assistant turn".into()),
            },
            WireOptionChoice {
                value: "all".into(),
                label: "All at once".into(),
                description: Some("Deliver all queued steering messages together".into()),
            },
        ],
        default_value: default_val,
        current_value: current_val,
    }
}

fn build_steer_delivery_option(
    effective: Option<&EffectiveSessionOptions>,
) -> WireOptionDescriptor {
    let current = effective
        .map(|e| e.steer_delivery.as_str())
        .unwrap_or("steer");
    WireOptionDescriptor {
        id: "steer_delivery".into(),
        name: "Steer Delivery".into(),
        description: Some("RPC command used for mid-turn steer messages".into()),
        category: "other".into(),
        option_type: "select".into(),
        choices: vec![
            WireOptionChoice {
                value: "steer".into(),
                label: "Steer (interrupt after current tool)".into(),
                description: Some("Use Pi RPC `steer` to redirect before the next LLM call".into()),
            },
            WireOptionChoice {
                value: "follow_up".into(),
                label: "Follow-up (queue after run)".into(),
                description: Some("Use Pi RPC `follow_up` to run after agent finishes".into()),
            },
        ],
        default_value: Some(Value::String("steer".into())),
        current_value: Some(Value::String(current.into())),
    }
}

fn order_thinking_levels(levels: &[String]) -> Vec<String> {
    let mut ordered = Vec::with_capacity(levels.len());
    for canonical in VALID_THINKING_LEVELS {
        if levels.iter().any(|l| l == canonical) {
            ordered.push((*canonical).to_string());
        }
    }
    for extra in levels {
        if !ordered.contains(extra) {
            ordered.push(extra.clone());
        }
    }
    ordered
}

fn format_thinking_label(level: &str) -> String {
    match level {
        "off" => "Off".into(),
        "minimal" => "Minimal".into(),
        "low" => "Low".into(),
        "medium" => "Medium".into(),
        "high" => "High".into(),
        "xhigh" => "Extra High".into(),
        "max" => "Max".into(),
        other => other.into(),
    }
}

fn format_thinking_description(level: &str) -> &'static str {
    match level {
        "off" => "Disable explicit reasoning",
        "minimal" => "Minimal reasoning overhead",
        "low" => "Fast responses with light reasoning",
        "medium" => "Balanced speed and reasoning depth",
        "high" => "Deep reasoning for complex tasks",
        "xhigh" => "Extended deep reasoning when supported",
        "max" => "Maximum reasoning effort when supported",
        _ => "Custom Pi thinking level",
    }
}

fn format_model_description(m: &PiModelInfo) -> String {
    let mut parts = Vec::new();
    if let Some(ctx) = m.context_window {
        parts.push(format!("context: {ctx}"));
    }
    parts.push(format!(
        "thinking: {}",
        if m.reasoning { "yes" } else { "no" }
    ));
    let has_img = m.input.iter().any(|i| i == "image");
    parts.push(format!("images: {}", if has_img { "yes" } else { "no" }));
    parts.join(", ")
}

fn parse_compact_count(raw: &str) -> Option<u64> {
    let upper = raw.trim().to_ascii_uppercase();
    if let Some(num) = upper.strip_suffix('M') {
        let f: f64 = num.parse().ok()?;
        return Some((f * 1_000_000.0).round() as u64);
    }
    if let Some(num) = upper.strip_suffix('K') {
        let f: f64 = num.parse().ok()?;
        return Some((f * 1_000.0).round() as u64);
    }
    upper.parse::<u64>().ok()
}

fn non_empty_value(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| Value::String(trimmed.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_slash_containing_model_ids_and_parses_list_models_table() {
        let table = "\
provider     model                                    context  max-out  thinking  images
huggingface  moonshotai/Kimi-K2.7-Code                262.1K   65.5K    yes       yes
anthropic    claude-sonnet-4-6                        200K     16K      yes       yes
";
        let models = parse_list_models_output(table);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].provider, "huggingface");
        assert_eq!(models[0].id, "moonshotai/Kimi-K2.7-Code");
        assert!(models[0].reasoning);
        assert!(models[0].input.contains(&"image".to_string()));

        let resolved =
            resolve_model_target("huggingface/moonshotai/Kimi-K2.7-Code", &models, "").expect("ok");
        assert_eq!(
            resolved,
            ("huggingface".into(), "moonshotai/Kimi-K2.7-Code".into())
        );

        let bare = resolve_model_target("claude-sonnet-4-6", &models, "").expect("bare match");
        assert_eq!(bare, ("anthropic".into(), "claude-sonnet-4-6".into()));

        let fallback = resolve_model_target("custom-model", &models, "openai").expect("default");
        assert_eq!(fallback, ("openai".into(), "custom-model".into()));

        assert!(resolve_model_target("unknown-bare", &models, "").is_err());
    }

    #[test]
    fn exclusive_option_categories_are_unique_in_wire_options() {
        let models = vec![PiModelInfo {
            provider: "anthropic".into(),
            id: "claude-sonnet-4-6".into(),
            name: "Claude Sonnet 4.6".into(),
            context_window: Some(200_000),
            max_tokens: Some(16_000),
            reasoning: true,
            input: vec!["text".into(), "image".into()],
        }];
        let options = build_option_descriptors(&models, &[], None, &PluginConfig::default(), None);
        let mut counts = BTreeMap::<&str, usize>::new();
        for opt in &options {
            *counts.entry(opt.category.as_str()).or_default() += 1;
        }
        for exclusive in ["model", "effort", "mode"] {
            assert!(
                counts.get(exclusive).copied().unwrap_or(0) <= 1,
                "exclusive option category '{exclusive}' must appear at most once, got {counts:?}"
            );
        }
        assert_eq!(counts.get("model").copied(), Some(1));
        assert_eq!(counts.get("effort").copied(), Some(1));
        assert_eq!(counts.get("mode").copied(), Some(1));
        let steer_delivery = options
            .iter()
            .find(|o| o.id == "steer_delivery")
            .expect("steer_delivery option present");
        assert_eq!(steer_delivery.category, "other");
    }
}
