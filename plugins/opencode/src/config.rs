use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;
use thiserror::Error;

pub const DEFAULT_COMMAND: &str = "opencode";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("unknown plugin config key '{key}'")]
    UnknownKey { key: String },
    #[error("invalid plugin config field '{field}': {reason}")]
    InvalidField { field: String, reason: String },
    #[error(
        "invalid permission policy '{policy}' (expected manual|auto_approve|auto|allow_all|auto_approve_reads|auto_deny|deny_all|deny)"
    )]
    InvalidPermissionPolicy { policy: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionPolicy {
    Manual,
    AutoApprove,
    AutoApproveReads,
    AutoDeny,
}

impl PermissionPolicy {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim() {
            "manual" | "ask" => Ok(Self::Manual),
            "auto_approve" | "auto" | "allow_all" => Ok(Self::AutoApprove),
            "auto_approve_reads" => Ok(Self::AutoApproveReads),
            "auto_deny" | "deny_all" | "deny" => Ok(Self::AutoDeny),
            other => Err(ConfigError::InvalidPermissionPolicy {
                policy: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeConfig {
    pub command: String,
    pub args: Vec<String>,
    pub standalone: bool,
    pub server_url: Option<String>,
    pub default_model: Option<String>,
    pub default_agent: Option<String>,
    pub env: BTreeMap<String, String>,
}

impl Default for OpenCodeConfig {
    fn default() -> Self {
        Self {
            command: DEFAULT_COMMAND.to_string(),
            args: Vec::new(),
            standalone: false,
            server_url: None,
            default_model: None,
            default_agent: None,
            env: BTreeMap::new(),
        }
    }
}

impl OpenCodeConfig {
    pub fn from_map(map: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        cfg.apply_map(map)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn merged_with(&self, overlay: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        let mut merged = self.clone();
        merged.apply_map(overlay)?;
        merged.validate()?;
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
            "args" => self.args = parse_string_array("args", value)?,
            "standalone" => self.standalone = parse_bool("standalone", value)?,
            "serverUrl" => self.server_url = parse_optional_string("serverUrl", value)?,
            "defaultModel" => self.default_model = parse_optional_string("defaultModel", value)?,
            "defaultAgent" => self.default_agent = parse_optional_string("defaultAgent", value)?,
            "env" => self.env.extend(parse_string_map("env", value)?),
            other => {
                return Err(ConfigError::UnknownKey {
                    key: other.to_string(),
                });
            }
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.standalone && self.server_url.is_some() {
            return Err(ConfigError::InvalidField {
                field: "standalone".into(),
                reason: "standalone and serverUrl cannot be combined".into(),
            });
        }
        Ok(())
    }

    /// Build arguments for `opencode acp`.
    /// Note: real `opencode acp` (v2.6.7) runs standalone over stdio and rejects `--standalone`/`--server`.
    pub fn build_acp_args(&self) -> Vec<String> {
        let mut args = Vec::with_capacity(1 + self.args.len());
        args.push("acp".to_string());
        args.extend(self.args.iter().cloned());
        args
    }

    /// Build arguments for `opencode models`, forwarding `--standalone` or `--server <url>`.
    pub fn build_models_args(&self) -> Vec<String> {
        let mut args = vec!["models".to_string()];
        if self.standalone {
            args.push("--standalone".to_string());
        } else if let Some(url) = &self.server_url {
            args.push("--server".to_string());
            args.push(url.clone());
        }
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

fn parse_string_array(field: &str, value: &Value) -> Result<Vec<String>, ConfigError> {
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
        if text.trim().is_empty() {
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
    fn parses_config_merges_overlay_and_builds_args() {
        let base_map = BTreeMap::from([
            ("command".into(), json!("opencode")),
            ("args".into(), json!(["--log-level", "warn"])),
            ("standalone".into(), json!(true)),
            ("serverUrl".into(), json!("")),
            ("defaultModel".into(), json!("anthropic/claude-sonnet-4-6")),
            ("defaultAgent".into(), json!("build")),
            ("env".into(), json!({"A": "1", "B": "2"})),
        ]);
        let cfg = OpenCodeConfig::from_map(&base_map).unwrap();
        assert_eq!(cfg.build_acp_args(), vec!["acp", "--log-level", "warn"]);
        assert_eq!(cfg.build_models_args(), vec!["models", "--standalone"]);

        let merged = cfg
            .merged_with(&BTreeMap::from([
                ("standalone".into(), json!(false)),
                ("serverUrl".into(), json!("http://127.0.0.1:4096")),
                ("defaultAgent".into(), json!("")),
                ("env".into(), json!({"B": "override", "C": "3"})),
            ]))
            .unwrap();
        assert_eq!(merged.default_agent, None);
        assert_eq!(
            merged.build_models_args(),
            vec!["models", "--server", "http://127.0.0.1:4096"]
        );
        assert_eq!(merged.env["A"], "1");
        assert_eq!(merged.env["B"], "override");
        assert_eq!(merged.env["C"], "3");
    }

    #[test]
    fn rejects_conflicting_standalone_and_server_url_unknown_keys_and_bad_policies() {
        let conflict = BTreeMap::from([
            ("standalone".into(), json!(true)),
            ("serverUrl".into(), json!("http://127.0.0.1:4096")),
        ]);
        assert!(matches!(
            OpenCodeConfig::from_map(&conflict),
            Err(ConfigError::InvalidField { field, .. }) if field == "standalone"
        ));

        let unknown = BTreeMap::from([("unsupportedKey".into(), json!(true))]);
        assert!(matches!(
            OpenCodeConfig::from_map(&unknown),
            Err(ConfigError::UnknownKey { .. })
        ));

        let blank_cmd = BTreeMap::from([("command".into(), json!("   "))]);
        assert!(matches!(
            OpenCodeConfig::from_map(&blank_cmd),
            Err(ConfigError::InvalidField { field, .. }) if field == "command"
        ));

        assert_eq!(
            PermissionPolicy::parse("manual").unwrap(),
            PermissionPolicy::Manual
        );
        assert_eq!(
            PermissionPolicy::parse("auto_approve").unwrap(),
            PermissionPolicy::AutoApprove
        );
        assert_eq!(
            PermissionPolicy::parse("auto_approve_reads").unwrap(),
            PermissionPolicy::AutoApproveReads
        );
        assert_eq!(
            PermissionPolicy::parse("auto_deny").unwrap(),
            PermissionPolicy::AutoDeny
        );
        assert_eq!(
            PermissionPolicy::parse("deny_all").unwrap(),
            PermissionPolicy::AutoDeny
        );
        assert!(matches!(
            PermissionPolicy::parse("invalid_policy"),
            Err(ConfigError::InvalidPermissionPolicy { .. })
        ));
    }
}
