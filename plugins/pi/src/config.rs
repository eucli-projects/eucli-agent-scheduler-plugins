use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use crate::migration::managed_sessions_dir;
use crate::protocol::SessionOpenMode;

pub const DEFAULT_PI_COMMAND: &str = "pi";
pub const VALID_THINKING_LEVELS: &[&str] =
    &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
pub const VALID_STEERING_MODES: &[&str] = &["one-at-a-time", "all"];
pub const VALID_STEER_DELIVERIES: &[&str] = &["steer", "follow_up"];

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("unknown plugin config key '{0}'")]
    UnknownKey(String),
    #[error("invalid plugin config value for '{key}': {reason}")]
    InvalidValue { key: String, reason: String },
    #[error("resume mode requires a non-empty externalSessionId")]
    MissingResumeSessionId,
    #[error("cannot resume session when sessionStorageMode is 'ephemeral'")]
    ResumeNotAllowedInEphemeralMode,
    #[error(
        "managed session storage requires either plugin config 'sessionDir' or host 'dataDirectory'"
    )]
    MissingManagedSessionRoot,
    #[error("failed to create managed session directory '{path}': {source}")]
    CreateSessionDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "invalid permission policy '{0}' (expected manual|auto_approve|auto_approve_reads|deny_all)"
    )]
    InvalidPermissionPolicy(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionStorageMode {
    #[default]
    Managed,
    Default,
    Ephemeral,
}

impl SessionStorageMode {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim() {
            "managed" => Ok(Self::Managed),
            "default" => Ok(Self::Default),
            "ephemeral" => Ok(Self::Ephemeral),
            other => Err(ConfigError::InvalidValue {
                key: "sessionStorageMode".into(),
                reason: format!(
                    "unsupported sessionStorageMode '{other}' (expected managed|default|ephemeral)"
                ),
            }),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::Default => "default",
            Self::Ephemeral => "ephemeral",
        }
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SteerDelivery {
    #[default]
    Steer,
    FollowUp,
}

impl SteerDelivery {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "steer" => Ok(Self::Steer),
            "follow_up" | "followUp" => Ok(Self::FollowUp),
            other => Err(format!(
                "unsupported steer_delivery '{other}' (expected steer|follow_up)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::FollowUp => "follow_up",
        }
    }
}

pub fn validate_thinking_level(level: &str) -> Result<(), String> {
    if VALID_THINKING_LEVELS.contains(&level) {
        Ok(())
    } else {
        Err(format!(
            "unsupported thinking/effort level '{level}' (expected one of {})",
            VALID_THINKING_LEVELS.join(", ")
        ))
    }
}

pub fn validate_steering_mode(mode: &str) -> Result<(), String> {
    if VALID_STEERING_MODES.contains(&mode) {
        Ok(())
    } else {
        Err(format!(
            "unsupported steering_mode '{mode}' (expected one-at-a-time|all)"
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConfig {
    pub command: String,
    pub args: Vec<String>,
    pub agent_dir: String,
    pub session_storage_mode: SessionStorageMode,
    pub session_dir: String,
    pub default_provider: String,
    pub default_model: String,
    pub default_thinking: String,
    pub tools: Vec<String>,
    pub exclude_tools: Vec<String>,
    pub no_extensions: bool,
    pub no_skills: bool,
    pub env: BTreeMap<String, String>,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            command: DEFAULT_PI_COMMAND.into(),
            args: Vec::new(),
            agent_dir: String::new(),
            session_storage_mode: SessionStorageMode::Managed,
            session_dir: String::new(),
            default_provider: String::new(),
            default_model: String::new(),
            default_thinking: String::new(),
            tools: Vec::new(),
            exclude_tools: Vec::new(),
            no_extensions: false,
            no_skills: false,
            env: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveSessionOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub steering_mode: Option<String>,
    pub steer_delivery: SteerDelivery,
    pub managed_session_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLaunchPlan {
    pub cli_args: Vec<String>,
    pub effective: EffectiveSessionOptions,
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
        if !cfg.default_thinking.is_empty()
            && !VALID_THINKING_LEVELS.contains(&cfg.default_thinking.as_str())
        {
            return Err(ConfigError::InvalidValue {
                key: "defaultThinking".into(),
                reason: format!(
                    "unsupported defaultThinking '{}' (expected one of {})",
                    cfg.default_thinking,
                    VALID_THINKING_LEVELS.join(", ")
                ),
            });
        }
        Ok(cfg)
    }

    /// Build lightweight RPC probe arguments (`--mode rpc --no-session ...`) that avoid
    /// loading heavy extensions/themes/skills while preserving `agentDir` and user args.
    pub fn build_rpc_probe_args(&self) -> Vec<String> {
        let mut args = vec!["--mode".into(), "rpc".into(), "--no-session".into()];
        if !self.agent_dir.trim().is_empty() {
            args.push("--agent-dir".into());
            args.push(self.agent_dir.clone());
        }
        for flag in [
            "--no-extensions",
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--offline",
        ] {
            if !self.args.iter().any(|existing| existing == flag) {
                args.push(flag.into());
            }
        }
        args.extend(self.args.iter().cloned());
        args
    }

    /// Build CLI arguments for fallback `pi --list-models` discovery.
    pub fn build_list_models_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if !self.agent_dir.trim().is_empty() {
            args.push("--agent-dir".into());
            args.push(self.agent_dir.clone());
        }
        args.push("--list-models".into());
        args
    }

    /// Build launch arguments and resolve managed session file placement for a session open.
    pub fn build_session_launch(
        &self,
        session_id: &str,
        mode: SessionOpenMode,
        external_session_id: Option<&str>,
        data_directory: Option<&Path>,
        session_options: &BTreeMap<String, Value>,
    ) -> Result<SessionLaunchPlan, ConfigError> {
        let mut args = vec!["--mode".into(), "rpc".into()];
        let managed_file = self.append_session_storage_args(
            session_id,
            mode,
            external_session_id,
            data_directory,
            &mut args,
        )?;

        if !self.agent_dir.trim().is_empty() {
            args.push("--agent-dir".into());
            args.push(self.agent_dir.clone());
        }

        let mut effective = resolve_effective_options(self, session_options)?;
        effective.managed_session_file = managed_file;

        append_model_and_thinking_args(self, &effective, &mut args);
        append_tool_and_resource_args(self, &mut args);
        args.extend(self.args.iter().cloned());

        Ok(SessionLaunchPlan {
            cli_args: args,
            effective,
        })
    }

    fn append_session_storage_args(
        &self,
        session_id: &str,
        mode: SessionOpenMode,
        external_session_id: Option<&str>,
        data_directory: Option<&Path>,
        args: &mut Vec<String>,
    ) -> Result<Option<PathBuf>, ConfigError> {
        match self.session_storage_mode {
            SessionStorageMode::Ephemeral => {
                if mode == SessionOpenMode::Resume {
                    return Err(ConfigError::ResumeNotAllowedInEphemeralMode);
                }
                args.push("--no-session".into());
                Ok(None)
            }
            SessionStorageMode::Default => {
                if !self.session_dir.trim().is_empty() {
                    args.push("--session-dir".into());
                    args.push(self.session_dir.clone());
                }
                if mode == SessionOpenMode::Resume {
                    let ext = require_external_session_id(external_session_id)?;
                    args.push("--session".into());
                    args.push(ext.to_string());
                }
                Ok(None)
            }
            SessionStorageMode::Managed => self.append_managed_storage_args(
                session_id,
                mode,
                external_session_id,
                data_directory,
                args,
            ),
        }
    }

    fn append_managed_storage_args(
        &self,
        session_id: &str,
        mode: SessionOpenMode,
        external_session_id: Option<&str>,
        data_directory: Option<&Path>,
        args: &mut Vec<String>,
    ) -> Result<Option<PathBuf>, ConfigError> {
        let root_dir = self.resolve_managed_root_dir(data_directory);
        match mode {
            SessionOpenMode::New => {
                let dir = root_dir.ok_or(ConfigError::MissingManagedSessionRoot)?;
                fs::create_dir_all(&dir).map_err(|source| ConfigError::CreateSessionDir {
                    path: dir.clone(),
                    source,
                })?;
                let file_name = format!(
                    "{}-{}.jsonl",
                    sanitize_filename_part(session_id),
                    Uuid::new_v4()
                );
                let file_path = dir.join(file_name);
                args.push("--session".into());
                args.push(file_path.to_string_lossy().into_owned());
                Ok(Some(file_path))
            }
            SessionOpenMode::Resume => {
                let ext = require_external_session_id(external_session_id)?;
                let target_path = resolve_managed_resume_target(ext, root_dir.as_deref());
                if let Some(dir) = &root_dir
                    && !is_path_like_session_ref(ext)
                {
                    args.push("--session-dir".into());
                    args.push(dir.to_string_lossy().into_owned());
                }
                args.push("--session".into());
                args.push(target_path.to_string_lossy().into_owned());
                Ok(Some(target_path))
            }
        }
    }

    pub fn resolve_managed_root_dir(&self, data_directory: Option<&Path>) -> Option<PathBuf> {
        if !self.session_dir.trim().is_empty() {
            return Some(PathBuf::from(self.session_dir.trim()));
        }
        data_directory
            .filter(|p| !p.as_os_str().is_empty())
            .map(managed_sessions_dir)
    }

    pub fn merged_env(&self, session_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut merged = self.env.clone();
        merged.extend(session_env.iter().map(|(k, v)| (k.clone(), v.clone())));
        merged
    }
}

fn require_external_session_id(external_session_id: Option<&str>) -> Result<&str, ConfigError> {
    external_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(ConfigError::MissingResumeSessionId)
}

fn is_path_like_session_ref(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    raw.contains('/') || raw.contains('\\') || has_drive || raw.ends_with(".jsonl")
}

fn resolve_managed_resume_target(ext: &str, managed_dir: Option<&Path>) -> PathBuf {
    if is_path_like_session_ref(ext) {
        return PathBuf::from(ext);
    }
    if let Some(dir) = managed_dir {
        let candidate = dir.join(format!("{ext}.jsonl"));
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(ext)
}

fn sanitize_filename_part(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "session".into()
    } else {
        trimmed.to_string()
    }
}

fn resolve_effective_options(
    cfg: &PluginConfig,
    session_options: &BTreeMap<String, Value>,
) -> Result<EffectiveSessionOptions, ConfigError> {
    let explicit_model = extract_optional_string(session_options, "model")?;
    let explicit_effort = extract_optional_string(session_options, "effort")?
        .or(extract_optional_string(session_options, "thinking")?);
    let steering_mode = extract_optional_string(session_options, "steering_mode")?;
    let steer_delivery_raw = extract_optional_string(session_options, "steer_delivery")?;

    if let Some(ref level) = explicit_effort {
        validate_thinking_level(level).map_err(|reason| ConfigError::InvalidValue {
            key: "effort".into(),
            reason,
        })?;
    }
    if let Some(ref mode) = steering_mode {
        validate_steering_mode(mode).map_err(|reason| ConfigError::InvalidValue {
            key: "steering_mode".into(),
            reason,
        })?;
    }
    let steer_delivery = match steer_delivery_raw {
        Some(ref raw) => SteerDelivery::parse(raw).map_err(|reason| ConfigError::InvalidValue {
            key: "steer_delivery".into(),
            reason,
        })?,
        None => SteerDelivery::Steer,
    };

    let model = explicit_model.or_else(|| non_empty(&cfg.default_model));
    let effort = explicit_effort.or_else(|| non_empty(&cfg.default_thinking));

    Ok(EffectiveSessionOptions {
        model,
        effort,
        steering_mode,
        steer_delivery,
        managed_session_file: None,
    })
}

fn append_model_and_thinking_args(
    cfg: &PluginConfig,
    effective: &EffectiveSessionOptions,
    args: &mut Vec<String>,
) {
    if let Some(model) = &effective.model {
        if !model.contains('/') && !cfg.default_provider.trim().is_empty() {
            args.push("--provider".into());
            args.push(cfg.default_provider.trim().to_string());
        }
        args.push("--model".into());
        args.push(model.clone());
    }
    if let Some(effort) = &effective.effort {
        args.push("--thinking".into());
        args.push(effort.clone());
    }
}

fn append_tool_and_resource_args(cfg: &PluginConfig, args: &mut Vec<String>) {
    let tools: Vec<&str> = cfg
        .tools
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !tools.is_empty() {
        args.push("--tools".into());
        args.push(tools.join(","));
    }
    let exclude: Vec<&str> = cfg
        .exclude_tools
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !exclude.is_empty() {
        args.push("--exclude-tools".into());
        args.push(exclude.join(","));
    }
    if cfg.no_extensions {
        args.push("--no-extensions".into());
    }
    if cfg.no_skills {
        args.push("--no-skills".into());
    }
}

fn apply_config_entry(cfg: &mut PluginConfig, key: &str, value: &Value) -> Result<(), ConfigError> {
    match key {
        "command" => cfg.command = expect_string(key, value)?,
        "args" => cfg.args = expect_string_array(key, value)?,
        "agentDir" => cfg.agent_dir = expect_string(key, value)?,
        "sessionStorageMode" => {
            cfg.session_storage_mode = SessionStorageMode::parse(&expect_string(key, value)?)?;
        }
        "sessionDir" => cfg.session_dir = expect_string(key, value)?,
        "defaultProvider" => cfg.default_provider = expect_string(key, value)?,
        "defaultModel" => cfg.default_model = expect_string(key, value)?,
        "defaultThinking" => cfg.default_thinking = expect_string(key, value)?,
        "tools" => cfg.tools = expect_string_array(key, value)?,
        "excludeTools" => cfg.exclude_tools = expect_string_array(key, value)?,
        "noExtensions" => cfg.no_extensions = expect_bool(key, value)?,
        "noSkills" => cfg.no_skills = expect_bool(key, value)?,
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
    use tempfile::TempDir;

    #[test]
    fn rejects_unknown_keys_and_invalid_values() {
        let bad_key = BTreeMap::from([("nope".into(), json!(1))]);
        assert!(matches!(
            PluginConfig::from_map(&bad_key),
            Err(ConfigError::UnknownKey(_))
        ));

        let bad_storage = BTreeMap::from([("sessionStorageMode".into(), json!("cloud"))]);
        assert!(matches!(
            PluginConfig::from_map(&bad_storage),
            Err(ConfigError::InvalidValue { key, .. }) if key == "sessionStorageMode"
        ));

        let bad_thinking = BTreeMap::from([("defaultThinking".into(), json!("turbo"))]);
        assert!(matches!(
            PluginConfig::from_map(&bad_thinking),
            Err(ConfigError::InvalidValue { key, .. }) if key == "defaultThinking"
        ));

        assert_eq!(
            PermissionPolicy::parse("manual").expect("manual"),
            PermissionPolicy::Manual
        );
        assert_eq!(
            PermissionPolicy::parse("auto_approve").expect("auto_approve"),
            PermissionPolicy::AutoApprove
        );
        assert_eq!(
            PermissionPolicy::parse("auto_approve_reads").expect("reads"),
            PermissionPolicy::AutoApproveReads
        );
        assert_eq!(
            PermissionPolicy::parse("deny_all").expect("deny_all"),
            PermissionPolicy::DenyAll
        );
        assert!(matches!(
            PermissionPolicy::parse("bogus"),
            Err(ConfigError::InvalidPermissionPolicy(_))
        ));
    }

    #[test]
    fn builds_managed_default_and_ephemeral_session_args() {
        let data_dir = TempDir::new().expect("data_dir");
        let cfg = PluginConfig::from_map(&BTreeMap::from([
            ("agentDir".into(), json!("/tmp/agent")),
            ("defaultProvider".into(), json!("anthropic")),
            ("defaultModel".into(), json!("claude-sonnet-4-6")),
            ("defaultThinking".into(), json!("medium")),
            ("tools".into(), json!(["read", "bash"])),
            ("excludeTools".into(), json!(["write"])),
            ("noExtensions".into(), json!(true)),
            ("noSkills".into(), json!(true)),
            ("args".into(), json!(["--offline"])),
        ]))
        .expect("parse config");

        let plan = cfg
            .build_session_launch(
                "sess/01",
                SessionOpenMode::New,
                None,
                Some(data_dir.path()),
                &BTreeMap::new(),
            )
            .expect("managed new");
        let managed_file = plan
            .effective
            .managed_session_file
            .expect("managed file path");
        assert!(managed_file.starts_with(data_dir.path().join("sessions")));
        assert_eq!(
            managed_file.extension().and_then(|e| e.to_str()),
            Some("jsonl")
        );
        assert!(plan.cli_args.windows(2).any(|w| w == ["--mode", "rpc"]));
        assert!(
            plan.cli_args
                .windows(2)
                .any(|w| w == ["--session", managed_file.to_string_lossy().as_ref()])
        );
        assert!(
            plan.cli_args
                .windows(2)
                .any(|w| w == ["--agent-dir", "/tmp/agent"])
        );
        assert!(
            plan.cli_args
                .windows(2)
                .any(|w| w == ["--provider", "anthropic"])
        );
        assert!(
            plan.cli_args
                .windows(2)
                .any(|w| w == ["--model", "claude-sonnet-4-6"])
        );
        assert!(
            plan.cli_args
                .windows(2)
                .any(|w| w == ["--thinking", "medium"])
        );
        assert!(
            plan.cli_args
                .windows(2)
                .any(|w| w == ["--tools", "read,bash"])
        );
        assert!(
            plan.cli_args
                .windows(2)
                .any(|w| w == ["--exclude-tools", "write"])
        );
        assert!(plan.cli_args.iter().any(|a| a == "--no-extensions"));
        assert!(plan.cli_args.iter().any(|a| a == "--no-skills"));
        assert!(plan.cli_args.iter().any(|a| a == "--offline"));

        let resumed = cfg
            .build_session_launch(
                "sess-2",
                SessionOpenMode::Resume,
                Some(&managed_file.to_string_lossy()),
                Some(data_dir.path()),
                &BTreeMap::from([(
                    "model".into(),
                    json!("huggingface/moonshotai/Kimi-K2.7-Code"),
                )]),
            )
            .expect("managed resume");
        assert!(
            !resumed.cli_args.iter().any(|a| a == "--provider"),
            "explicit provider/id must not also inject default --provider"
        );
        assert!(
            resumed
                .cli_args
                .windows(2)
                .any(|w| w == ["--model", "huggingface/moonshotai/Kimi-K2.7-Code"])
        );

        let eph_cfg = PluginConfig::from_map(&BTreeMap::from([(
            "sessionStorageMode".into(),
            json!("ephemeral"),
        )]))
        .expect("ephemeral config");
        let eph_plan = eph_cfg
            .build_session_launch("s-eph", SessionOpenMode::New, None, None, &BTreeMap::new())
            .expect("ephemeral new");
        assert!(eph_plan.cli_args.iter().any(|a| a == "--no-session"));
        assert!(matches!(
            eph_cfg.build_session_launch(
                "s-eph",
                SessionOpenMode::Resume,
                Some("x.jsonl"),
                None,
                &BTreeMap::new(),
            ),
            Err(ConfigError::ResumeNotAllowedInEphemeralMode)
        ));
    }
}
