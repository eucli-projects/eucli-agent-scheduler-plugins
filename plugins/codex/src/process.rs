use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
#[cfg(windows)]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use thiserror::Error;
use tokio::process::{Child, Command};

const PRIORITY_WIN_EXTS: &[&str] = &[".exe", ".cmd", ".bat", ".com"];
#[cfg(windows)]
const TREE_KILL_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("command must not be empty")]
    EmptyCommand,
    #[error("command '{command}' was not found via explicit path or PATH")]
    CommandNotFound { command: String },
    #[error("failed to spawn '{program}': {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub resolved_executable: PathBuf,
}

pub fn resolve_command(
    command: &str,
    args: &[String],
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
    is_windows: bool,
) -> Result<ResolvedCommand, ProcessError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(ProcessError::EmptyCommand);
    }

    let win_exts = if is_windows {
        build_windows_extensions(pathext_env)
    } else {
        Vec::new()
    };

    let resolved_executable = if looks_like_explicit_path(trimmed) {
        resolve_explicit_path(Path::new(trimmed), &win_exts, is_windows)
    } else {
        resolve_in_path(trimmed, path_env, &win_exts, is_windows)
    }
    .ok_or_else(|| ProcessError::CommandNotFound {
        command: trimmed.to_string(),
    })?;

    Ok(wrap_for_platform(resolved_executable, args, is_windows))
}

pub fn spawn_codex_app_server(
    command: &str,
    extra_args: &[String],
    cwd: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Result<Child, ProcessError> {
    let mut launch_args = Vec::with_capacity(1 + extra_args.len());
    launch_args.push("app-server".to_string());
    launch_args.extend(extra_args.iter().cloned());

    let path_env = std::env::var_os("PATH");
    let pathext_env = std::env::var_os("PATHEXT");
    let resolved = resolve_command(
        command,
        &launch_args,
        path_env.as_deref(),
        pathext_env.as_deref(),
        cfg!(windows),
    )?;

    let mut cmd = Command::new(&resolved.program);
    cmd.args(&resolved.args)
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(dir) = cwd.filter(|dir| dir.is_dir()) {
        cmd.current_dir(dir);
    }

    cmd.spawn().map_err(|source| ProcessError::Spawn {
        program: resolved.program.display().to_string(),
        source,
    })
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

/// Build a concise human-readable command summary (e.g. `"codex app-server"`).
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

fn looks_like_explicit_path(command: &str) -> bool {
    let bytes = command.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    has_drive || command.contains('/') || command.contains('\\')
}

fn build_windows_extensions(pathext_env: Option<&OsStr>) -> Vec<String> {
    let mut out: Vec<String> = PRIORITY_WIN_EXTS.iter().map(|s| (*s).to_string()).collect();
    if let Some(raw) = pathext_env {
        for part in raw.to_string_lossy().split(';') {
            let ext = part.trim().to_ascii_lowercase();
            if ext.starts_with('.') && ext.len() > 1 && !out.contains(&ext) {
                out.push(ext);
            }
        }
    }
    out
}

fn resolve_explicit_path(path: &Path, win_exts: &[String], is_windows: bool) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    if is_windows && path.extension().is_none() {
        return find_with_extensions(path, win_exts);
    }
    None
}

fn resolve_in_path(
    command: &str,
    path_env: Option<&OsStr>,
    win_exts: &[String],
    is_windows: bool,
) -> Option<PathBuf> {
    let path_var = path_env?;
    let has_ext = Path::new(command).extension().is_some();
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let base = dir.join(command);
        if (!is_windows || has_ext) && base.is_file() {
            return Some(base);
        }
        if is_windows && let Some(found) = find_with_extensions(&base, win_exts) {
            return Some(found);
        }
    }
    None
}

fn find_with_extensions(base: &Path, exts: &[String]) -> Option<PathBuf> {
    let base_os = base.as_os_str();
    for ext in exts {
        let mut candidate = base_os.to_os_string();
        candidate.push(ext);
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn wrap_for_platform(
    resolved_executable: PathBuf,
    args: &[String],
    is_windows: bool,
) -> ResolvedCommand {
    let is_batch_shim = is_windows
        && resolved_executable
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));

    if is_batch_shim {
        let mut cmd_args = Vec::with_capacity(3 + args.len());
        cmd_args.push("/d".to_string());
        cmd_args.push("/c".to_string());
        cmd_args.push(resolved_executable.to_string_lossy().into_owned());
        cmd_args.extend(args.iter().cloned());
        return ResolvedCommand {
            program: PathBuf::from("cmd.exe"),
            args: cmd_args,
            resolved_executable,
        };
    }

    ResolvedCommand {
        program: resolved_executable.clone(),
        args: args.to_vec(),
        resolved_executable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn windows_resolution_prefers_exe_before_cmd_and_wraps_cmd_with_cmd_exe() {
        let dir_exe = tempdir().expect("tempdir");
        let dir_cmd = tempdir().expect("tempdir");
        let exe_path = dir_exe.path().join("codex.exe");
        let cmd_path = dir_exe.path().join("codex.cmd");
        let only_cmd_path = dir_cmd.path().join("codex.cmd");
        fs::write(&exe_path, b"stub").expect("write exe");
        fs::write(&cmd_path, b"@echo off\r\n").expect("write cmd");
        fs::write(&only_cmd_path, b"@echo off\r\n").expect("write only cmd");

        let args = vec!["app-server".to_string()];
        let pathext = OsString::from(".COM;.CMD;.BAT;.EXE");

        // Even if PATHEXT puts .CMD ahead of .EXE, .EXE must win in the same dir.
        let path_both = OsString::from(dir_exe.path());
        let resolved_exe = resolve_command("codex", &args, Some(&path_both), Some(&pathext), true)
            .expect("resolve exe");
        assert_eq!(resolved_exe.resolved_executable, exe_path);
        assert_eq!(resolved_exe.program, exe_path);
        assert_eq!(resolved_exe.args, vec!["app-server"]);

        // When only .cmd exists (typical npm global shim), wrap via cmd.exe /d /c.
        let path_cmd = OsString::from(dir_cmd.path());
        let resolved_cmd = resolve_command("codex", &args, Some(&path_cmd), Some(&pathext), true)
            .expect("resolve cmd");
        assert_eq!(resolved_cmd.resolved_executable, only_cmd_path);
        assert_eq!(
            resolved_cmd.program.to_string_lossy().to_ascii_lowercase(),
            "cmd.exe"
        );
        assert_eq!(
            resolved_cmd.args,
            vec![
                "/d".to_string(),
                "/c".to_string(),
                only_cmd_path.to_string_lossy().into_owned(),
                "app-server".to_string(),
            ]
        );
    }

    #[test]
    fn resolves_explicit_path_and_errors_when_missing() {
        let dir = tempdir().expect("tempdir");
        let bin = dir.path().join("mock-codex.cmd");
        fs::write(&bin, b"@echo off\r\n").expect("write");

        let resolved = resolve_command(
            &bin.to_string_lossy(),
            &["app-server".into()],
            None,
            None,
            true,
        )
        .expect("explicit cmd");
        assert_eq!(resolved.resolved_executable, bin);
        assert_eq!(resolved.args[0], "/d");
        assert_eq!(resolved.args[1], "/c");

        let missing = resolve_command(
            "definitely-does-not-exist-codex-xyz",
            &[],
            Some(OsStr::new("")),
            None,
            true,
        );
        assert!(matches!(missing, Err(ProcessError::CommandNotFound { .. })));
    }

    #[test]
    fn formats_rfc3339_utc_timestamps_and_command_summaries() {
        assert_eq!(format_unix_rfc3339_utc(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_unix_rfc3339_utc(1_709_164_800, 42),
            "2024-02-29T00:00:00.042Z"
        );
        assert_eq!(
            display_command_summary("codex", &["app-server"]),
            "codex app-server"
        );
        assert_eq!(
            display_command_summary("C:\\tools\\mock-codex-app-server.exe", &["app-server"]),
            "mock-codex-app-server app-server"
        );
    }
}
