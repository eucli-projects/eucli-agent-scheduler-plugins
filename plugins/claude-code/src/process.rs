use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time::timeout;

const STDERR_RING_CAPACITY: usize = 20;
const GRACEFUL_EXIT_BUDGET: Duration = Duration::from_millis(500);
#[cfg(windows)]
const TREE_KILL_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("command must not be empty")]
    EmptyCommand,
    #[error("working directory does not exist: {0}")]
    MissingWorkingDir(PathBuf),
    #[error("could not resolve executable '{command}' via explicit path or PATH")]
    CommandNotFound { command: String },
    #[error("failed to spawn '{program}': {source}")]
    SpawnFailed {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("spawned process is missing stdio pipe: {0}")]
    MissingStdio(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
}

pub struct ClaudeProcess {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    pub stdout_lines: Lines<BufReader<ChildStdout>>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
}

impl ClaudeProcess {
    pub fn spawn(
        command: &str,
        args: &[String],
        cwd: Option<&Path>,
        env_overrides: &BTreeMap<String, String>,
        log_tag: String,
    ) -> Result<Self, ProcessError> {
        if let Some(dir) = cwd
            && !dir.is_dir()
        {
            return Err(ProcessError::MissingWorkingDir(dir.to_path_buf()));
        }

        let resolved = resolve_executable(command, env_overrides)?;
        let spec = build_launch_spec(&resolved, args);

        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        for (key, value) in env_overrides {
            cmd.env(key, value);
        }

        let mut child = cmd.spawn().map_err(|source| ProcessError::SpawnFailed {
            program: spec.program.display().to_string(),
            source,
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or(ProcessError::MissingStdio("stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or(ProcessError::MissingStdio("stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or(ProcessError::MissingStdio("stderr"))?;

        let stderr_tail = Arc::new(Mutex::new(Vec::with_capacity(STDERR_RING_CAPACITY)));
        spawn_stderr_drain(stderr, Arc::clone(&stderr_tail), log_tag);

        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout_lines: BufReader::new(stdout).lines(),
            stderr_tail,
        })
    }

    pub async fn write_line(&mut self, line: &str) -> Result<(), std::io::Error> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "claude stdin already closed",
            ));
        };
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub async fn recent_stderr(&self) -> String {
        let guard = self.stderr_tail.lock().await;
        guard.join("\n")
    }

    pub async fn shutdown(mut self) {
        drop(self.stdin.take());
        if timeout(GRACEFUL_EXIT_BUDGET, self.child.wait())
            .await
            .is_err()
        {
            terminate_owned_child_tree(&mut self.child).await;
        }
    }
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
            let _ = timeout(TREE_KILL_WAIT, proc.wait()).await;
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

/// Build a concise human-readable command summary (e.g. `"claude"`).
pub fn display_command_summary(command: &str) -> String {
    let trimmed = command.trim();
    let file_name = trimmed
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(trimmed);
    Path::new(file_name)
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(file_name)
        .to_string()
}

fn spawn_stderr_drain(stderr: ChildStderr, ring: Arc<Mutex<Vec<String>>>, log_tag: String) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("[claude-code][{log_tag}] {line}");
            let mut guard = ring.lock().await;
            if guard.len() >= STDERR_RING_CAPACITY {
                guard.remove(0);
            }
            guard.push(line);
        }
    });
}

pub fn resolve_executable(
    command: &str,
    env_overrides: &BTreeMap<String, String>,
) -> Result<PathBuf, ProcessError> {
    let path_var = lookup_env_case_aware(env_overrides, "PATH").or_else(|| env::var_os("PATH"));
    let path_entries: Vec<PathBuf> = path_var
        .as_deref()
        .map(|val| env::split_paths(val).collect())
        .unwrap_or_default();
    let pathext = lookup_env_case_aware(env_overrides, "PATHEXT")
        .or_else(|| env::var_os("PATHEXT"))
        .map(|v| v.to_string_lossy().into_owned());
    resolve_executable_in_paths(command, &path_entries, pathext.as_deref())
}

pub fn resolve_executable_in_paths(
    command: &str,
    path_entries: &[PathBuf],
    pathext: Option<&str>,
) -> Result<PathBuf, ProcessError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(ProcessError::EmptyCommand);
    }

    let candidate_path = Path::new(trimmed);
    let extensions = prioritized_extensions(pathext);

    if is_explicit_path(trimmed) {
        if let Some(found) = probe_candidate_path(candidate_path, &extensions) {
            return Ok(found);
        }
        return Err(ProcessError::CommandNotFound {
            command: trimmed.to_string(),
        });
    }

    for dir in path_entries {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let joined = dir.join(trimmed);
        if let Some(found) = probe_candidate_path(&joined, &extensions) {
            return Ok(found);
        }
    }

    Err(ProcessError::CommandNotFound {
        command: trimmed.to_string(),
    })
}

pub fn build_launch_spec(resolved: &Path, args: &[String]) -> LaunchSpec {
    if is_windows_batch_script(resolved) {
        let mut wrapped = Vec::with_capacity(args.len() + 3);
        wrapped.push("/d".into());
        wrapped.push("/c".into());
        wrapped.push(resolved.to_string_lossy().into_owned());
        wrapped.extend(args.iter().cloned());
        return LaunchSpec {
            program: PathBuf::from("cmd.exe"),
            args: wrapped,
        };
    }
    LaunchSpec {
        program: resolved.to_path_buf(),
        args: args.to_vec(),
    }
}

fn is_windows_batch_script(path: &Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

fn is_explicit_path(command: &str) -> bool {
    let bytes = command.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    command.contains('/') || command.contains('\\') || has_drive
}

fn prioritized_extensions(pathext: Option<&str>) -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut exts = vec![
        ".exe".to_string(),
        ".cmd".to_string(),
        ".bat".to_string(),
        ".com".to_string(),
    ];
    if let Some(raw) = pathext {
        for part in raw.split(';') {
            let clean = part.trim();
            if clean.is_empty() {
                continue;
            }
            let normalized = if clean.starts_with('.') {
                clean.to_ascii_lowercase()
            } else {
                format!(".{}", clean.to_ascii_lowercase())
            };
            if !exts.contains(&normalized) {
                exts.push(normalized);
            }
        }
    }
    exts
}

fn probe_candidate_path(base: &Path, extensions: &[String]) -> Option<PathBuf> {
    if base.extension().is_some() {
        return base.is_file().then(|| base.to_path_buf());
    }
    if cfg!(windows) {
        for ext in extensions {
            let mut file_name = base.file_name()?.to_os_string();
            file_name.push(ext);
            let candidate = base.with_file_name(file_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    base.is_file().then(|| base.to_path_buf())
}

fn lookup_env_case_aware(
    env_overrides: &BTreeMap<String, String>,
    target: &str,
) -> Option<std::ffi::OsString> {
    env_overrides
        .iter()
        .find(|(k, _)| {
            if cfg!(windows) {
                k.eq_ignore_ascii_case(target)
            } else {
                k.as_str() == target
            }
        })
        .map(|(_, v)| std::ffi::OsString::from(v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn windows_resolution_prefers_exe_over_cmd_and_wraps_cmd_via_cmd_exe() {
        let dir = TempDir::new().unwrap();
        let cmd_file = dir.path().join("claude.cmd");
        let exe_file = dir.path().join("claude.exe");
        fs::write(&cmd_file, "@echo off\r\n").unwrap();

        if cfg!(windows) {
            let only_cmd = resolve_executable_in_paths(
                "claude",
                &[dir.path().to_path_buf()],
                Some(".COM;.EXE;.BAT;.CMD"),
            )
            .unwrap();
            assert_eq!(only_cmd, cmd_file);
            let spec = build_launch_spec(&only_cmd, &["-p".into(), "--verbose".into()]);
            assert_eq!(spec.program, PathBuf::from("cmd.exe"));
            assert_eq!(spec.args[0], "/d");
            assert_eq!(spec.args[1], "/c");
            assert_eq!(spec.args[2], cmd_file.to_string_lossy());
            assert_eq!(&spec.args[3..], &["-p", "--verbose"]);

            fs::write(&exe_file, b"mz").unwrap();
            let both = resolve_executable_in_paths(
                "claude",
                &[dir.path().to_path_buf()],
                Some(".CMD;.BAT;.EXE"),
            )
            .unwrap();
            assert_eq!(both, exe_file, ".exe must be prioritized over .cmd");
            let spec = build_launch_spec(&both, &["-p".into()]);
            assert_eq!(spec.program, exe_file);
            assert_eq!(spec.args, vec!["-p"]);
        } else {
            let unix_bin = dir.path().join("claude");
            fs::write(&unix_bin, "#!/bin/sh\n").unwrap();
            let found =
                resolve_executable_in_paths("claude", &[dir.path().to_path_buf()], None).unwrap();
            assert_eq!(found, unix_bin);
            let spec = build_launch_spec(&found, &["-p".into()]);
            assert_eq!(spec.program, unix_bin);
            assert_eq!(spec.args, vec!["-p"]);
        }
    }

    #[test]
    fn rejects_empty_or_missing_command() {
        let dir = TempDir::new().unwrap();
        assert!(matches!(
            resolve_executable_in_paths("   ", &[dir.path().to_path_buf()], None),
            Err(ProcessError::EmptyCommand)
        ));
        assert!(matches!(
            resolve_executable_in_paths(
                "definitely-missing-claude-bin",
                &[dir.path().to_path_buf()],
                None
            ),
            Err(ProcessError::CommandNotFound { .. })
        ));
    }

    #[test]
    fn formats_rfc3339_utc_timestamps_and_command_summaries() {
        assert_eq!(format_unix_rfc3339_utc(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_unix_rfc3339_utc(1_709_164_800, 42),
            "2024-02-29T00:00:00.042Z"
        );
        assert_eq!(display_command_summary("claude"), "claude");
        assert_eq!(
            display_command_summary("C:\\tools\\mock-claude.exe"),
            "mock-claude"
        );
    }
}
