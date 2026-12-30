use std::collections::BTreeMap;

use serde_json::Value;
use thiserror::Error;

use crate::protocol::SessionOpenMode;

pub const DEFAULT_CLAUDE_COMMAND: &str = "claude";
pub const DEFAULT_PERMISSION_MODE: &str = "default";
pub const VALID_PERMISSION_MODES: &[&str] = &[
    "default",
    "acceptEdits",
    "bypassPermissions",
    "plan",
    "dontAsk",
    "",
];

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("unknown plugin config key '{0}'")]
    UnknownKey(String),
    #[error("invalid plugin config value for '{key}': {reason}")]
    InvalidValue { key: String, reason: String },
    #[error("resume mode requires a non-empty externalSessionId")]
    MissingResumeSessionId,
    #[error(
        "invalid permission policy '{0}' (expected manual|auto_approve|auto_approve_reads|deny_all)"
    )]
    InvalidPermissionPolicy(String),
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
            other => Err(ConfigError::InvalidPermissionPolicy(other.to_string())),
        }
    }
}

pub fn validate_live_permission_mode(mode: &str) -> Result<(), String> {
    if mode.trim().is_empty() || !VALID_PERMISSION_MODES.contains(&mode) {
        return Err(format!("unsupported permission_mode '{mode}'"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConfig {
    pub command: String,
    pub extra_args: Vec<String>,
    pub default_model: String,
    pub default_effort: String,
    pub permission_mode: String,
    pub add_dirs: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub dangerously_skip_permissions: bool,
    pub forward_subagent_text: bool,
    pub append_system_prompt: String,
    pub env: BTreeMap<String, String>,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            command: DEFAULT_CLAUDE_COMMAND.into(),
            extra_args: Vec::new(),
            default_model: String::new(),
            default_effort: String::new(),
            permission_mode: DEFAULT_PERMISSION_MODE.into(),
            add_dirs: Vec::new(),
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            dangerously_skip_permissions: false,
            forward_subagent_text: false,
            append_system_prompt: String::new(),
            env: BTreeMap::new(),
        }
    }
}

impl PluginConfig {
    pub fn from_map(map: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        Self::default().merged_with(map)
    }

    pub fn merged_with(&self, overrides: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        let mut cfg = self.clone();
        for (key, value) in overrides {
            apply_config_entry(&mut cfg, key, value)?;
        }
        if cfg.command.trim().is_empty() {
            return Err(ConfigError::InvalidValue {
                key: "command".into(),
                reason: "must not be empty".into(),
            });
        }
        if !VALID_PERMISSION_MODES.contains(&cfg.permission_mode.as_str()) {
            return Err(ConfigError::InvalidValue {
                key: "permissionMode".into(),
                reason: format!("unsupported permissionMode '{}'", cfg.permission_mode),
            });
        }
        Ok(cfg)
    }

    pub fn build_probe_args(&self) -> Vec<String> {
        let mut args = vec![
            "-p".into(),
            "--input-format".into(),
            "stream-json".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--verbose".into(),
            "--permission-prompt-tool".into(),
            "stdio".into(),
        ];
        args.extend(self.extra_args.iter().cloned());
        args
    }

    pub fn build_session_args(
        &self,
        mode: SessionOpenMode,
        external_session_id: Option<&str>,
        session_options: &BTreeMap<String, Value>,
    ) -> Result<(Vec<String>, EffectiveSessionOptions), ConfigError> {
        let mut args = vec![
            "-p".into(),
            "--input-format".into(),
            "stream-json".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--include-partial-messages".into(),
            "--verbose".into(),
            "--permission-prompt-tool".into(),
            "stdio".into(),
        ];

        if mode == SessionOpenMode::Resume {
            let sid = external_session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(ConfigError::MissingResumeSessionId)?;
            args.push("--resume".into());
            args.push(sid.to_string());
        }

        let effective = resolve_effective_options(self, session_options)?;
        if let Some(model) = &effective.model {
            args.push("--model".into());
            args.push(model.clone());
        }
        if let Some(effort) = &effective.effort {
            args.push("--effort".into());
            args.push(effort.clone());
        }
        if let Some(perm_mode) = &effective.permission_mode {
            args.push("--permission-mode".into());
            args.push(perm_mode.clone());
            if perm_mode == "bypassPermissions" && !self.dangerously_skip_permissions {
                args.push("--allow-dangerously-skip-permissions".into());
            }
        }
        append_optional_flags(self, &mut args);
        args.extend(self.extra_args.iter().cloned());

        Ok((args, effective))
    }

    pub fn merged_env(&self, session_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut merged = self.env.clone();
        merged.extend(session_env.iter().map(|(k, v)| (k.clone(), v.clone())));
        merged
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveSessionOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub output_style: Option<String>,
    pub explicit_model: Option<String>,
    pub explicit_permission_mode: Option<String>,
}

fn resolve_effective_options(
    cfg: &PluginConfig,
    session_options: &BTreeMap<String, Value>,
) -> Result<EffectiveSessionOptions, ConfigError> {
    let explicit_model = extract_optional_string(session_options, "model")?;
    let explicit_effort = extract_optional_string(session_options, "effort")?;
    let explicit_permission_mode = extract_optional_string(session_options, "permission_mode")?;
    let output_style = extract_optional_string(session_options, "output_style")?;

    if let Some(mode) = &explicit_permission_mode
        && !VALID_PERMISSION_MODES.contains(&mode.as_str())
    {
        return Err(ConfigError::InvalidValue {
            key: "permission_mode".into(),
            reason: format!("unsupported permission_mode '{mode}'"),
        });
    }

    let model = explicit_model
        .clone()
        .or_else(|| non_empty(&cfg.default_model));
    let effort = explicit_effort.or_else(|| non_empty(&cfg.default_effort));
    let permission_mode = explicit_permission_mode
        .clone()
        .or_else(|| non_empty(&cfg.permission_mode));

    Ok(EffectiveSessionOptions {
        model,
        effort,
        permission_mode,
        output_style,
        explicit_model,
        explicit_permission_mode,
    })
}

fn append_optional_flags(cfg: &PluginConfig, args: &mut Vec<String>) {
    for dir in &cfg.add_dirs {
        if !dir.trim().is_empty() {
            args.push("--add-dir".into());
            args.push(dir.clone());
        }
    }
    if !cfg.allowed_tools.is_empty() {
        args.push("--allowedTools".into());
        args.push(cfg.allowed_tools.join(","));
    }
    if !cfg.disallowed_tools.is_empty() {
        args.push("--disallowedTools".into());
        args.push(cfg.disallowed_tools.join(","));
    }
    if cfg.dangerously_skip_permissions {
        args.push("--dangerously-skip-permissions".into());
    }
    if cfg.forward_subagent_text {
        args.push("--forward-subagent-text".into());
    }
}

fn apply_config_entry(cfg: &mut PluginConfig, key: &str, value: &Value) -> Result<(), ConfigError> {
    match key {
        "command" => cfg.command = expect_string(key, value)?,
        "extraArgs" => cfg.extra_args = expect_string_array(key, value)?,
        "defaultModel" => cfg.default_model = expect_string(key, value)?,
        "defaultEffort" => cfg.default_effort = expect_string(key, value)?,
        "permissionMode" => cfg.permission_mode = expect_string(key, value)?,
        "addDirs" => cfg.add_dirs = expect_string_array(key, value)?,
        "allowedTools" => cfg.allowed_tools = expect_string_array(key, value)?,
        "disallowedTools" => cfg.disallowed_tools = expect_string_array(key, value)?,
        "dangerouslySkipPermissions" => cfg.dangerously_skip_permissions = expect_bool(key, value)?,
        "forwardSubagentText" => cfg.forward_subagent_text = expect_bool(key, value)?,
        "appendSystemPrompt" => cfg.append_system_prompt = expect_string(key, value)?,
        "env" => cfg.env = expect_string_map(key, value)?,
        other => return Err(ConfigError::UnknownKey(other.to_string())),
    }
    Ok(())
}

fn expect_string(key: &str, value: &Value) -> Result<String, ConfigError> {
    value
        .as_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| ConfigError::InvalidValue {
            key: key.into(),
            reason: "expected string".into(),
        })
}

fn expect_bool(key: &str, value: &Value) -> Result<bool, ConfigError> {
    value.as_bool().ok_or_else(|| ConfigError::InvalidValue {
        key: key.into(),
        reason: "expected boolean".into(),
    })
}

fn expect_string_array(key: &str, value: &Value) -> Result<Vec<String>, ConfigError> {
    let arr = value.as_array().ok_or_else(|| ConfigError::InvalidValue {
        key: key.into(),
        reason: "expected array of strings".into(),
    })?;
    arr.iter()
        .map(|item| {
            item.as_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| ConfigError::InvalidValue {
                    key: key.into(),
                    reason: "array elements must be strings".into(),
                })
        })
        .collect()
}

fn expect_string_map(key: &str, value: &Value) -> Result<BTreeMap<String, String>, ConfigError> {
    let obj = value.as_object().ok_or_else(|| ConfigError::InvalidValue {
        key: key.into(),
        reason: "expected object of string values".into(),
    })?;
    let mut map = BTreeMap::new();
    for (k, v) in obj {
        let s = v.as_str().ok_or_else(|| ConfigError::InvalidValue {
            key: format!("{key}.{k}"),
            reason: "environment variable value must be a string".into(),
        })?;
        map.insert(k.clone(), s.to_string());
    }
    Ok(map)
}

fn extract_optional_string(
    options: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<String>, ConfigError> {
    let Some(value) = options.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let s = value.as_str().ok_or_else(|| ConfigError::InvalidValue {
        key: key.into(),
        reason: "expected string".into(),
    })?;
    Ok(non_empty(s))
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_unknown_keys_and_invalid_permission_modes() {
        let bad_key = BTreeMap::from([("nope".into(), json!(1))]);
        assert!(matches!(
            PluginConfig::from_map(&bad_key),
            Err(ConfigError::UnknownKey(_))
        ));

        let bad_mode = BTreeMap::from([("permissionMode".into(), json!("yolo"))]);
        assert!(matches!(
            PluginConfig::from_map(&bad_mode),
            Err(ConfigError::InvalidValue { key, .. }) if key == "permissionMode"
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
            PermissionPolicy::parse("deny_all").unwrap(),
            PermissionPolicy::DenyAll
        );
        assert!(matches!(
            PermissionPolicy::parse("invalid"),
            Err(ConfigError::InvalidPermissionPolicy(_))
        ));
    }

    #[test]
    fn builds_session_args_with_resume_and_flags() {
        let cfg = PluginConfig::from_map(&BTreeMap::from([
            ("defaultModel".into(), json!("claude-sonnet-4-6")),
            ("addDirs".into(), json!(["/extra"])),
            ("allowedTools".into(), json!(["Read", "Bash"])),
            ("disallowedTools".into(), json!(["Write"])),
            ("dangerouslySkipPermissions".into(), json!(true)),
            ("forwardSubagentText".into(), json!(true)),
        ]))
        .unwrap();

        let err = cfg
            .build_session_args(SessionOpenMode::Resume, None, &BTreeMap::new())
            .unwrap_err();
        assert!(matches!(err, ConfigError::MissingResumeSessionId));

        let opts = BTreeMap::from([
            ("model".into(), json!("claude-opus-4-6")),
            ("effort".into(), json!("max")),
            ("permission_mode".into(), json!("plan")),
        ]);
        let (args, eff) = cfg
            .build_session_args(SessionOpenMode::Resume, Some("sess-9"), &opts)
            .unwrap();
        assert_eq!(eff.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(eff.effort.as_deref(), Some("max"));
        assert_eq!(eff.permission_mode.as_deref(), Some("plan"));
        assert!(args.windows(2).any(|w| w == ["--resume", "sess-9"]));
        assert!(args.windows(2).any(|w| w == ["--model", "claude-opus-4-6"]));
        assert!(args.windows(2).any(|w| w == ["--effort", "max"]));
        assert!(args.windows(2).any(|w| w == ["--permission-mode", "plan"]));
        assert!(args.windows(2).any(|w| w == ["--add-dir", "/extra"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--allowedTools", "Read,Bash"])
        );
        assert!(args.windows(2).any(|w| w == ["--disallowedTools", "Write"]));
        assert!(args.iter().any(|a| a == "--dangerously-skip-permissions"));
        assert!(args.iter().any(|a| a == "--forward-subagent-text"));
    }
}
