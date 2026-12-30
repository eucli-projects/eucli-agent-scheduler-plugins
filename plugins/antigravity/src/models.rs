use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;

use crate::config::AntigravityConfig;
use crate::process::{build_tokio_command, resolve_executable};
use crate::protocol::{WireOptionChoice, WireOptionDescriptor};

/// Bounded timeout for fast `<command> models` discovery probes.
pub const MODELS_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

const EFFORT_CHOICES: &[(&str, &str)] = &[
    ("none", "None"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "XHigh"),
    ("max", "Max"),
];

const MODE_CHOICES: &[(&str, &str)] = &[
    ("default", "Default"),
    ("accept-edits", "Accept Edits"),
    ("auto", "Auto"),
    ("plan", "Plan"),
];

pub fn parse_models_output(stdout: &str) -> Vec<WireOptionChoice> {
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((raw_id, raw_label)) = line.split_once('\t') else {
            continue;
        };
        let id = raw_id.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let label = raw_label.trim();
        let display = if label.is_empty() { id } else { label };
        choices.push(WireOptionChoice {
            value: id.to_string(),
            label: display.to_string(),
            description: None,
        });
    }
    choices
}

pub fn build_baseline_options(
    model_choices: Vec<WireOptionChoice>,
    cfg: &AntigravityConfig,
) -> Vec<WireOptionDescriptor> {
    let default_model = cfg
        .default_model
        .as_ref()
        .map(|model| Value::String(model.clone()));

    vec![
        WireOptionDescriptor {
            id: "model".into(),
            name: "Model".into(),
            description: Some("Antigravity model ID".into()),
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
            name: "Mode".into(),
            description: Some("Antigravity session execution mode".into()),
            category: "mode".into(),
            option_type: "select".into(),
            choices: static_choices(MODE_CHOICES),
            default_value: None,
            current_value: None,
        },
        WireOptionDescriptor {
            id: "sandbox".into(),
            name: "Sandbox".into(),
            description: Some("Run Antigravity with --sandbox terminal restrictions".into()),
            category: "other".into(),
            option_type: "boolean".into(),
            choices: Vec::new(),
            default_value: Some(Value::Bool(cfg.sandbox)),
            current_value: Some(Value::Bool(cfg.sandbox)),
        },
        WireOptionDescriptor {
            id: "auto_review".into(),
            name: "Auto Review".into(),
            description: Some("Enable Antigravity automatic review via _meta.antigravity".into()),
            category: "other".into(),
            option_type: "boolean".into(),
            choices: Vec::new(),
            default_value: Some(Value::Bool(cfg.auto_review)),
            current_value: Some(Value::Bool(cfg.auto_review)),
        },
    ]
}

pub async fn probe_models_and_options(
    cfg: &AntigravityConfig,
    cwd: Option<&Path>,
) -> Result<Vec<WireOptionDescriptor>, String> {
    let resolved = resolve_executable(&cfg.command)?;
    let args = vec!["models".to_string()];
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
    fn parses_tab_separated_models_skipping_comments_blanks_and_banners() {
        let raw = "\n# comment line\nFetching available models...\r\ngemini-4-neon-high\tGemini 4 Neon (High)\r\ngemini-4-neon-high\tDuplicate Should Skip\ngemini-4-carbon-medium\tGemini 4 Carbon (Medium)\nonly-id\t\n";
        let choices = parse_models_output(raw);
        assert_eq!(choices.len(), 3);
        assert_eq!(choices[0].value, "gemini-4-neon-high");
        assert_eq!(choices[0].label, "Gemini 4 Neon (High)");
        assert_eq!(choices[1].value, "gemini-4-carbon-medium");
        assert_eq!(choices[1].label, "Gemini 4 Carbon (Medium)");
        assert_eq!(choices[2].value, "only-id");
        assert_eq!(choices[2].label, "only-id");
    }

    #[test]
    fn handles_empty_models_output_and_builds_baseline_options() {
        assert!(parse_models_output("   \n# only comment\n").is_empty());

        let cfg = AntigravityConfig {
            default_model: Some("gemini-4-neon-high".into()),
            sandbox: true,
            auto_review: true,
            ..AntigravityConfig::default()
        };
        let opts = build_baseline_options(Vec::new(), &cfg);
        let ids: Vec<&str> = opts.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["model", "effort", "mode", "sandbox", "auto_review"]
        );
        assert_eq!(opts[0].default_value, Some(json!("gemini-4-neon-high")));
        assert_eq!(opts[1].choices.len(), 6);
        assert_eq!(opts[2].choices.len(), 4);
        assert_eq!(opts[2].choices[0].value, "default");
        assert_eq!(opts[2].choices[0].label, "Default");
        assert_eq!(opts[3].default_value, Some(json!(true)));
        assert_eq!(opts[4].default_value, Some(json!(true)));
    }
}
