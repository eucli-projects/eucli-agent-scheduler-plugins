use std::collections::BTreeMap;

use serde_json::{Map, Value};
use thiserror::Error;

pub const DEFAULT_CODEX_COMMAND: &str = "codex";
pub const ALLOWED_APPROVAL_POLICIES: &[&str] =
    &["untrusted", "on-failure", "on-request", "never", ""];
pub const ALLOWED_SANDBOX_MODES: &[&str] =
    &["read-only", "workspace-write", "danger-full-access", ""];

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("unknown plugin config key '{0}'")]
    UnknownKey(String),
    #[error("invalid plugin config field '{field}': {reason}")]
    InvalidField { field: String, reason: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginConfig {
    pub command: String,
    pub extra_args: Vec<String>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub approval_policy: Option<String>,
    pub sandbox_mode: Option<String>,
    pub config_overrides: Map<String, Value>,
    pub env: BTreeMap<String, String>,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            command: DEFAULT_CODEX_COMMAND.to_string(),
            extra_args: Vec::new(),
            default_model: None,
            default_effort: None,
            approval_policy: Some("on-request".to_string()),
            sandbox_mode: Some("workspace-write".to_string()),
            config_overrides: Map::new(),
            env: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionLaunchOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub approval_policy: Option<String>,
    pub sandbox_mode: Option<String>,
    pub config_overrides: Map<String, Value>,
}

impl PluginConfig {
    pub fn from_map(raw: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        cfg.apply_map(raw)?;
        Ok(cfg)
    }

    pub fn merged_with(&self, overrides: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        let mut cfg = self.clone();
        cfg.apply_map(overrides)?;
        Ok(cfg)
    }

    pub fn resolve_session_options(
        &self,
        session_options: &BTreeMap<String, Value>,
        permission_policy: &str,
    ) -> Result<SessionLaunchOptions, ConfigError> {
        let model = optional_option_string(session_options, "model")?
            .or_else(|| self.default_model.clone());
        let effort = optional_option_string(session_options, "effort")?
            .or_else(|| self.default_effort.clone());

        let explicit_approval = optional_option_string(session_options, "approval_policy")?;
        let approval_policy = match explicit_approval {
            Some(val) => {
                validate_enum("approval_policy", &val, ALLOWED_APPROVAL_POLICIES)?;
                Some(val)
            }
            None => map_permission_policy_to_approval(permission_policy)
                .map(str::to_string)
                .or_else(|| self.approval_policy.clone()),
        };

        let explicit_sandbox = optional_option_string(session_options, "sandbox")?;
        let sandbox_mode = match explicit_sandbox {
            Some(val) => {
                validate_enum("sandbox", &val, ALLOWED_SANDBOX_MODES)?;
                Some(val)
            }
            None => self.sandbox_mode.clone(),
        };

        Ok(SessionLaunchOptions {
            model,
            effort,
            approval_policy,
            sandbox_mode,
            config_overrides: self.config_overrides.clone(),
        })
    }

    fn apply_map(&mut self, raw: &BTreeMap<String, Value>) -> Result<(), ConfigError> {
        for (key, value) in raw {
            match key.as_str() {
                "command" => self.command = parse_non_empty_string(key, value)?,
                "extraArgs" => self.extra_args = parse_string_vec(key, value)?,
                "defaultModel" => self.default_model = parse_optional_non_empty(key, value)?,
                "defaultEffort" => self.default_effort = parse_optional_non_empty(key, value)?,
                "approvalPolicy" => {
                    let s = parse_string(key, value)?;
                    validate_enum(key, s, ALLOWED_APPROVAL_POLICIES)?;
                    self.approval_policy = non_empty_owned(s);
                }
                "sandboxMode" => {
                    let s = parse_string(key, value)?;
                    validate_enum(key, s, ALLOWED_SANDBOX_MODES)?;
                    self.sandbox_mode = non_empty_owned(s);
                }
                "configOverrides" => self.config_overrides = parse_object(key, value)?,
                "env" => self.env = parse_string_map(key, value)?,
                other => return Err(ConfigError::UnknownKey(other.to_string())),
            }
        }
        Ok(())
    }
}

pub fn map_permission_policy_to_approval(policy: &str) -> Option<&'static str> {
    match policy.trim().to_ascii_lowercase().as_str() {
        "auto_approve" | "auto" | "allow_all" => Some("never"),
        "manual" | "ask" | "auto_approve_reads" | "auto_deny" | "deny_all" | "deny" => {
            Some("on-request")
        }
        _ => None,
    }
}

pub fn validate_permission_policy(policy: &str) -> Result<String, String> {
    let normalized = policy.trim().to_ascii_lowercase();
    if map_permission_policy_to_approval(&normalized).is_none() {
        return Err(format!(
            "invalid permission policy '{policy}' (expected manual|auto_approve|auto_approve_reads|deny_all)"
        ));
    }
    Ok(normalized)
}

pub fn validate_live_approval_policy(value: &str) -> Result<(), String> {
    if value.trim().is_empty() || !ALLOWED_APPROVAL_POLICIES.contains(&value) {
        return Err(format!("unsupported approval_policy '{value}'"));
    }
    Ok(())
}

pub fn validate_live_sandbox_mode(value: &str) -> Result<(), String> {
    if value.trim().is_empty() || !ALLOWED_SANDBOX_MODES.contains(&value) {
        return Err(format!("unsupported sandbox mode '{value}'"));
    }
    Ok(())
}

fn non_empty_owned(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_string<'a>(field: &str, value: &'a Value) -> Result<&'a str, ConfigError> {
    value.as_str().ok_or_else(|| ConfigError::InvalidField {
        field: field.to_string(),
        reason: "expected a string".to_string(),
    })
}

fn parse_non_empty_string(field: &str, value: &Value) -> Result<String, ConfigError> {
    let raw = parse_string(field, value)?;
    non_empty_owned(raw).ok_or_else(|| ConfigError::InvalidField {
        field: field.to_string(),
        reason: "must not be empty".to_string(),
    })
}

fn parse_optional_non_empty(field: &str, value: &Value) -> Result<Option<String>, ConfigError> {
    Ok(non_empty_owned(parse_string(field, value)?))
}

fn validate_enum(field: &str, value: &str, allowed: &[&str]) -> Result<(), ConfigError> {
    if allowed.contains(&value) {
        return Ok(());
    }
    Err(ConfigError::InvalidField {
        field: field.to_string(),
        reason: format!("unsupported value '{value}'"),
    })
}

fn parse_string_vec(field: &str, value: &Value) -> Result<Vec<String>, ConfigError> {
    let arr = value.as_array().ok_or_else(|| ConfigError::InvalidField {
        field: field.to_string(),
        reason: "expected an array of strings".to_string(),
    })?;
    arr.iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| ConfigError::InvalidField {
                    field: field.to_string(),
                    reason: "array elements must be strings".to_string(),
                })
        })
        .collect()
}

fn parse_object(field: &str, value: &Value) -> Result<Map<String, Value>, ConfigError> {
    value
        .as_object()
        .cloned()
        .ok_or_else(|| ConfigError::InvalidField {
            field: field.to_string(),
            reason: "expected a JSON object".to_string(),
        })
}

fn parse_string_map(field: &str, value: &Value) -> Result<BTreeMap<String, String>, ConfigError> {
    let obj = parse_object(field, value)?;
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        let s = v.as_str().ok_or_else(|| ConfigError::InvalidField {
            field: format!("{field}.{k}"),
            reason: "environment variable value must be a string".to_string(),
        })?;
        out.insert(k, s.to_string());
    }
    Ok(out)
}

fn optional_option_string(
    options: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<String>, ConfigError> {
    let Some(val) = options.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    parse_optional_non_empty(key, val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_valid_config_and_rejects_unknown_or_bad_enum() {
        let mut raw = BTreeMap::new();
        raw.insert("command".into(), json!("codex"));
        raw.insert("extraArgs".into(), json!(["--strict-config"]));
        raw.insert("defaultModel".into(), json!("gpt-5.3-codex"));
        raw.insert("defaultEffort".into(), json!("high"));
        raw.insert("approvalPolicy".into(), json!("on-request"));
        raw.insert("sandboxMode".into(), json!("workspace-write"));
        raw.insert(
            "configOverrides".into(),
            json!({"features.web_search": true}),
        );
        raw.insert("env".into(), json!({"CODEX_LOG": "info"}));

        let cfg = PluginConfig::from_map(&raw).expect("valid config");
        assert_eq!(cfg.command, "codex");
        assert_eq!(cfg.extra_args, vec!["--strict-config"]);
        assert_eq!(cfg.default_model.as_deref(), Some("gpt-5.3-codex"));
        assert_eq!(cfg.default_effort.as_deref(), Some("high"));
        assert_eq!(cfg.approval_policy.as_deref(), Some("on-request"));
        assert_eq!(cfg.sandbox_mode.as_deref(), Some("workspace-write"));
        assert_eq!(
            cfg.config_overrides.get("features.web_search"),
            Some(&json!(true))
        );
        assert_eq!(cfg.env.get("CODEX_LOG").map(String::as_str), Some("info"));

        let bad_key = BTreeMap::from([("nope".into(), json!(1))]);
        assert!(matches!(
            PluginConfig::from_map(&bad_key),
            Err(ConfigError::UnknownKey(k)) if k == "nope"
        ));

        let bad_policy = BTreeMap::from([("approvalPolicy".into(), json!("invalid"))]);
        assert!(matches!(
            PluginConfig::from_map(&bad_policy),
            Err(ConfigError::InvalidField { field, .. }) if field == "approvalPolicy"
        ));
    }

    #[test]
    fn permission_policy_maps_to_approval_policy_unless_explicit_option_overrides() {
        let cfg = PluginConfig::default();

        let auto = cfg
            .resolve_session_options(&BTreeMap::new(), "auto_approve")
            .expect("auto");
        assert_eq!(auto.approval_policy.as_deref(), Some("never"));

        let auto_short = cfg
            .resolve_session_options(&BTreeMap::new(), "auto")
            .expect("auto short");
        assert_eq!(auto_short.approval_policy.as_deref(), Some("never"));

        let manual = cfg
            .resolve_session_options(&BTreeMap::new(), "manual")
            .expect("manual");
        assert_eq!(manual.approval_policy.as_deref(), Some("on-request"));

        let explicit = cfg
            .resolve_session_options(
                &BTreeMap::from([
                    ("approval_policy".into(), json!("untrusted")),
                    ("sandbox".into(), json!("read-only")),
                    ("model".into(), json!("o3")),
                    ("effort".into(), json!("xhigh")),
                ]),
                "auto_approve",
            )
            .expect("explicit override");
        assert_eq!(explicit.approval_policy.as_deref(), Some("untrusted"));
        assert_eq!(explicit.sandbox_mode.as_deref(), Some("read-only"));
        assert_eq!(explicit.model.as_deref(), Some("o3"));
        assert_eq!(explicit.effort.as_deref(), Some("xhigh"));
    }
}
