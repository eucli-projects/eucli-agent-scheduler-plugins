use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Stdio;
#[cfg(windows)]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::process::{Child, Command};

const WINDOWS_PRIORITY_EXTS: &[&str] = &[".exe", ".cmd", ".bat", ".com"];
#[cfg(windows)]
const TREE_KILL_WAIT: Duration = Duration::from_secs(2);

pub fn resolve_executable(program: &str) -> Result<PathBuf, String> {
    let path_env = std::env::var_os("PATH");
    let pathext_env = std::env::var_os("PATHEXT");
    resolve_executable_in_env(
        program,
        path_env.as_deref(),
        pathext_env.as_deref(),
        cfg!(windows),
    )
    .ok_or_else(|| format!("OpenCode executable '{program}' was not found on PATH or filesystem"))
}

pub fn resolve_executable_in_env(
    program: &str,
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
    is_windows: bool,
) -> Option<PathBuf> {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return None;
    }

    let exts = build_windows_ext_order(pathext_env, is_windows);
    let candidate = Path::new(trimmed);
    if has_path_qualifier(trimmed, candidate) {
        let dir = candidate.parent().unwrap_or_else(|| Path::new(""));
        let name = candidate
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(trimmed);
        return find_in_dir(dir, name, &exts, is_windows);
    }

    let raw_path = path_env?;
    for dir in std::env::split_paths(raw_path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if let Some(found) = find_in_dir(&dir, trimmed, &exts, is_windows) {
            return Some(found);
        }
    }
    None
}

pub fn is_windows_batch_script(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

pub fn command_launch_spec(
    resolved: &Path,
    args: &[String],
    is_windows: bool,
) -> (OsString, Vec<OsString>) {
    if is_windows && is_windows_batch_script(resolved) {
        let mut wrapped = Vec::with_capacity(args.len() + 3);
        wrapped.push(OsString::from("/d"));
        wrapped.push(OsString::from("/c"));
        wrapped.push(resolved.as_os_str().to_os_string());
        wrapped.extend(args.iter().map(OsString::from));
        (OsString::from("cmd.exe"), wrapped)
    } else {
        (
            resolved.as_os_str().to_os_string(),
            args.iter().map(OsString::from).collect(),
        )
    }
}

pub fn build_tokio_command(
    resolved: &Path,
    args: &[String],
    cwd: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Command {
    let (program, launch_args) = command_launch_spec(resolved, args, cfg!(windows));
    let mut cmd = Command::new(program);
    cmd.args(launch_args);
    cmd.kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.envs(env.iter());
    cmd
}

/// Terminate an owned child subprocess tree safely if it has not already exited.
pub async fn terminate_owned_child_tree(child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }

    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let mut killer = Command::new("taskkill");
        killer
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut proc) = killer.spawn() {
            let _ = tokio::time::timeout(TREE_KILL_WAIT, proc.wait()).await;
        }
    }

    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill().await;
    }
    let _ = child.wait().await;
}

/// Format current UTC wall-clock time as an RFC3339 timestamp (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn now_rfc3339_utc() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format_unix_rfc3339_utc(dur.as_secs(), dur.subsec_millis())
}

pub fn format_unix_rfc3339_utc(secs: u64, millis: u32) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Build a concise human-readable command summary (e.g. `"opencode acp"`).
pub fn display_command_summary(command: &str, subcommands: &[&str]) -> String {
    let trimmed = command.trim();
    let file_name = trimmed
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let base = Path::new(file_name)
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(file_name);
    if subcommands.is_empty() {
        base.to_string()
    } else {
        format!("{base} {}", subcommands.join(" "))
    }
}

fn has_path_qualifier(raw: &str, path: &Path) -> bool {
    let bytes = raw.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    raw.contains('/') || raw.contains('\\') || path.is_absolute() || has_drive
}

fn build_windows_ext_order(pathext_env: Option<&OsStr>, is_windows: bool) -> Vec<String> {
    if !is_windows {
        return Vec::new();
    }
    let mut ordered: Vec<String> = WINDOWS_PRIORITY_EXTS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if let Some(raw) = pathext_env.and_then(OsStr::to_str) {
        for item in raw.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let normalized = if item.starts_with('.') {
                item.to_ascii_lowercase()
            } else {
                format!(".{}", item.to_ascii_lowercase())
            };
            if !ordered.iter().any(|existing| existing == &normalized) {
                ordered.push(normalized);
            }
        }
    }
    ordered
}

fn find_in_dir(dir: &Path, name: &str, exts: &[String], is_windows: bool) -> Option<PathBuf> {
    let lower = name.to_ascii_lowercase();
    let has_known_ext = is_windows && exts.iter().any(|ext| lower.ends_with(ext.as_str()));

    if !is_windows || has_known_ext {
        let direct = dir.join(name);
        if is_usable_file(&direct, is_windows) {
            return Some(direct);
        }
    }

    for ext in exts {
        if lower.ends_with(ext.as_str()) {
            continue;
        }
        let candidate = dir.join(format!("{name}{ext}"));
        if is_usable_file(&candidate, is_windows) {
            return Some(candidate);
        }
    }

    if is_windows && !has_known_ext {
        let direct = dir.join(name);
        if is_usable_file(&direct, is_windows) {
            return Some(direct);
        }
    }

    None
}

fn is_usable_file(path: &Path, is_windows: bool) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    if !is_windows {
        use std::os::unix::fs::PermissionsExt;
        return meta.permissions().mode() & 0o111 != 0;
    }
    let _ = is_windows;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn windows_resolution_prioritizes_exe_over_cmd_bat_and_extensionless_shims() {
        let dir = tempdir().unwrap();
        let shim = dir.path().join("opencode");
        let cmd = dir.path().join("opencode.cmd");
        let bat = dir.path().join("opencode.bat");
        let exe = dir.path().join("opencode.exe");

        fs::write(&shim, b"#!/bin/sh\n").unwrap();
        fs::write(&bat, b"@echo off\n").unwrap();
        fs::write(&cmd, b"@echo off\n").unwrap();

        let pathext = OsStr::new(".COM;.BAT;.CMD;.EXE");
        let found_cmd = resolve_executable_in_env(
            "opencode",
            Some(dir.path().as_os_str()),
            Some(pathext),
            true,
        );
        assert_eq!(found_cmd.as_deref(), Some(cmd.as_path()));

        fs::write(&exe, b"MZ").unwrap();
        let found_exe = resolve_executable_in_env(
            "opencode",
            Some(dir.path().as_os_str()),
            Some(pathext),
            true,
        );
        assert_eq!(found_exe.as_deref(), Some(exe.as_path()));
    }

    #[test]
    fn wraps_cmd_and_bat_through_cmd_exe_and_keeps_exe_direct() {
        let args = vec!["acp".to_string()];

        let (prog_cmd, args_cmd) =
            command_launch_spec(Path::new("C:\\bin\\opencode.cmd"), &args, true);
        assert_eq!(prog_cmd, OsString::from("cmd.exe"));
        assert_eq!(
            args_cmd,
            vec![
                OsString::from("/d"),
                OsString::from("/c"),
                OsString::from("C:\\bin\\opencode.cmd"),
                OsString::from("acp"),
            ]
        );

        let (prog_exe, args_exe) =
            command_launch_spec(Path::new("C:\\bin\\opencode.exe"), &args, true);
        assert_eq!(prog_exe, OsString::from("C:\\bin\\opencode.exe"));
        assert_eq!(args_exe, vec![OsString::from("acp")]);
    }

    #[test]
    fn explicit_path_and_missing_executable_handled_cleanly() {
        let dir = tempdir().unwrap();
        let bin = dir.path().join("custom.exe");
        fs::write(&bin, b"MZ").unwrap();

        let found = resolve_executable_in_env(
            &dir.path().join("custom").display().to_string(),
            None,
            None,
            true,
        );
        assert_eq!(found.as_deref(), Some(bin.as_path()));

        let missing = resolve_executable_in_env(
            "definitely-nonexistent-opencode-binary-xyz",
            Some(dir.path().as_os_str()),
            None,
            true,
        );
        assert_eq!(missing, None);
    }

    #[test]
    fn formats_rfc3339_utc_timestamps_and_command_summaries() {
        assert_eq!(format_unix_rfc3339_utc(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_unix_rfc3339_utc(1_709_164_800, 42),
            "2024-02-29T00:00:00.042Z"
        );
        assert_eq!(
            display_command_summary("opencode", &["acp"]),
            "opencode acp"
        );
        assert_eq!(
            display_command_summary("C:\\tools\\mock-opencode.exe", &["acp"]),
            "mock-opencode acp"
        );
    }
}
