use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;

use crate::config::OpenCodeConfig;
use crate::process::{build_tokio_command, resolve_executable};
use crate::protocol::{WireOptionChoice, WireOptionDescriptor};

/// Bounded timeout for `opencode models` discovery probes (real provider catalog load can take ~10-15s).
pub const MODELS_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

const EFFORT_CHOICES: &[(&str, &str)] = &[
    ("default", "Default"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "XHigh"),
    ("max", "Max"),
];

const MODE_CHOICES: &[(&str, &str)] = &[("build", "Build"), ("plan", "Plan")];

pub fn parse_models_output(stdout: &str) -> Vec<WireOptionChoice> {
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((id, label)) = parse_single_model_line(trimmed) else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        choices.push(WireOptionChoice {
            value: id,
            label,
            description: None,
        });
    }
    choices
}

fn parse_single_model_line(line: &str) -> Option<(String, String)> {
    if let Some((raw_id, raw_label)) = line.split_once('\t') {
        let id = raw_id.trim();
        if id.is_empty() {
            return None;
        }
        let label = raw_label.trim();
        let display = if label.is_empty() {
            format_model_label(id)
        } else {
            label.to_string()
        };
        return Some((id.to_string(), display));
    }

    if line.contains("://") {
        return None;
    }
    let (provider, model) = line.split_once('/')?;
    let provider = provider.trim();
    let model = model.trim();
    if provider.is_empty()
        || model.is_empty()
        || provider.chars().any(char::is_whitespace)
        || line.starts_with("http") && line.contains(':')
    {
        return None;
    }
    let id = line.to_string();
    let label = format!("{provider} / {model}");
    Some((id, label))
}

fn format_model_label(id: &str) -> String {
    match id.split_once('/') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
            format!("{provider} / {model}")
        }
        _ => id.to_string(),
    }
}

pub fn build_baseline_options(
    model_choices: Vec<WireOptionChoice>,
    cfg: &OpenCodeConfig,
) -> Vec<WireOptionDescriptor> {
    let default_model = cfg
        .default_model
        .as_ref()
        .map(|model| Value::String(model.clone()));
    let default_agent = cfg
        .default_agent
        .as_ref()
        .map(|agent| Value::String(agent.clone()));

    vec![
        WireOptionDescriptor {
            id: "model".into(),
            name: "Model".into(),
            description: Some("OpenCode model ID (provider/model)".into()),
            category: "model".into(),
            option_type: "select".into(),
            choices: model_choices,
            default_value: default_model.clone(),
            current_value: default_model,
        },
        WireOptionDescriptor {
            id: "effort".into(),
            name: "Effort".into(),
            description: Some("Reasoning effort level".into()),
            category: "effort".into(),
            option_type: "select".into(),
            choices: static_choices(EFFORT_CHOICES),
            default_value: None,
            current_value: None,
        },
        WireOptionDescriptor {
            id: "mode".into(),
            name: "Session Mode".into(),
            description: Some("OpenCode primary agent / execution mode".into()),
            category: "mode".into(),
            option_type: "select".into(),
            choices: static_choices(MODE_CHOICES),
            default_value: default_agent.clone(),
            current_value: default_agent,
        },
    ]
}

pub async fn probe_models_and_options(
    cfg: &OpenCodeConfig,
    cwd: Option<&Path>,
) -> Result<Vec<WireOptionDescriptor>, String> {
    let resolved = resolve_executable(&cfg.command)?;
    let args = cfg.build_models_args();
    let mut cmd = build_tokio_command(&resolved, &args, cwd, &cfg.env);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn '{} models': {err}", resolved.display()))?;

    let output = tokio::time::timeout(MODELS_PROBE_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "timed out probing '{} models' after {}s",
                resolved.display(),
                MODELS_PROBE_TIMEOUT.as_secs()
            )
        })?
        .map_err(|err| format!("failed waiting for '{} models': {err}", resolved.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!(
            "'{} models' exited with {}{}",
            resolved.display(),
            output.status,
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let model_choices = parse_models_output(&stdout);
    Ok(build_baseline_options(model_choices, cfg))
}

fn static_choices(items: &[(&str, &str)]) -> Vec<WireOptionChoice> {
    items
        .iter()
        .map(|(value, label)| WireOptionChoice {
            value: (*value).to_string(),
            label: (*label).to_string(),
            description: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_opencode_provider_model_lines_and_optional_tabs() {
        let raw = concat!(
            "\n",
            "# comment line\n",
            "Loading models...\r\n",
            "Connected to http://127.0.0.1:4096\n",
            "50d/gpt-5.4\r\n",
            "50d/gpt-5.4\n",
            "commandcode/deepseek/deepseek-v4.1-flash\n",
            "buoluo/(反重力)gemini-3.7-flash\n",
            "custom/model-a\tCustom Model A\n",
        );
        let choices = parse_models_output(raw);
        assert_eq!(choices.len(), 4);
        assert_eq!(choices[0].value, "50d/gpt-5.4");
        assert_eq!(choices[0].label, "50d / gpt-5.4");
        assert_eq!(choices[1].value, "commandcode/deepseek/deepseek-v4.1-flash");
        assert_eq!(
            choices[1].label,
            "commandcode / deepseek/deepseek-v4.1-flash"
        );
        assert_eq!(choices[2].value, "buoluo/(反重力)gemini-3.7-flash");
        assert_eq!(choices[2].label, "buoluo / (反重力)gemini-3.7-flash");
        assert_eq!(choices[3].value, "custom/model-a");
        assert_eq!(choices[3].label, "Custom Model A");
    }

    #[test]
    fn builds_baseline_options_with_default_model_and_agent() {
        assert!(parse_models_output("  \n# none\n").is_empty());

        let cfg = OpenCodeConfig {
            default_model: Some("anthropic/claude-sonnet-4-6".into()),
            default_agent: Some("plan".into()),
            ..OpenCodeConfig::default()
        };
        let opts = build_baseline_options(Vec::new(), &cfg);
        let ids: Vec<&str> = opts.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, vec!["model", "effort", "mode"]);
        assert_eq!(
            opts[0].default_value,
            Some(json!("anthropic/claude-sonnet-4-6"))
        );
        assert_eq!(opts[2].default_value, Some(json!("plan")));
    }
}
