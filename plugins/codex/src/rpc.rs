use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot};

const STDERR_RING_CAPACITY: usize = 32;
// Resource-protection grace window when tearing down a child after closing stdin.
const CHILD_SHUTDOWN_GRACE: Duration = Duration::from_millis(1500);

type PendingMap = HashMap<RpcId, oneshot::Sender<Result<Value, RpcError>>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcId {
    Int(i64),
    Str(String),
}

impl fmt::Display for RpcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(n) => write!(f, "{n}"),
            Self::Str(s) => write!(f, "{s}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RpcFrame {
    ServerRequest {
        id: RpcId,
        method: String,
        params: Value,
    },
    Response {
        id: RpcId,
        result: Result<Value, RpcErrorObject>,
    },
    Notification {
        method: String,
        params: Value,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum RpcInbound {
    ServerRequest {
        id: RpcId,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

#[derive(Debug, Error)]
pub enum RpcError {
    #[error("invalid JSON-RPC frame: {0}")]
    InvalidFrame(String),
    #[error("failed to serialize JSON-RPC message: {source}")]
    Serialize {
        #[source]
        source: serde_json::Error,
    },
    #[error("Codex app-server returned JSON-RPC error ({code}): {message}")]
    Remote {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    #[error("Codex app-server transport closed: {reason}")]
    Closed { reason: String },
}

pub fn parse_rpc_frame(line: &str) -> Result<RpcFrame, RpcError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(RpcError::InvalidFrame("empty line".into()));
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| RpcError::InvalidFrame(format!("invalid JSON: {e}")))?;
    let obj = val
        .as_object()
        .ok_or_else(|| RpcError::InvalidFrame("frame must be a JSON object".into()))?;

    let id = match obj.get("id") {
        Some(v) if !v.is_null() => Some(
            serde_json::from_value::<RpcId>(v.clone())
                .map_err(|e| RpcError::InvalidFrame(format!("invalid id: {e}")))?,
        ),
        _ => None,
    };
    let method = match obj.get("method") {
        Some(Value::String(m)) => Some(m.clone()),
        Some(_) => return Err(RpcError::InvalidFrame("method must be a string".into())),
        None => None,
    };

    if let (Some(id), Some(method)) = (id.clone(), method.clone()) {
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        return Ok(RpcFrame::ServerRequest { id, method, params });
    }
    if let Some(id) = id {
        if let Some(err_val) = obj.get("error") {
            let err_obj: RpcErrorObject = serde_json::from_value(err_val.clone())
                .map_err(|e| RpcError::InvalidFrame(format!("invalid error object: {e}")))?;
            return Ok(RpcFrame::Response {
                id,
                result: Err(err_obj),
            });
        }
        if let Some(res_val) = obj.get("result") {
            return Ok(RpcFrame::Response {
                id,
                result: Ok(res_val.clone()),
            });
        }
        return Err(RpcError::InvalidFrame(
            "response frame missing both result and error".into(),
        ));
    }
    if let Some(method) = method {
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        return Ok(RpcFrame::Notification { method, params });
    }
    Err(RpcError::InvalidFrame(
        "frame missing both id and method".into(),
    ))
}

#[derive(Clone)]
pub struct RpcTransport {
    next_id: Arc<AtomicI64>,
    write_tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<PendingMap>>,
    stderr_ring: Arc<Mutex<VecDeque<String>>>,
}

pub struct RpcClient {
    transport: RpcTransport,
    child: Option<Child>,
}

impl RpcClient {
    pub fn from_child(
        mut child: Child,
    ) -> Result<(Self, mpsc::UnboundedReceiver<RpcInbound>), RpcError> {
        let stdin = child.stdin.take().ok_or_else(|| RpcError::Closed {
            reason: "child stdin pipe unavailable".into(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| RpcError::Closed {
            reason: "child stdout pipe unavailable".into(),
        })?;
        let stderr = child.stderr.take();
        let stderr_ring = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_RING_CAPACITY)));
        if let Some(err_pipe) = stderr {
            spawn_stderr_drain(err_pipe, Arc::clone(&stderr_ring));
        }
        let (transport, rx) = spawn_io_tasks(stdout, stdin, stderr_ring);
        Ok((
            Self {
                transport,
                child: Some(child),
            },
            rx,
        ))
    }

    pub fn from_io<R, W>(reader: R, writer: W) -> (Self, mpsc::UnboundedReceiver<RpcInbound>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let stderr_ring = Arc::new(Mutex::new(VecDeque::new()));
        let (transport, rx) = spawn_io_tasks(reader, writer, stderr_ring);
        (
            Self {
                transport,
                child: None,
            },
            rx,
        )
    }

    pub fn transport(&self) -> RpcTransport {
        self.transport.clone()
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.transport.request(method, params).await
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        self.transport.notify(method, params)
    }

    pub fn respond_ok(&self, id: RpcId, result: Value) -> Result<(), RpcError> {
        self.transport.respond_ok(id, result)
    }

    pub fn respond_error(
        &self,
        id: RpcId,
        code: i64,
        message: impl Into<String>,
    ) -> Result<(), RpcError> {
        self.transport.respond_error(id, code, message)
    }

    pub fn stderr_snapshot(&self) -> String {
        self.transport.stderr_snapshot()
    }

    pub async fn shutdown(mut self) {
        // Close stdin first by dropping the transport handle after detaching the child.
        let child = self.child.take();
        drop(self.transport);
        if let Some(mut child) = child
            && tokio::time::timeout(CHILD_SHUTDOWN_GRACE, child.wait())
                .await
                .is_err()
        {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

impl RpcTransport {
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = RpcId::Int(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().expect("pending lock");
            guard.insert(id.clone(), tx);
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.send_value(&payload) {
            let mut guard = self.pending.lock().expect("pending lock");
            guard.remove(&id);
            return Err(err);
        }
        match rx.await {
            Ok(res) => res,
            Err(_) => Err(RpcError::Closed {
                reason: self.format_closed_reason("response channel dropped"),
            }),
        }
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        self.send_value(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    pub fn respond_ok(&self, id: RpcId, result: Value) -> Result<(), RpcError> {
        self.send_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
    }

    pub fn respond_error(
        &self,
        id: RpcId,
        code: i64,
        message: impl Into<String>,
    ) -> Result<(), RpcError> {
        self.send_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message.into(),
            }
        }))
    }

    pub fn stderr_snapshot(&self) -> String {
        let guard = self.stderr_ring.lock().expect("stderr lock");
        guard.iter().cloned().collect::<Vec<_>>().join(" | ")
    }

    fn send_value(&self, val: &Value) -> Result<(), RpcError> {
        let mut line =
            serde_json::to_string(val).map_err(|source| RpcError::Serialize { source })?;
        line.push('\n');
        self.write_tx.send(line).map_err(|_| RpcError::Closed {
            reason: self.format_closed_reason("writer channel closed"),
        })
    }

    fn format_closed_reason(&self, base: &str) -> String {
        let stderr = self.stderr_snapshot();
        if stderr.is_empty() {
            base.to_string()
        } else {
            format!("{base}; stderr: {stderr}")
        }
    }
}

fn spawn_io_tasks<R, W>(
    reader: R,
    mut writer: W,
    stderr_ring: Arc<Mutex<VecDeque<String>>>,
) -> (RpcTransport, mpsc::UnboundedReceiver<RpcInbound>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
    let (inbound_tx, inbound_rx) = mpsc::unbounded_channel::<RpcInbound>();
    let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));

    tokio::spawn(async move {
        while let Some(line) = write_rx.recv().await {
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    let pending_reader = Arc::clone(&pending);
    let stderr_reader = Arc::clone(&stderr_ring);
    tokio::spawn(async move {
        run_stdout_reader(reader, pending_reader, inbound_tx, stderr_reader).await;
    });

    let transport = RpcTransport {
        next_id: Arc::new(AtomicI64::new(1)),
        write_tx,
        pending,
        stderr_ring,
    };
    (transport, inbound_rx)
}

async fn run_stdout_reader<R: AsyncRead + Unpin>(
    reader: R,
    pending: Arc<Mutex<PendingMap>>,
    inbound_tx: mpsc::UnboundedSender<RpcInbound>,
    stderr_ring: Arc<Mutex<VecDeque<String>>>,
) {
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    let close_reason = loop {
        line.clear();
        match buf_reader.read_line(&mut line).await {
            Ok(0) => break "Codex app-server stdout closed (EOF)".to_string(),
            Ok(_) => {
                if line.trim().is_empty() {
                    continue;
                }
                dispatch_inbound_line(&line, &pending, &inbound_tx);
            }
            Err(err) => break format!("Codex app-server stdout read error: {err}"),
        }
    };

    let stderr = {
        let guard = stderr_ring.lock().expect("stderr lock");
        guard.iter().cloned().collect::<Vec<_>>().join(" | ")
    };
    let full_reason = if stderr.is_empty() {
        close_reason
    } else {
        format!("{close_reason}; stderr: {stderr}")
    };

    let mut guard = pending.lock().expect("pending lock");
    for (_, tx) in guard.drain() {
        let _ = tx.send(Err(RpcError::Closed {
            reason: full_reason.clone(),
        }));
    }
}

fn dispatch_inbound_line(
    line: &str,
    pending: &Arc<Mutex<PendingMap>>,
    inbound_tx: &mpsc::UnboundedSender<RpcInbound>,
) {
    match parse_rpc_frame(line) {
        Ok(RpcFrame::Response { id, result }) => {
            let sender = pending.lock().expect("pending lock").remove(&id);
            if let Some(tx) = sender {
                let mapped = result.map_err(|err| RpcError::Remote {
                    code: err.code,
                    message: err.message,
                    data: err.data,
                });
                let _ = tx.send(mapped);
            } else {
                tracing::debug!(%id, "received response for unknown JSON-RPC request id");
            }
        }
        Ok(RpcFrame::Notification { method, params }) => {
            let _ = inbound_tx.send(RpcInbound::Notification { method, params });
        }
        Ok(RpcFrame::ServerRequest { id, method, params }) => {
            let _ = inbound_tx.send(RpcInbound::ServerRequest { id, method, params });
        }
        Err(err) => {
            tracing::warn!(%err, "ignoring malformed stdout line from codex app-server");
        }
    }
}

fn spawn_stderr_drain<R: AsyncRead + Unpin + Send + 'static>(
    stderr: R,
    ring: Arc<Mutex<VecDeque<String>>>,
) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    tracing::debug!(target: "codex_stderr", "{trimmed}");
                    let mut guard = ring.lock().expect("stderr lock");
                    if guard.len() >= STDERR_RING_CAPACITY {
                        guard.pop_front();
                    }
                    guard.push_back(trimmed.to_string());
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[test]
    fn parses_frames_with_omitted_jsonrpc_field() {
        let resp = parse_rpc_frame(r#"{"id":1,"result":{"userAgent":"codex/0.172.0"}}"#)
            .expect("parse response without jsonrpc");
        assert_eq!(
            resp,
            RpcFrame::Response {
                id: RpcId::Int(1),
                result: Ok(json!({"userAgent": "codex/0.172.0"})),
            }
        );

        let err_resp =
            parse_rpc_frame(r#"{"id":"req-2","error":{"code":-32602,"message":"invalid params"}}"#)
                .expect("parse error response");
        assert_eq!(
            err_resp,
            RpcFrame::Response {
                id: RpcId::Str("req-2".into()),
                result: Err(RpcErrorObject {
                    code: -32602,
                    message: "invalid params".into(),
                    data: None,
                }),
            }
        );

        let notif = parse_rpc_frame(
            r#"{"method":"configWarning","params":{"summary":"deprecated setting"}}"#,
        )
        .expect("parse notification without jsonrpc");
        assert_eq!(
            notif,
            RpcFrame::Notification {
                method: "configWarning".into(),
                params: json!({"summary": "deprecated setting"}),
            }
        );

        let req = parse_rpc_frame(
            r#"{"id":9,"method":"item/commandExecution/requestApproval","params":{"itemId":"c1"}}"#,
        )
        .expect("parse server request");
        assert_eq!(
            req,
            RpcFrame::ServerRequest {
                id: RpcId::Int(9),
                method: "item/commandExecution/requestApproval".into(),
                params: json!({"itemId": "c1"}),
            }
        );

        assert!(parse_rpc_frame(r#"{"id":1}"#).is_err());
        assert!(parse_rpc_frame(r#"{}"#).is_err());
    }

    #[tokio::test]
    async fn matches_response_by_id_across_interleaved_notifications() {
        let (client_read, mut server_write) = tokio::io::duplex(4096);
        let (server_read, client_write) = tokio::io::duplex(4096);
        let (client, mut inbound_rx) = RpcClient::from_io(client_read, client_write);

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let line = lines.next_line().await.expect("read").expect("line");
            let req: Value = serde_json::from_str(&line).expect("json");
            let id = req["id"].clone();
            assert_eq!(req["method"], "model/list");

            // Emit two notifications WITHOUT "jsonrpc" BEFORE the response!
            server_write
                .write_all(b"{\"method\":\"configWarning\",\"params\":{\"summary\":\"warn\"}}\n")
                .await
                .expect("write notif1");
            server_write
                .write_all(b"{\"method\":\"remoteControl/status/changed\",\"params\":{}}\n")
                .await
                .expect("write notif2");
            let resp = format!("{{\"id\":{id},\"result\":{{\"data\":[]}}}}\n");
            server_write
                .write_all(resp.as_bytes())
                .await
                .expect("write resp");
            server_write.flush().await.expect("flush");
        });

        let result = client.request("model/list", json!({})).await.expect("ok");
        assert_eq!(result, json!({"data": []}));

        let first = inbound_rx.recv().await.expect("notif 1");
        assert_eq!(
            first,
            RpcInbound::Notification {
                method: "configWarning".into(),
                params: json!({"summary": "warn"}),
            }
        );
        let second = inbound_rx.recv().await.expect("notif 2");
        assert_eq!(
            second,
            RpcInbound::Notification {
                method: "remoteControl/status/changed".into(),
                params: json!({}),
            }
        );
        server.await.expect("server done");
    }
}
