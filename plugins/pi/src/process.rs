use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time::timeout;

const STDERR_RING_CAPACITY: usize = 20;
// Orderly shutdown grace after closing Pi's stdin before terminating the child tree.
const GRACEFUL_EXIT_BUDGET: Duration = Duration::from_millis(2000);
// Bounded wait for the stderr drain task to observe EOF after stdout closes (protects against
// orphaned descendants holding stderr open while deterministically capturing final diagnostics).
const STDERR_EOF_DRAIN_BUDGET: Duration = Duration::from_millis(500);
// Bounded capture ceiling for short-lived metadata CLI invocations (`--version`, `--list-models`).
const SHORT_CLI_PROBE_CEILING: Duration = Duration::from_secs(10);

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
    #[error("timed out waiting for short CLI probe '{program}'")]
    ProbeTimedOut { program: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// Strict LF (`0x0A`) JSONL frame reader complying with Pi's `rpc.md` framing specification.
///
/// Splits records exclusively on LF (`\n`), strips an optional preceding CR (`\r`), and never
/// splits on Unicode line/paragraph separators (`U+2028` / `U+2029`) embedded in JSON strings.
pub struct LfLineReader<R> {
    inner: R,
    buf: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> LfLineReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(4096),
        }
    }

    pub async fn next_frame(&mut self) -> Result<Option<String>, std::io::Error> {
        self.buf.clear();
        let bytes_read = self.inner.read_until(b'\n', &mut self.buf).await?;
        if bytes_read == 0 {
            return Ok(None);
        }
        if self.buf.ends_with(b"\n") {
            self.buf.pop();
        }
        if self.buf.ends_with(b"\r") {
            self.buf.pop();
        }
        String::from_utf8(self.buf.clone())
            .map(Some)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    }
}

pub struct PiProcess {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    pub stdout_frames: LfLineReader<BufReader<ChildStdout>>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    stderr_drain: Option<tokio::task::JoinHandle<()>>,
}

impl PiProcess {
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
        let stderr_drain = spawn_stderr_drain(stderr, Arc::clone(&stderr_tail), log_tag);

        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout_frames: LfLineReader::new(BufReader::new(stdout)),
            stderr_tail,
            stderr_drain: Some(stderr_drain),
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub async fn write_line(&mut self, line: &str) -> Result<(), std::io::Error> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "pi stdin already closed",
            ));
        };
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await
    }

    /// Wait for the stderr reader task to reach EOF (bounded) and return all buffered diagnostics.
    ///
    /// Prevents racing with child exit when stdout closes slightly before the stderr pipe drains.
    pub async fn drain_and_read_stderr(&mut self) -> String {
        if let Some(handle) = self.stderr_drain.take() {
            let _ = timeout(STDERR_EOF_DRAIN_BUDGET, handle).await;
        }
        let guard = self.stderr_tail.lock().await;
        guard.join("\n")
    }

    /// Gracefully close stdin so Pi performs orderly shutdown, then safely clean up the
    /// child process tree if it does not exit within the shutdown grace budget.
    pub async fn shutdown(mut self) {
        drop(self.stdin.take());
        if timeout(GRACEFUL_EXIT_BUDGET, self.child.wait())
            .await
            .is_err()
        {
            force_kill_process_tree(&mut self.child).await;
        }
    }
}

/// Run a short-lived non-interactive Pi CLI probe (`--version`, `--list-models`) and return stdout.
pub async fn run_cli_probe(
    command: &str,
    args: &[String],
    cwd: Option<&Path>,
    env_overrides: &BTreeMap<String, String>,
) -> Result<String, ProcessError> {
    let resolved = resolve_executable(command, env_overrides)?;
    let spec = build_launch_spec(&resolved, args);

    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = cwd
        && dir.is_dir()
    {
        cmd.current_dir(dir);
    }
    for (key, value) in env_overrides {
        cmd.env(key, value);
    }

    let mut child = cmd.spawn().map_err(|source| ProcessError::SpawnFailed {
        program: spec.program.display().to_string(),
        source,
    })?;
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or(ProcessError::MissingStdio("stdout"))?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or(ProcessError::MissingStdio("stderr"))?;

    let read_fut = async {
        let mut out_bytes = Vec::new();
        let mut err_bytes = Vec::new();
        let (out_res, err_res, status_res) = tokio::join!(
            tokio::io::AsyncReadExt::read_to_end(&mut stdout_pipe, &mut out_bytes),
            tokio::io::AsyncReadExt::read_to_end(&mut stderr_pipe, &mut err_bytes),
            child.wait(),
        );
        out_res?;
        let _ = err_res;
        let status = status_res?;
        Ok::<_, std::io::Error>((status, out_bytes, err_bytes))
    };

    match timeout(SHORT_CLI_PROBE_CEILING, read_fut).await {
        Ok(Ok((status, out_bytes, err_bytes))) => {
            if !status.success() {
                let stderr = String::from_utf8_lossy(&err_bytes).trim().to_string();
                return Err(ProcessError::SpawnFailed {
                    program: spec.program.display().to_string(),
                    source: std::io::Error::other(format!("probe exited with {status}: {stderr}")),
                });
            }
            Ok(String::from_utf8_lossy(&out_bytes).into_owned())
        }
        Ok(Err(source)) => Err(ProcessError::SpawnFailed {
            program: spec.program.display().to_string(),
            source,
        }),
        Err(_) => {
            force_kill_process_tree(&mut child).await;
            Err(ProcessError::ProbeTimedOut {
                program: spec.program.display().to_string(),
            })
        }
    }
}

async fn force_kill_process_tree(child: &mut Child) {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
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

/// Build a concise human-readable command summary (e.g. `"pi"`).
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

fn spawn_stderr_drain(
    stderr: ChildStderr,
    ring: Arc<Mutex<Vec<String>>>,
    log_tag: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut reader = LfLineReader::new(BufReader::new(stderr));
        while let Ok(Some(line)) = reader.next_frame().await {
            eprintln!("[pi][{log_tag}] {line}");
            let mut guard = ring.lock().await;
            if guard.len() >= STDERR_RING_CAPACITY {
                guard.remove(0);
            }
            guard.push(line);
        }
    })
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

    #[tokio::test]
    async fn lf_line_reader_preserves_unicode_separators_and_strips_crlf() {
        let payload = "line1\u{2028}mid\u{2029}end\r\nsecond\n";
        let mut reader = LfLineReader::new(BufReader::new(payload.as_bytes()));
        assert_eq!(
            reader.next_frame().await.expect("frame 1").as_deref(),
            Some("line1\u{2028}mid\u{2029}end")
        );
        assert_eq!(
            reader.next_frame().await.expect("frame 2").as_deref(),
            Some("second")
        );
        assert_eq!(reader.next_frame().await.expect("eof"), None);
    }

    #[test]
    fn resolves_platform_executable_and_wraps_windows_cmd() {
        let dir = TempDir::new().expect("tempdir");
        if cfg!(windows) {
            let cmd_file = dir.path().join("pi.cmd");
            let exe_file = dir.path().join("pi.exe");
            fs::write(&cmd_file, "@echo off\r\n").expect("write cmd");
            let only_cmd = resolve_executable_in_paths(
                "pi",
                &[dir.path().to_path_buf()],
                Some(".COM;.EXE;.BAT;.CMD"),
            )
            .expect("find cmd");
            assert_eq!(only_cmd, cmd_file);
            let spec = build_launch_spec(&only_cmd, &["--mode".into(), "rpc".into()]);
            assert_eq!(spec.program, PathBuf::from("cmd.exe"));
            assert_eq!(&spec.args[..2], &["/d", "/c"]);

            fs::write(&exe_file, b"mz").expect("write exe");
            let both =
                resolve_executable_in_paths("pi", &[dir.path().to_path_buf()], Some(".CMD;.EXE"))
                    .expect("prefer exe");
            assert_eq!(both, exe_file);
        } else {
            let bin = dir.path().join("pi");
            fs::write(&bin, "#!/bin/sh\n").expect("write bin");
            let found =
                resolve_executable_in_paths("pi", &[dir.path().to_path_buf()], None).expect("find");
            assert_eq!(found, bin);
        }
    }

    #[test]
    fn formats_rfc3339_utc_timestamps_and_command_summaries() {
        assert_eq!(format_unix_rfc3339_utc(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_unix_rfc3339_utc(1_709_164_800, 42),
            "2024-02-29T00:00:00.042Z"
        );
        assert_eq!(display_command_summary("pi"), "pi");
        assert_eq!(display_command_summary("C:\\tools\\mock-pi.exe"), "mock-pi");
    }
}
