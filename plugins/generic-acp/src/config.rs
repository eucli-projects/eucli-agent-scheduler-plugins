use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde_json::Value;
use thiserror::Error;

pub const RESERVED_COMMAND_OPTION: &str = "command";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("unknown plugin config key '{key}'")]
    UnknownKey { key: String },
    #[error("invalid plugin config field '{field}': {reason}")]
    InvalidField { field: String, reason: String },
    #[error(
        "invalid permission policy '{policy}' (expected manual|auto_approve|auto_approve_reads|auto_deny)"
    )]
    InvalidPermissionPolicy { policy: String },
    #[error("no ACP agent command configured: set 'command' in pluginConfig or session options")]
    MissingCommand,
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginConfig {
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub option_aliases: BTreeMap<String, String>,
    pub value_aliases: BTreeMap<String, BTreeMap<String, String>>,
    pub preferred_reject_ids: Vec<String>,
}

impl PluginConfig {
    pub fn from_map(map: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        cfg.apply_map(map, false)?;
        Ok(cfg)
    }

    pub fn merged_with(&self, overlay: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        let mut merged = self.clone();
        merged.apply_map(overlay, true)?;
        Ok(merged)
    }

    fn apply_map(
        &mut self,
        map: &BTreeMap<String, Value>,
        preserve_non_empty_command: bool,
    ) -> Result<(), ConfigError> {
        for (key, value) in map {
            match key.as_str() {
                "command" => {
                    let parsed = parse_string_array("command", value, true)?;
                    if !parsed.is_empty() || !preserve_non_empty_command {
                        self.command = parsed;
                    }
                }
                "env" => {
                    let entries = parse_string_map("env", value)?;
                    self.env.extend(entries);
                }
                "optionAliases" => {
                    let entries = parse_string_map("optionAliases", value)?;
                    self.option_aliases.extend(entries);
                }
                "valueAliases" => {
                    let nested = parse_nested_string_map("valueAliases", value)?;
                    for (opt_key, table) in nested {
                        self.value_aliases.entry(opt_key).or_default().extend(table);
                    }
                }
                "preferredRejectIds" => {
                    let parsed = parse_string_array("preferredRejectIds", value, true)?;
                    if !parsed.is_empty() || !preserve_non_empty_command {
                        self.preferred_reject_ids = parsed;
                    }
                }
                other => {
                    return Err(ConfigError::UnknownKey {
                        key: other.to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    pub fn resolve_command(
        &self,
        session_options: &BTreeMap<String, Value>,
    ) -> Result<Vec<String>, ConfigError> {
        if let Some(raw) = session_options.get(RESERVED_COMMAND_OPTION) {
            let cmd = match raw {
                Value::String(single) => {
                    if single.trim().is_empty() {
                        return Err(ConfigError::InvalidField {
                            field: RESERVED_COMMAND_OPTION.into(),
                            reason: "command string must not be empty".into(),
                        });
                    }
                    vec![single.clone()]
                }
                Value::Array(_) => parse_string_array(RESERVED_COMMAND_OPTION, raw, true)?,
                _ => {
                    return Err(ConfigError::InvalidField {
                        field: RESERVED_COMMAND_OPTION.into(),
                        reason: "must be an array of strings or an executable path string".into(),
                    });
                }
            };
            if cmd.is_empty() {
                return Err(ConfigError::MissingCommand);
            }
            return Ok(cmd);
        }

        if self.command.is_empty() {
            return Err(ConfigError::MissingCommand);
        }
        Ok(self.command.clone())
    }

    pub fn map_option_alias<'a>(&'a self, key: &'a str) -> &'a str {
        self.option_aliases
            .get(key)
            .map(String::as_str)
            .unwrap_or(key)
    }

    pub fn map_value_alias<'a>(
        &'a self,
        requested_key: &str,
        resolved_option_id: &str,
        raw_value: &'a str,
    ) -> &'a str {
        self.value_aliases
            .get(requested_key)
            .and_then(|table| table.get(raw_value))
            .or_else(|| {
                self.value_aliases
                    .get(resolved_option_id)
                    .and_then(|table| table.get(raw_value))
            })
            .map(String::as_str)
            .unwrap_or(raw_value)
    }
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

fn parse_nested_string_map(
    field: &str,
    value: &Value,
) -> Result<BTreeMap<String, BTreeMap<String, String>>, ConfigError> {
    let obj = value.as_object().ok_or_else(|| ConfigError::InvalidField {
        field: field.to_string(),
        reason: "expected a JSON object mapping option keys to value-alias objects".into(),
    })?;
    let mut out = BTreeMap::new();
    for (opt_key, table_val) in obj {
        let nested = parse_string_map(&format!("{field}.{opt_key}"), table_val)?;
        out.insert(opt_key.clone(), nested);
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedSubprocess {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub display_program: String,
}

pub fn is_windows_batch_script(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

pub fn prepare_subprocess_command(
    command: &[String],
    env: &BTreeMap<String, String>,
) -> Result<PreparedSubprocess, String> {
    let process_path = std::env::var_os("PATH");
    let process_pathext = std::env::var_os("PATHEXT");
    let path_env = lookup_env_override(env, "PATH").or(process_path.as_deref());
    let pathext_env = lookup_env_override(env, "PATHEXT").or(process_pathext.as_deref());
    prepare_subprocess_command_with_env(command, path_env, pathext_env, cfg!(windows))
}

pub fn prepare_subprocess_command_with_env(
    command: &[String],
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
    is_windows: bool,
) -> Result<PreparedSubprocess, String> {
    let Some(raw_program) = command.first() else {
        return Err("ACP command must not be empty".to_string());
    };
    let resolved = resolve_executable_for_platform(raw_program, path_env, pathext_env, is_windows)
        .unwrap_or_else(|| PathBuf::from(raw_program));
    let display_program = resolved.display().to_string();
    let extra_args = command[1..].to_vec();

    if is_windows && is_windows_batch_script(&resolved) {
        let mut args = Vec::with_capacity(extra_args.len() + 4);
        args.push("/d".to_string());
        args.push("/c".to_string());
        args.push("call".to_string());
        args.push(resolved.to_string_lossy().into_owned());
        args.extend(extra_args);
        return Ok(PreparedSubprocess {
            program: PathBuf::from("cmd.exe"),
            args,
            display_program,
        });
    }

    Ok(PreparedSubprocess {
        program: resolved,
        args: extra_args,
        display_program,
    })
}

fn lookup_env_override<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a OsStr> {
    env.iter()
        .find(|(k, _)| {
            if cfg!(windows) {
                k.eq_ignore_ascii_case(key)
            } else {
                k.as_str() == key
            }
        })
        .map(|(_, v)| OsStr::new(v.as_str()))
}

pub fn resolve_executable_path(program: &str) -> PathBuf {
    let path_env = std::env::var_os("PATH");
    let pathext_env = std::env::var_os("PATHEXT");
    resolve_executable_with_env(program, path_env.as_deref(), pathext_env.as_deref())
        .unwrap_or_else(|| PathBuf::from(program))
}

pub fn resolve_executable_with_env(
    program: &str,
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
) -> Option<PathBuf> {
    resolve_executable_for_platform(program, path_env, pathext_env, cfg!(windows))
}

fn resolve_executable_for_platform(
    program: &str,
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
    is_windows: bool,
) -> Option<PathBuf> {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return None;
    }

    let pathext = parse_pathext(pathext_env, is_windows);
    let candidate = Path::new(trimmed);
    let has_separator = trimmed.contains('/') || trimmed.contains('\\') || candidate.is_absolute();

    if has_separator {
        let dir = candidate.parent().unwrap_or_else(|| Path::new(""));
        let name = candidate
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(trimmed);
        return find_in_dir_with_exts(dir, name, &pathext, is_windows)
            .or_else(|| candidate.is_file().then(|| candidate.to_path_buf()));
    }

    let raw_path = path_env?;
    for dir in std::env::split_paths(raw_path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if let Some(found) = find_in_dir_with_exts(&dir, trimmed, &pathext, is_windows) {
            return Some(found);
        }
    }
    None
}

fn parse_pathext(pathext_env: Option<&OsStr>, is_windows: bool) -> Vec<String> {
    if !is_windows && pathext_env.is_none() {
        return Vec::new();
    }
    let raw = pathext_env
        .and_then(OsStr::to_str)
        .unwrap_or(".COM;.EXE;.BAT;.CMD");
    raw.split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
        .map(|ext| {
            if ext.starts_with('.') {
                ext.to_ascii_lowercase()
            } else {
                format!(".{}", ext.to_ascii_lowercase())
            }
        })
        .collect()
}

fn find_in_dir_with_exts(
    dir: &Path,
    name: &str,
    pathext: &[String],
    is_windows: bool,
) -> Option<PathBuf> {
    let lower = name.to_ascii_lowercase();
    let has_known_ext = pathext.iter().any(|ext| lower.ends_with(ext.as_str()));
    if pathext.is_empty() || has_known_ext {
        let direct = dir.join(name);
        return is_usable_executable(&direct, is_windows).then_some(direct);
    }
    for ext in pathext {
        let with_ext = dir.join(format!("{name}{ext}"));
        if is_usable_executable(&with_ext, is_windows) {
            return Some(with_ext);
        }
    }
    let direct = dir.join(name);
    is_usable_executable(&direct, is_windows).then_some(direct)
}

fn is_usable_executable(path: &Path, is_windows: bool) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if is_windows {
        return meta.is_file();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_merges_and_validates_plugin_config() {
        let base_map = BTreeMap::from([
            ("command".into(), json!(["agent-cli", "--acp"])),
            ("env".into(), json!({"A": "1", "B": "2"})),
            (
                "optionAliases".into(),
                json!({"effort": "reasoning_effort"}),
            ),
            (
                "valueAliases".into(),
                json!({"effort": {"high": "max"}, "mode": {"plan": "read-only"}}),
            ),
            ("preferredRejectIds".into(), json!(["reject_once"])),
        ]);
        let base = PluginConfig::from_map(&base_map).unwrap();
        assert_eq!(base.command, vec!["agent-cli", "--acp"]);
        assert_eq!(base.map_option_alias("effort"), "reasoning_effort");
        assert_eq!(
            base.map_value_alias("effort", "reasoning_effort", "high"),
            "max"
        );

        let overlay = BTreeMap::from([
            ("env".into(), json!({"B": "override", "C": "3"})),
            ("command".into(), json!([])),
        ]);
        let merged = base.merged_with(&overlay).unwrap();
        assert_eq!(merged.command, vec!["agent-cli", "--acp"]);
        assert_eq!(merged.env["A"], "1");
        assert_eq!(merged.env["B"], "override");
        assert_eq!(merged.env["C"], "3");

        let per_session = BTreeMap::from([("command".into(), json!(["custom-acp", "--flag"]))]);
        assert_eq!(
            merged.resolve_command(&per_session).unwrap(),
            vec!["custom-acp", "--flag"]
        );

        let bad_key = BTreeMap::from([("unknownKey".into(), json!(1))]);
        assert!(matches!(
            PluginConfig::from_map(&bad_key),
            Err(ConfigError::UnknownKey { .. })
        ));

        let bad_cmd = BTreeMap::from([("command".into(), json!([123]))]);
        assert!(matches!(
            PluginConfig::from_map(&bad_cmd),
            Err(ConfigError::InvalidField { field, .. }) if field == "command"
        ));
    }

    #[test]
    fn parses_permission_policies_and_rejects_unknown() {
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
        assert!(matches!(
            PermissionPolicy::parse("yolo"),
            Err(ConfigError::InvalidPermissionPolicy { .. })
        ));
    }

    #[test]
    fn resolves_executable_from_path_and_pathext() {
        let dir = tempfile::tempdir().unwrap();
        // npm global bin dirs on Windows ship both an extensionless POSIX shim and a `.cmd` shim.
        let posix_shim = dir.path().join("my-acp");
        let cmd_shim = dir.path().join("my-acp.cmd");
        std::fs::write(&posix_shim, b"#!/bin/sh\n").unwrap();
        std::fs::write(&cmd_shim, b"@echo off\r\n").unwrap();

        let resolved = resolve_executable_for_platform(
            "my-acp",
            Some(dir.path().as_os_str()),
            Some(OsStr::new(".EXE;.CMD")),
            true,
        );
        assert_eq!(resolved.as_deref(), Some(cmd_shim.as_path()));
    }

    #[test]
    fn prepares_windows_cmd_and_bat_shims_via_cmd_exe() {
        let dir = tempfile::tempdir().unwrap();
        let cmd_shim = dir.path().join("npm-acp.cmd");
        let bat_shim = dir.path().join("legacy-acp.BAT");
        let exe_bin = dir.path().join("native-acp.exe");
        std::fs::write(&cmd_shim, b"@echo off\r\n").unwrap();
        std::fs::write(&bat_shim, b"@echo off\r\n").unwrap();
        std::fs::write(&exe_bin, b"MZ").unwrap();

        let prepared_cmd = prepare_subprocess_command_with_env(
            &["npm-acp".into(), "--acp".into(), "with space".into()],
            Some(dir.path().as_os_str()),
            Some(OsStr::new(".EXE;.BAT;.CMD")),
            true,
        )
        .unwrap();
        assert_eq!(prepared_cmd.program, PathBuf::from("cmd.exe"));
        assert_eq!(
            prepared_cmd.args,
            vec![
                "/d".to_string(),
                "/c".to_string(),
                "call".to_string(),
                cmd_shim.to_string_lossy().into_owned(),
                "--acp".to_string(),
                "with space".to_string(),
            ]
        );
        assert_eq!(prepared_cmd.display_program, cmd_shim.display().to_string());

        let prepared_bat = prepare_subprocess_command_with_env(
            &[bat_shim.to_string_lossy().into_owned(), "--flag".into()],
            None,
            Some(OsStr::new(".EXE;.BAT;.CMD")),
            true,
        )
        .unwrap();
        assert_eq!(prepared_bat.program, PathBuf::from("cmd.exe"));
        assert_eq!(
            prepared_bat.args,
            vec![
                "/d".to_string(),
                "/c".to_string(),
                "call".to_string(),
                bat_shim.to_string_lossy().into_owned(),
                "--flag".to_string(),
            ]
        );

        let prepared_exe = prepare_subprocess_command_with_env(
            &["native-acp".into(), "--acp".into()],
            Some(dir.path().as_os_str()),
            Some(OsStr::new(".EXE;.CMD")),
            true,
        )
        .unwrap();
        assert_eq!(prepared_exe.program, exe_bin);
        assert_eq!(prepared_exe.args, vec!["--acp".to_string()]);

        let prepared_unix = prepare_subprocess_command_with_env(
            &[cmd_shim.to_string_lossy().into_owned(), "--acp".into()],
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(prepared_unix.program, cmd_shim);
        assert_eq!(prepared_unix.args, vec!["--acp".to_string()]);

        assert!(prepare_subprocess_command_with_env(&[], None, None, true).is_err());
    }
}
