use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::process::{build_tokio_command, terminate_owned_child_tree};

pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub const ACP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
pub const ACP_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

const PROCESS_EXIT_WAIT: Duration = Duration::from_millis(500);
const STDERR_TAIL_LINES: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn is_method_not_found(&self) -> bool {
        self.code == JSONRPC_METHOD_NOT_FOUND
    }

    pub fn display_detail(&self) -> String {
        if let Some(data) = &self.data {
            let extra = match data {
                Value::String(s) => Some(s.as_str()),
                Value::Object(map) => map
                    .get("details")
                    .or_else(|| map.get("message"))
                    .or_else(|| map.get("error"))
                    .and_then(Value::as_str),
                _ => None,
            };
            if let Some(detail) = extra
                && !detail.trim().is_empty()
            {
                return format!("{} (code {}: {})", self.message, self.code, detail);
            }
        }
        format!("{} (code {})", self.message, self.code)
    }
}

#[derive(Debug, Error)]
pub enum AcpCallError {
    #[error("ACP RPC error: {}", .0.display_detail())]
    Rpc(RpcError),
    #[error("ACP request timed out after {seconds}s while waiting for '{method}'")]
    Timeout { method: String, seconds: u64 },
    #[error("ACP transport error: {0}")]
    Transport(String),
}

impl AcpCallError {
    pub fn is_method_not_found(&self) -> bool {
        matches!(self, Self::Rpc(err) if err.is_method_not_found())
    }
}

#[derive(Debug, Clone)]
pub struct IncomingAgentNotification {
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone)]
pub struct IncomingAgentRequest {
    pub id: Value,
    pub method: String,
    pub params: Value,
}

#[derive(Clone, Default)]
pub struct StderrTail(Arc<Mutex<VecDeque<String>>>);

impl StderrTail {
    fn push(&self, line: &str) {
        if let Ok(mut guard) = self.0.lock() {
            if guard.len() == STDERR_TAIL_LINES {
                guard.pop_front();
            }
            guard.push_back(line.to_string());
        }
    }

    pub fn text(&self) -> String {
        self.0
            .lock()
            .map(|guard| guard.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, AcpCallError>>>>>;

#[derive(Clone)]
pub struct AcpRpc {
    write_tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
    next_id: Arc<AtomicU64>,
    stderr: StderrTail,
    display_prog: Arc<String>,
}

impl AcpRpc {
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, AcpCallError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .map_err(|_| AcpCallError::Transport("pending request map poisoned".into()))?;
            guard.insert(id, tx);
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        if let Err(err) = self.send_raw(&payload) {
            if let Ok(mut guard) = self.pending.lock() {
                guard.remove(&id);
            }
            return Err(AcpCallError::Transport(self.format_error(&err)));
        }

        rx.await.map_err(|_| {
            AcpCallError::Transport(self.format_error("ACP subprocess closed before responding"))
        })?
    }

    pub async fn request_bounded(
        &self,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<Value, AcpCallError> {
        tokio::time::timeout(budget, self.request(method, params))
            .await
            .map_err(|_| AcpCallError::Timeout {
                method: method.to_string(),
                seconds: budget.as_secs(),
            })?
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        self.send_raw(&payload)
    }

    pub fn respond_result(&self, id: Value, result: Value) -> Result<(), String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        });
        self.send_raw(&payload)
    }

    pub fn respond_error(&self, id: Value, code: i64, message: &str) -> Result<(), String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        });
        self.send_raw(&payload)
    }

    pub fn format_error(&self, detail: &str) -> String {
        let tail = self.stderr.text();
        if tail.is_empty() || detail.contains(tail.trim()) {
            format!("{}: {detail}", self.display_prog)
        } else {
            format!("{}: {detail}\n{tail}", self.display_prog)
        }
    }

    pub fn is_closed(&self) -> bool {
        self.write_tx.is_closed()
    }

    fn send_raw(&self, payload: &Value) -> Result<(), String> {
        let line = serde_json::to_string(payload)
            .map_err(|err| format!("failed to serialize ACP JSON-RPC frame: {err}"))?;
        self.write_tx
            .send(line)
            .map_err(|_| "ACP subprocess stdin writer is closed".to_string())
    }
}

pub struct AcpProcess {
    child: Child,
    writer_task: JoinHandle<()>,
    reader_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
}

impl AcpProcess {
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub async fn shutdown(mut self) {
        self.writer_task.abort();
        let _ = tokio::time::timeout(PROCESS_EXIT_WAIT, self.child.wait()).await;
        terminate_owned_child_tree(&mut self.child).await;
        self.reader_task.abort();
        self.stderr_task.abort();
    }
}

pub struct AcpChannels {
    pub notifications: mpsc::UnboundedReceiver<IncomingAgentNotification>,
    pub requests: mpsc::UnboundedReceiver<IncomingAgentRequest>,
}

pub trait AcpInboundSink: Send + 'static {
    fn on_notification(&self, notif: IncomingAgentNotification);
    fn on_request(&self, rpc: &AcpRpc, req: IncomingAgentRequest);
    fn on_eof(&self, reason: String);
}

pub fn spawn_acp_subprocess_with_sink<S: AcpInboundSink>(
    resolved_program: &Path,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    sink: S,
) -> Result<(AcpRpc, AcpProcess), String> {
    let mut cmd = build_tokio_command(resolved_program, args, Some(cwd), env);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| {
        format!(
            "failed to spawn Antigravity ACP subprocess '{}': {err}",
            resolved_program.display()
        )
    })?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "failed to capture Antigravity ACP stdin".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture Antigravity ACP stdout".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "failed to capture Antigravity ACP stderr".to_string())?;

    let display_prog = Arc::new(resolved_program.display().to_string());
    let stderr = StderrTail::default();
    let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
    let (write_tx, write_rx) = mpsc::unbounded_channel::<String>();

    let rpc = AcpRpc {
        write_tx,
        pending: Arc::clone(&pending),
        next_id: Arc::new(AtomicU64::new(1)),
        stderr: stderr.clone(),
        display_prog: Arc::clone(&display_prog),
    };

    let writer_task = tokio::spawn(run_writer(stdin, write_rx));
    let stderr_task = tokio::spawn(run_stderr_drain(stderr_pipe, stderr.clone()));
    let reader_task = tokio::spawn(run_reader(
        stdout,
        pending,
        rpc.clone(),
        sink,
        stderr,
        display_prog,
    ));

    let process = AcpProcess {
        child,
        writer_task,
        reader_task,
        stderr_task,
    };

    Ok((rpc, process))
}

async fn run_writer(
    mut stdin: tokio::process::ChildStdin,
    mut rx: mpsc::UnboundedReceiver<String>,
) {
    while let Some(mut line) = rx.recv().await {
        line.push('\n');
        if stdin.write_all(line.as_bytes()).await.is_err() {
            break;
        }
        if stdin.flush().await.is_err() {
            break;
        }
    }
    let _ = stdin.shutdown().await;
}

async fn run_stderr_drain(stderr_pipe: tokio::process::ChildStderr, tail: StderrTail) {
    let mut reader = BufReader::new(stderr_pipe);
    let mut line = String::new();
    while let Ok(bytes) = reader.read_line(&mut line).await {
        if bytes == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            tracing::debug!(target: "antigravity::stderr", "{trimmed}");
            tail.push(trimmed);
        }
        line.clear();
    }
}

async fn run_reader<S: AcpInboundSink>(
    stdout: tokio::process::ChildStdout,
    pending: PendingMap,
    rpc: AcpRpc,
    sink: S,
    stderr: StderrTail,
    display_prog: Arc<String>,
) {
    let mut reader = BufReader::new(stdout);
    let mut buf = String::new();
    let disconnect_reason = loop {
        buf.clear();
        match reader.read_line(&mut buf).await {
            Ok(0) => break "Antigravity ACP stdout closed (EOF)".to_string(),
            Ok(_) => {
                let trimmed = buf.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(frame) => dispatch_frame(frame, &pending, &rpc, &sink),
                    Err(err) => {
                        tracing::warn!("ignoring non-JSON line from Antigravity ACP stdout: {err}");
                    }
                }
            }
            Err(err) => break format!("Antigravity ACP stdout read error: {err}"),
        }
    };

    let tail = stderr.text();
    let detail = if tail.is_empty() {
        format!("{display_prog}: {disconnect_reason}")
    } else {
        format!("{display_prog}: {disconnect_reason}\n{tail}")
    };
    if let Ok(mut guard) = pending.lock() {
        for (_, waiter) in guard.drain() {
            let _ = waiter.send(Err(AcpCallError::Transport(detail.clone())));
        }
    }
    sink.on_eof(detail);
}

fn dispatch_frame<S: AcpInboundSink>(frame: Value, pending: &PendingMap, rpc: &AcpRpc, sink: &S) {
    let method = frame.get("method").and_then(Value::as_str);
    let id = frame.get("id");

    match (method, id) {
        (Some(method_name), Some(req_id)) => {
            sink.on_request(
                rpc,
                IncomingAgentRequest {
                    id: req_id.clone(),
                    method: method_name.to_string(),
                    params: frame.get("params").cloned().unwrap_or(Value::Null),
                },
            );
        }
        (Some(method_name), None) => {
            sink.on_notification(IncomingAgentNotification {
                method: method_name.to_string(),
                params: frame.get("params").cloned().unwrap_or(Value::Null),
            });
        }
        (None, Some(resp_id)) => {
            if let Some(num_id) = resp_id.as_u64() {
                resolve_pending_response(num_id, &frame, pending);
            }
        }
        (None, None) => {}
    }
}

fn resolve_pending_response(id: u64, frame: &Value, pending: &PendingMap) {
    let waiter = pending.lock().ok().and_then(|mut guard| guard.remove(&id));
    let Some(tx) = waiter else {
        return;
    };
    if let Some(err_obj) = frame.get("error") {
        let code = err_obj
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or(-32000);
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown ACP JSON-RPC error")
            .to_string();
        let data = err_obj.get("data").cloned();
        let _ = tx.send(Err(AcpCallError::Rpc(RpcError {
            code,
            message,
            data,
        })));
    } else {
        let result = frame.get("result").cloned().unwrap_or(Value::Null);
        let _ = tx.send(Ok(result));
    }
}
