use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;
use thiserror::Error;

pub const DEFAULT_COMMAND: &str = "agy";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("unknown plugin config key '{key}'")]
    UnknownKey { key: String },
    #[error("invalid plugin config field '{field}': {reason}")]
    InvalidField { field: String, reason: String },
    #[error(
        "invalid permission policy '{policy}' (expected manual|auto_approve|auto|allow_all|auto_approve_reads|deny_all|deny|auto_deny)"
    )]
    InvalidPermissionPolicy { policy: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionPolicy {
    Manual,
    AutoApprove,
    AutoApproveReads,
    DenyAll,
}

impl PermissionPolicy {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim() {
            "manual" | "ask" => Ok(Self::Manual),
            "auto_approve" | "auto" | "allow_all" => Ok(Self::AutoApprove),
            "auto_approve_reads" => Ok(Self::AutoApproveReads),
            "deny_all" | "deny" | "auto_deny" => Ok(Self::DenyAll),
            other => Err(ConfigError::InvalidPermissionPolicy {
                policy: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityConfig {
    pub command: String,
    pub extra_args: Vec<String>,
    pub sandbox: bool,
    pub dangerously_skip_permissions: bool,
    pub add_dirs: Vec<String>,
    pub agent: Option<String>,
    pub app_data_dir: Option<String>,
    pub process_per_session: bool,
    pub disable_telemetry: bool,
    pub default_model: Option<String>,
    pub system_prompt_append: Option<String>,
    pub auto_review: bool,
    pub env: BTreeMap<String, String>,
}

impl Default for AntigravityConfig {
    fn default() -> Self {
        Self {
            command: DEFAULT_COMMAND.to_string(),
            extra_args: Vec::new(),
            sandbox: false,
            dangerously_skip_permissions: false,
            add_dirs: Vec::new(),
            agent: None,
            app_data_dir: None,
            process_per_session: false,
            disable_telemetry: false,
            default_model: None,
            system_prompt_append: None,
            auto_review: false,
            env: BTreeMap::new(),
        }
    }
}

impl AntigravityConfig {
    pub fn from_map(map: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        cfg.apply_map(map)?;
        Ok(cfg)
    }

    pub fn merged_with(&self, overlay: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        let mut merged = self.clone();
        merged.apply_map(overlay)?;
        Ok(merged)
    }

    fn apply_map(&mut self, map: &BTreeMap<String, Value>) -> Result<(), ConfigError> {
        for (key, value) in map {
            self.apply_entry(key, value)?;
        }
        Ok(())
    }

    fn apply_entry(&mut self, key: &str, value: &Value) -> Result<(), ConfigError> {
        match key {
            "command" => self.command = parse_required_string("command", value)?,
            "extraArgs" => self.extra_args = parse_string_array("extraArgs", value, true)?,
            "sandbox" => self.sandbox = parse_bool("sandbox", value)?,
            "dangerouslySkipPermissions" => {
                self.dangerously_skip_permissions = parse_bool("dangerouslySkipPermissions", value)?
            }
            "addDirs" => self.add_dirs = parse_string_array("addDirs", value, true)?,
            "agent" => self.agent = parse_optional_string("agent", value)?,
            "appDataDir" => self.app_data_dir = parse_optional_string("appDataDir", value)?,
            "processPerSession" => {
                self.process_per_session = parse_bool("processPerSession", value)?
            }
            "disableTelemetry" => self.disable_telemetry = parse_bool("disableTelemetry", value)?,
            "defaultModel" => self.default_model = parse_optional_string("defaultModel", value)?,
            "systemPromptAppend" => {
                self.system_prompt_append = parse_optional_string("systemPromptAppend", value)?
            }
            "autoReview" => self.auto_review = parse_bool("autoReview", value)?,
            "env" => self.env.extend(parse_string_map("env", value)?),
            other => {
                return Err(ConfigError::UnknownKey {
                    key: other.to_string(),
                });
            }
        }
        Ok(())
    }

    pub fn build_acp_args(&self, sandbox_override: Option<bool>) -> Vec<String> {
        let mut args = vec!["acp".to_string(), "--stdio".to_string()];
        if sandbox_override.unwrap_or(self.sandbox) {
            args.push("--sandbox".to_string());
        }
        if self.dangerously_skip_permissions {
            args.push("--dangerously-skip-permissions".to_string());
        }
        for dir in &self.add_dirs {
            args.push("--add-dir".to_string());
            args.push(dir.clone());
        }
        if let Some(agent) = &self.agent {
            args.push("--agent".to_string());
            args.push(agent.clone());
        }
        if let Some(app_data_dir) = &self.app_data_dir {
            args.push("--app-data-dir".to_string());
            args.push(app_data_dir.clone());
        }
        if self.process_per_session {
            args.push("--process-per-session".to_string());
        }
        if self.disable_telemetry {
            args.push("--disable-telemetry".to_string());
        }
        args.extend(self.extra_args.iter().cloned());
        args
    }
}

pub fn resolve_absolute_cwd(cwd: &str) -> Result<PathBuf, ConfigError> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::InvalidField {
            field: "cwd".into(),
            reason: "cwd must not be empty".into(),
        });
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        Ok(path)
    } else {
        std::env::current_dir()
            .map(|base| base.join(path))
            .map_err(|err| ConfigError::InvalidField {
                field: "cwd".into(),
                reason: format!("failed to resolve relative cwd '{trimmed}': {err}"),
            })
    }
}

fn parse_required_string(field: &str, value: &Value) -> Result<String, ConfigError> {
    let text = value.as_str().ok_or_else(|| ConfigError::InvalidField {
        field: field.to_string(),
        reason: "expected a string".into(),
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::InvalidField {
            field: field.to_string(),
            reason: "must not be empty".into(),
        });
    }
    Ok(trimmed.to_string())
}

fn parse_optional_string(field: &str, value: &Value) -> Result<Option<String>, ConfigError> {
    let text = value.as_str().ok_or_else(|| ConfigError::InvalidField {
        field: field.to_string(),
        reason: "expected a string".into(),
    })?;
    let trimmed = text.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
}

fn parse_bool(field: &str, value: &Value) -> Result<bool, ConfigError> {
    value.as_bool().ok_or_else(|| ConfigError::InvalidField {
        field: field.to_string(),
        reason: "expected a boolean".into(),
    })
}

fn parse_string_array(
    field: &str,
    value: &Value,
    disallow_blank: bool,
) -> Result<Vec<String>, ConfigError> {
    let arr = value.as_array().ok_or_else(|| ConfigError::InvalidField {
        field: field.to_string(),
        reason: "expected an array of strings".into(),
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(text) = item.as_str() else {
            return Err(ConfigError::InvalidField {
                field: field.to_string(),
                reason: format!("element at index {idx} must be a string"),
            });
        };
        if disallow_blank && text.trim().is_empty() {
            return Err(ConfigError::InvalidField {
                field: field.to_string(),
                reason: format!("element at index {idx} must not be empty"),
            });
        }
        out.push(text.to_string());
    }
    Ok(out)
}

fn parse_string_map(field: &str, value: &Value) -> Result<BTreeMap<String, String>, ConfigError> {
    let obj = value.as_object().ok_or_else(|| ConfigError::InvalidField {
        field: field.to_string(),
        reason: "expected a JSON object of string values".into(),
    })?;
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        let Some(s) = v.as_str() else {
            return Err(ConfigError::InvalidField {
                field: format!("{field}.{k}"),
                reason: "value must be a string".into(),
            });
        };
        out.insert(k.clone(), s.to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_full_config_merges_overlay_and_builds_acp_args() {
        let base_map = BTreeMap::from([
            ("command".into(), json!("agy")),
            (
                "extraArgs".into(),
                json!(["--include-default-customizations"]),
            ),
            ("sandbox".into(), json!(true)),
            ("dangerouslySkipPermissions".into(), json!(true)),
            ("addDirs".into(), json!(["/a", "/b"])),
            ("agent".into(), json!("planner")),
            ("appDataDir".into(), json!("/app-data")),
            ("processPerSession".into(), json!(true)),
            ("disableTelemetry".into(), json!(true)),
            ("defaultModel".into(), json!("gemini-4-neon-high")),
            ("systemPromptAppend".into(), json!("be concise")),
            ("autoReview".into(), json!(true)),
            ("env".into(), json!({"A": "1", "B": "2"})),
        ]);
        let cfg = AntigravityConfig::from_map(&base_map).unwrap();
        let args = cfg.build_acp_args(None);
        assert_eq!(
            args,
            vec![
                "acp",
                "--stdio",
                "--sandbox",
                "--dangerously-skip-permissions",
                "--add-dir",
                "/a",
                "--add-dir",
                "/b",
                "--agent",
                "planner",
                "--app-data-dir",
                "/app-data",
                "--process-per-session",
                "--disable-telemetry",
                "--include-default-customizations",
            ]
        );
        let no_sandbox = cfg.build_acp_args(Some(false));
        assert!(!no_sandbox.iter().any(|a| a == "--sandbox"));

        let merged = cfg
            .merged_with(&BTreeMap::from([
                ("env".into(), json!({"B": "override", "C": "3"})),
                ("agent".into(), json!("")),
            ]))
            .unwrap();
        assert_eq!(merged.agent, None);
        assert_eq!(merged.env["A"], "1");
        assert_eq!(merged.env["B"], "override");
        assert_eq!(merged.env["C"], "3");
    }

    #[test]
    fn rejects_unknown_keys_invalid_fields_and_bad_policies() {
        let bad_key = BTreeMap::from([("unknownFlag".into(), json!(true))]);
        assert!(matches!(
            AntigravityConfig::from_map(&bad_key),
            Err(ConfigError::UnknownKey { .. })
        ));

        let blank_cmd = BTreeMap::from([("command".into(), json!("   "))]);
        assert!(matches!(
            AntigravityConfig::from_map(&blank_cmd),
            Err(ConfigError::InvalidField { field, .. }) if field == "command"
        ));

        let bad_bool = BTreeMap::from([("sandbox".into(), json!("yes"))]);
        assert!(matches!(
            AntigravityConfig::from_map(&bad_bool),
            Err(ConfigError::InvalidField { field, .. }) if field == "sandbox"
        ));

        assert_eq!(
            PermissionPolicy::parse("auto_approve").unwrap(),
            PermissionPolicy::AutoApprove
        );
        assert_eq!(
            PermissionPolicy::parse("auto").unwrap(),
            PermissionPolicy::AutoApprove
        );
        assert_eq!(
            PermissionPolicy::parse("allow_all").unwrap(),
            PermissionPolicy::AutoApprove
        );
        assert_eq!(
            PermissionPolicy::parse("deny_all").unwrap(),
            PermissionPolicy::DenyAll
        );
        assert_eq!(
            PermissionPolicy::parse("deny").unwrap(),
            PermissionPolicy::DenyAll
        );
        assert_eq!(
            PermissionPolicy::parse("auto_deny").unwrap(),
            PermissionPolicy::DenyAll
        );
        assert_eq!(
            PermissionPolicy::parse("manual").unwrap(),
            PermissionPolicy::Manual
        );
        assert!(matches!(
            PermissionPolicy::parse("invalid_policy"),
            Err(ConfigError::InvalidPermissionPolicy { .. })
        ));
    }
}
