use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::acp::{
    ACP_HANDSHAKE_TIMEOUT, AcpChannels, AcpInboundSink, AcpProcess, AcpRpc,
    IncomingAgentNotification, IncomingAgentRequest, JSONRPC_METHOD_NOT_FOUND,
    spawn_acp_subprocess_with_sink,
};
use crate::compat::{self, UpstreamCheckOutcome};
use crate::config::AntigravityConfig;
use crate::mapper::{self, AcpCapabilities};
use crate::process::{display_command_summary, now_rfc3339_utc, resolve_executable};
use crate::protocol::{WireManagedProcess, WireManagedProcessKind};

pub const SHARED_PROCESS_ID: &str = "shared:default";

pub fn session_process_id(session_id: &str) -> String {
    format!("session:{session_id}")
}

pub enum AcpHostEvent {
    ProcessRegistered {
        host: Arc<AcpHost>,
    },
    ProcessExited {
        host_id: u64,
        process_id: String,
        reason: String,
    },
}

struct SessionRoute {
    notif_tx: mpsc::UnboundedSender<IncomingAgentNotification>,
    req_tx: mpsc::UnboundedSender<IncomingAgentRequest>,
}

type RouteTable = Arc<Mutex<HashMap<String, SessionRoute>>>;

struct HostRouterSink {
    host_id: u64,
    process_id: String,
    kind: WireManagedProcessKind,
    routes: RouteTable,
    alive: Arc<AtomicBool>,
    intentional_stop: Arc<AtomicBool>,
    event_tx: mpsc::UnboundedSender<AcpHostEvent>,
}

impl AcpInboundSink for HostRouterSink {
    fn on_notification(&self, notif: IncomingAgentNotification) {
        route_notification(&self.routes, self.kind, notif);
    }

    fn on_request(&self, rpc: &AcpRpc, req: IncomingAgentRequest) {
        route_agent_request(&self.routes, self.kind, rpc, req);
    }

    fn on_eof(&self, reason: String) {
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.routes.lock() {
            guard.clear();
        }
        if !self.intentional_stop.load(Ordering::SeqCst) {
            let _ = self.event_tx.send(AcpHostEvent::ProcessExited {
                host_id: self.host_id,
                process_id: self.process_id.clone(),
                reason,
            });
        }
    }
}

pub struct AcpHost {
    pub host_id: u64,
    pub process_id: String,
    pub kind: WireManagedProcessKind,
    pub pid: Option<u32>,
    pub command: String,
    pub cwd: Option<String>,
    pub started_at: String,
    pub rpc: AcpRpc,
    pub caps: AcpCapabilities,
    pub compat_warning: Option<String>,
    routes: RouteTable,
    alive: Arc<AtomicBool>,
    intentional_stop: Arc<AtomicBool>,
    process: AsyncMutex<Option<AcpProcess>>,
}

struct HostSpawnSpec<'a> {
    host_id: u64,
    process_id: String,
    kind: WireManagedProcessKind,
    command_summary: String,
    resolved_program: &'a Path,
    args: &'a [String],
    cwd: &'a Path,
    env: &'a BTreeMap<String, String>,
    event_tx: mpsc::UnboundedSender<AcpHostEvent>,
}

impl AcpHost {
    async fn spawn(spec: HostSpawnSpec<'_>) -> Result<Arc<Self>, String> {
        let routes: RouteTable = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let intentional_stop = Arc::new(AtomicBool::new(false));
        let sink = HostRouterSink {
            host_id: spec.host_id,
            process_id: spec.process_id.clone(),
            kind: spec.kind,
            routes: Arc::clone(&routes),
            alive: Arc::clone(&alive),
            intentional_stop: Arc::clone(&intentional_stop),
            event_tx: spec.event_tx,
        };

        let (rpc, process) = spawn_acp_subprocess_with_sink(
            spec.resolved_program,
            spec.args,
            spec.cwd,
            spec.env,
            sink,
        )?;
        let pid = process.pid();
        let started_at = now_rfc3339_utc();

        let init_res = match rpc
            .request_bounded(
                "initialize",
                mapper::build_initialize_params(),
                ACP_HANDSHAKE_TIMEOUT,
            )
            .await
        {
            Ok(val) => val,
            Err(err) => {
                intentional_stop.store(true, Ordering::SeqCst);
                drop(rpc);
                process.shutdown().await;
                return Err(err.to_string());
            }
        };

        let caps = mapper::parse_initialize_capabilities(&init_res);
        let compat_warning = inspect_upstream_compatibility(&init_res);

        Ok(Arc::new(Self {
            host_id: spec.host_id,
            process_id: spec.process_id,
            kind: spec.kind,
            pid,
            command: spec.command_summary,
            cwd: Some(spec.cwd.display().to_string()),
            started_at,
            rpc,
            caps,
            compat_warning,
            routes,
            alive,
            intentional_stop,
            process: AsyncMutex::new(Some(process)),
        }))
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && !self.rpc.is_closed()
    }

    pub fn was_intentionally_stopped(&self) -> bool {
        self.intentional_stop.load(Ordering::SeqCst)
    }

    pub fn mark_intentional_stop(&self) {
        self.intentional_stop.store(true, Ordering::SeqCst);
    }

    pub fn register_route(&self, acp_session_id: String) -> AcpChannels {
        let (notif_tx, notif_rx) = mpsc::unbounded_channel();
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        if let Ok(mut guard) = self.routes.lock() {
            guard.insert(acp_session_id, SessionRoute { notif_tx, req_tx });
        }
        AcpChannels {
            notifications: notif_rx,
            requests: req_rx,
        }
    }

    pub fn unregister_route(&self, acp_session_id: &str) {
        if let Ok(mut guard) = self.routes.lock() {
            guard.remove(acp_session_id);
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
        if let Some(proc) = self.process.lock().await.take() {
            proc.shutdown().await;
        }
    }
}

#[derive(Clone)]
pub struct AcpHostPool {
    next_host_id: Arc<AtomicU64>,
    shared: Arc<AsyncMutex<Option<Arc<AcpHost>>>>,
}

impl Default for AcpHostPool {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpHostPool {
    pub fn new() -> Self {
        Self {
            next_host_id: Arc::new(AtomicU64::new(1)),
            shared: Arc::new(AsyncMutex::new(None)),
        }
    }

    pub async fn get_or_spawn_shared(
        &self,
        cfg: &AntigravityConfig,
        launch_cwd: &Path,
        event_tx: mpsc::UnboundedSender<AcpHostEvent>,
    ) -> Result<Arc<AcpHost>, String> {
        let mut slot = self.shared.lock().await;
        if let Some(existing) = slot.as_ref()
            && existing.is_alive()
        {
            return Ok(Arc::clone(existing));
        }

        let resolved = resolve_executable(&cfg.command)?;
        let args = cfg.build_acp_args(None);
        let host_id = self.next_host_id.fetch_add(1, Ordering::Relaxed);
        let host = AcpHost::spawn(HostSpawnSpec {
            host_id,
            process_id: SHARED_PROCESS_ID.to_string(),
            kind: WireManagedProcessKind::Shared,
            command_summary: display_command_summary(&cfg.command, &["acp"]),
            resolved_program: &resolved,
            args: &args,
            cwd: launch_cwd,
            env: &cfg.env,
            event_tx: event_tx.clone(),
        })
        .await?;

        *slot = Some(Arc::clone(&host));
        let _ = event_tx.send(AcpHostEvent::ProcessRegistered {
            host: Arc::clone(&host),
        });
        Ok(host)
    }

    pub async fn spawn_isolated(
        &self,
        session_id: &str,
        cfg: &AntigravityConfig,
        sandbox_active: bool,
        cwd: &Path,
        env: &BTreeMap<String, String>,
        event_tx: mpsc::UnboundedSender<AcpHostEvent>,
    ) -> Result<Arc<AcpHost>, String> {
        let resolved = resolve_executable(&cfg.command)?;
        let args = cfg.build_acp_args(Some(sandbox_active));
        let host_id = self.next_host_id.fetch_add(1, Ordering::Relaxed);
        AcpHost::spawn(HostSpawnSpec {
            host_id,
            process_id: session_process_id(session_id),
            kind: WireManagedProcessKind::Session,
            command_summary: display_command_summary(&cfg.command, &["acp"]),
            resolved_program: &resolved,
            args: &args,
            cwd,
            env,
            event_tx,
        })
        .await
    }

    pub async fn clear_shared_if_matches(&self, host_id: u64) -> Option<Arc<AcpHost>> {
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

fn route_notification(
    routes: &RouteTable,
    kind: WireManagedProcessKind,
    notif: IncomingAgentNotification,
) {
    let session_id = notif.params.get("sessionId").and_then(Value::as_str);
    let Ok(guard) = routes.lock() else {
        return;
    };
    if let Some(sid) = session_id {
        if let Some(target) = guard.get(sid) {
            let _ = target.notif_tx.send(notif);
        }
        return;
    }
    if kind == WireManagedProcessKind::Session
        && guard.len() == 1
        && let Some(target) = guard.values().next()
    {
        let _ = target.notif_tx.send(notif);
    }
}

fn route_agent_request(
    routes: &RouteTable,
    kind: WireManagedProcessKind,
    rpc: &AcpRpc,
    req: IncomingAgentRequest,
) {
    if req.method != "session/request_permission" {
        let _ = rpc.respond_error(
            req.id,
            JSONRPC_METHOD_NOT_FOUND,
            &format!("unsupported client method '{}'", req.method),
        );
        return;
    }
    let session_id = req.params.get("sessionId").and_then(Value::as_str);
    let routed = routes.lock().ok().is_some_and(|guard| {
        if let Some(sid) = session_id {
            guard
                .get(sid)
                .is_some_and(|target| target.req_tx.send(req.clone()).is_ok())
        } else if kind == WireManagedProcessKind::Session && guard.len() == 1 {
            guard
                .values()
                .next()
                .is_some_and(|target| target.req_tx.send(req.clone()).is_ok())
        } else {
            false
        }
    });
    if !routed {
        let cancelled = mapper::build_permission_outcome(None);
        let _ = rpc.respond_result(req.id, cancelled);
    }
}

fn inspect_upstream_compatibility(init_res: &Value) -> Option<String> {
    match compat::evaluate_initialize_version(init_res) {
        UpstreamCheckOutcome::Compatible { .. } => None,
        UpstreamCheckOutcome::Untested { warning, .. } => {
            tracing::warn!("{warning}");
            Some(warning)
        }
        UpstreamCheckOutcome::Unparseable { diagnostic, .. } => {
            tracing::warn!("{diagnostic}");
            None
        }
    }
}
