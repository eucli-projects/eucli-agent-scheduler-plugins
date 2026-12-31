use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::config::PluginConfig;
use crate::process::{display_command_summary, now_rfc3339_utc, spawn_codex_app_server};
use crate::protocol::{WireManagedProcess, WireManagedProcessKind};
use crate::rpc::{RpcClient, RpcInbound, RpcInboundSink, RpcProcessHandle, RpcTransport};
use crate::session::{SessionError, evaluate_upstream_compat, fetch_model_list, handshake_codex};

pub const SHARED_PROCESS_ID: &str = "shared:default";

pub fn session_process_id(session_id: &str) -> String {
    format!("session:{session_id}")
}

pub enum CodexHostEvent {
    ProcessRegistered {
        host: Arc<CodexHost>,
    },
    ProcessExited {
        host_id: u64,
        process_id: String,
        reason: String,
    },
}

type RouteTable = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<RpcInbound>>>>;

struct CodexHostRouterSink {
    host_id: u64,
    process_id: String,
    kind: WireManagedProcessKind,
    routes: RouteTable,
    alive: Arc<AtomicBool>,
    intentional_stop: Arc<AtomicBool>,
    event_tx: mpsc::UnboundedSender<CodexHostEvent>,
}

impl RpcInboundSink for CodexHostRouterSink {
    fn on_inbound(&self, transport: &RpcTransport, msg: RpcInbound) {
        dispatch_inbound(&self.routes, self.kind, transport, msg);
    }

    fn on_eof(&self, reason: String) {
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.routes.lock() {
            guard.clear();
        }
        if !self.intentional_stop.load(Ordering::SeqCst) {
            let _ = self.event_tx.send(CodexHostEvent::ProcessExited {
                host_id: self.host_id,
                process_id: self.process_id.clone(),
                reason,
            });
        }
    }
}

pub struct CodexHost {
    pub host_id: u64,
    pub process_id: String,
    pub kind: WireManagedProcessKind,
    pub pid: Option<u32>,
    pub command: String,
    pub cwd: Option<String>,
    pub started_at: String,
    pub transport: RpcTransport,
    pub models_data: Vec<Value>,
    pub compat_warning: Option<String>,
    routes: RouteTable,
    alive: Arc<AtomicBool>,
    intentional_stop: Arc<AtomicBool>,
    process: AsyncMutex<Option<RpcProcessHandle>>,
}

struct HostSpawnSpec<'a> {
    host_id: u64,
    process_id: String,
    kind: WireManagedProcessKind,
    cfg: &'a PluginConfig,
    cwd: Option<&'a Path>,
    env: &'a BTreeMap<String, String>,
    event_tx: mpsc::UnboundedSender<CodexHostEvent>,
}

impl CodexHost {
    async fn spawn(spec: HostSpawnSpec<'_>) -> Result<Arc<Self>, SessionError> {
        let routes: RouteTable = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let intentional_stop = Arc::new(AtomicBool::new(false));
        let sink = CodexHostRouterSink {
            host_id: spec.host_id,
            process_id: spec.process_id.clone(),
            kind: spec.kind,
            routes: Arc::clone(&routes),
            alive: Arc::clone(&alive),
            intentional_stop: Arc::clone(&intentional_stop),
            event_tx: spec.event_tx,
        };

        let child =
            spawn_codex_app_server(&spec.cfg.command, &spec.cfg.extra_args, spec.cwd, spec.env)?;
        let rpc = RpcClient::from_child_with_sink(child, sink)?;
        let pid = rpc.pid();
        let started_at = now_rfc3339_utc();

        let init_res = async {
            let init_resp = handshake_codex(&rpc).await?;
            let compat_warning = evaluate_upstream_compat(&init_resp);
            let models_data = fetch_model_list(&rpc.transport()).await?;
            Ok::<_, SessionError>((models_data, compat_warning))
        }
        .await;

        let (models_data, compat_warning) = match init_res {
            Ok(data) => data,
            Err(err) => {
                intentional_stop.store(true, Ordering::SeqCst);
                rpc.shutdown().await;
                return Err(err);
            }
        };

        let (transport, proc_handle) = rpc.into_parts();

        Ok(Arc::new(Self {
            host_id: spec.host_id,
            process_id: spec.process_id,
            kind: spec.kind,
            pid,
            command: display_command_summary(&spec.cfg.command, &["app-server"]),
            cwd: spec.cwd.map(|p| p.display().to_string()),
            started_at,
            transport,
            models_data,
            compat_warning,
            routes,
            alive,
            intentional_stop,
            process: AsyncMutex::new(Some(proc_handle)),
        }))
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && !self.transport.is_closed()
    }

    pub fn was_intentionally_stopped(&self) -> bool {
        self.intentional_stop.load(Ordering::SeqCst)
    }

    pub fn mark_intentional_stop(&self) {
        self.intentional_stop.store(true, Ordering::SeqCst);
    }

    pub fn register_route(&self, thread_id: String) -> mpsc::UnboundedReceiver<RpcInbound> {
        let (tx, rx) = mpsc::unbounded_channel();
        if let Ok(mut guard) = self.routes.lock() {
            guard.insert(thread_id, tx);
        }
        rx
    }

    pub fn unregister_route(&self, thread_id: &str) {
        if let Ok(mut guard) = self.routes.lock() {
            guard.remove(thread_id);
        }
    }

    pub fn to_wire(&self, session_ids: Vec<String>) -> WireManagedProcess {
        WireManagedProcess {
            process_id: self.process_id.clone(),
            kind: self.kind,
            pid: self.pid,
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            session_ids,
            started_at: self.started_at.clone(),
        }
    }

    pub async fn terminate(&self) {
        self.intentional_stop.store(true, Ordering::SeqCst);
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.routes.lock() {
            guard.clear();
        }
        if let Some(proc_handle) = self.process.lock().await.take() {
            proc_handle.shutdown().await;
        }
    }
}

#[derive(Clone)]
pub struct CodexHostPool {
    next_host_id: Arc<AtomicU64>,
    shared: Arc<AsyncMutex<Option<Arc<CodexHost>>>>,
}

impl Default for CodexHostPool {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexHostPool {
    pub fn new() -> Self {
        Self {
            next_host_id: Arc::new(AtomicU64::new(1)),
            shared: Arc::new(AsyncMutex::new(None)),
        }
    }

    pub async fn active_shared(&self) -> Option<Arc<CodexHost>> {
        let slot = self.shared.lock().await;
        slot.as_ref().filter(|h| h.is_alive()).cloned()
    }

    pub async fn get_or_spawn_shared(
        &self,
        cfg: &PluginConfig,
        launch_cwd: Option<&Path>,
        event_tx: mpsc::UnboundedSender<CodexHostEvent>,
    ) -> Result<Arc<CodexHost>, SessionError> {
        let mut slot = self.shared.lock().await;
        if let Some(existing) = slot.as_ref()
            && existing.is_alive()
        {
            return Ok(Arc::clone(existing));
        }

        let host_id = self.next_host_id.fetch_add(1, Ordering::Relaxed);
        let host = CodexHost::spawn(HostSpawnSpec {
            host_id,
            process_id: SHARED_PROCESS_ID.to_string(),
            kind: WireManagedProcessKind::Shared,
            cfg,
            cwd: launch_cwd,
            env: &cfg.env,
            event_tx: event_tx.clone(),
        })
        .await?;

        *slot = Some(Arc::clone(&host));
        let _ = event_tx.send(CodexHostEvent::ProcessRegistered {
            host: Arc::clone(&host),
        });
        Ok(host)
    }

    pub async fn spawn_isolated(
        &self,
        session_id: &str,
        cfg: &PluginConfig,
        cwd: Option<&Path>,
        env: &BTreeMap<String, String>,
        event_tx: mpsc::UnboundedSender<CodexHostEvent>,
    ) -> Result<Arc<CodexHost>, SessionError> {
        let host_id = self.next_host_id.fetch_add(1, Ordering::Relaxed);
        CodexHost::spawn(HostSpawnSpec {
            host_id,
            process_id: session_process_id(session_id),
            kind: WireManagedProcessKind::Session,
            cfg,
            cwd,
            env,
            event_tx,
        })
        .await
    }

    pub async fn clear_shared_if_matches(&self, host_id: u64) -> Option<Arc<CodexHost>> {
        let mut slot = self.shared.lock().await;
        if slot.as_ref().is_some_and(|h| h.host_id == host_id) {
            slot.take()
        } else {
            None
        }
    }

    pub async fn shutdown_shared(&self) {
        let host = self.shared.lock().await.take();
        if let Some(h) = host {
            h.terminate().await;
        }
    }
}

fn dispatch_inbound(
    routes: &RouteTable,
    kind: WireManagedProcessKind,
    transport: &RpcTransport,
    msg: RpcInbound,
) {
    match msg {
        RpcInbound::Notification { method, params } => {
            let thread_id = extract_thread_id(&params);
            let Ok(guard) = routes.lock() else {
                return;
            };
            if let Some(tid) = thread_id {
                if let Some(tx) = guard.get(tid) {
                    let _ = tx.send(RpcInbound::Notification { method, params });
                }
                return;
            }
            if kind == WireManagedProcessKind::Session
                && guard.len() == 1
                && !matches!(
                    method.as_str(),
                    "configWarning" | "remoteControl/status/changed"
                )
                && let Some(tx) = guard.values().next()
            {
                let _ = tx.send(RpcInbound::Notification { method, params });
            }
        }
        RpcInbound::ServerRequest { id, method, params } => {
            let thread_id = extract_thread_id(&params);
            let routed = routes.lock().ok().is_some_and(|guard| {
                let target = if let Some(tid) = thread_id {
                    guard.get(tid)
                } else if kind == WireManagedProcessKind::Session && guard.len() == 1 {
                    guard.values().next()
                } else {
                    None
                };
                target.is_some_and(|tx| {
                    tx.send(RpcInbound::ServerRequest {
                        id: id.clone(),
                        method: method.clone(),
                        params: params.clone(),
                    })
                    .is_ok()
                })
            });
            if !routed {
                let _ = transport.respond_error(
                    id,
                    -32000,
                    format!("no active session route for codex request '{method}'"),
                );
            }
        }
    }
}

fn extract_thread_id(params: &Value) -> Option<&str> {
    params
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            params
                .pointer("/thread/id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
}
