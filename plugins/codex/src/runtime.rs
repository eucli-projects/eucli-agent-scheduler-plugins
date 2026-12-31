use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::codex_host::{CodexHost, CodexHostEvent, CodexHostPool};
use crate::config::PluginConfig;
use crate::options::build_option_descriptors;
use crate::process::spawn_codex_app_server;
use crate::protocol::{
    HostMessage, PLUGIN_ID, PluginCapabilities, PluginEnvelope, PluginMessage, SessionOpenMode,
    WireContentBlock, WireEventBody, WireManagedProcess, WireManagedProcessKind,
    WireOptionDescriptor, decode_host_line, encode_plugin_line,
};
use crate::rpc::RpcClient;
use crate::session::{
    OpenSessionRequest, OpenedSession, SessionCommand, SessionError, SessionHandle,
    evaluate_upstream_compat, fetch_model_list, handshake_codex, open_session,
};

const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

enum LoopEvent {
    HostEvent(CodexHostEvent),
    SessionOpenDone {
        request_id: String,
        session_id: String,
        result: Result<OpenedSession, SessionError>,
    },
    SessionCloseFinished {
        request_id: String,
        session_id: String,
    },
    ProcessStopFinished {
        request_id: String,
        process_id: String,
        closed_session_ids: Vec<String>,
    },
    ProcessExitCleanupFinished {
        process_id: String,
        reason: String,
        closed_session_ids: Vec<String>,
    },
}

struct ManagedProcessEntry {
    host: Arc<CodexHost>,
    session_ids: BTreeSet<String>,
}

struct SessionOpenPayload {
    request_id: String,
    session_id: String,
    mode: SessionOpenMode,
    external_session_id: Option<String>,
    cwd: String,
    options: BTreeMap<String, Value>,
    env: BTreeMap<String, String>,
    permission_policy: String,
    plugin_config: BTreeMap<String, Value>,
}

struct HostDispatcher {
    base_config: PluginConfig,
    pool: CodexHostPool,
    sessions: HashMap<String, SessionHandle>,
    opening_sessions: HashSet<String>,
    managed_processes: BTreeMap<String, ManagedProcessEntry>,
    host_tx: mpsc::UnboundedSender<PluginEnvelope>,
    host_event_tx: mpsc::UnboundedSender<CodexHostEvent>,
}

pub async fn run_host_loop<R, W>(mut reader: R, mut writer: W) -> Result<(), String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (host_tx, mut host_rx) = mpsc::unbounded_channel::<PluginEnvelope>();
    let writer_task = tokio::spawn(async move {
        while let Some(env) = host_rx.recv().await {
            let line = match encode_plugin_line(&env) {
                Ok(encoded) => encoded,
                Err(err) => {
                    tracing::error!(%err, "failed to encode plugin message");
                    continue;
                }
            };
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let (loop_tx, mut loop_rx) = mpsc::unbounded_channel::<LoopEvent>();
    let (host_ev_tx, mut host_ev_rx) = mpsc::unbounded_channel::<CodexHostEvent>();
    let mut dispatcher = HostDispatcher {
        base_config: PluginConfig::default(),
        pool: CodexHostPool::new(),
        sessions: HashMap::new(),
        opening_sessions: HashSet::new(),
        managed_processes: BTreeMap::new(),
        host_tx: host_tx.clone(),
        host_event_tx: host_ev_tx,
    };

    let mut line = String::new();
    let mut stop_request_id: Option<String> = None;
    loop {
        tokio::select! {
            biased;
            Some(ev) = host_ev_rx.recv() => {
                dispatcher.handle_loop_event(LoopEvent::HostEvent(ev), &loop_tx);
            }
            Some(ev) = loop_rx.recv() => {
                dispatcher.handle_loop_event(ev, &loop_tx);
            }
            read_res = reader.read_line(&mut line) => {
                match read_res {
                    Ok(0) => break,
                    Ok(_) => {
                        let raw = std::mem::take(&mut line);
                        if raw.trim().is_empty() {
                            continue;
                        }
                        if let Some(stop_id) = dispatcher.handle_line(&raw, &loop_tx) {
                            stop_request_id = Some(stop_id);
                            break;
                        }
                    }
                    Err(err) => {
                        dispatcher.shutdown_all().await;
                        drop(host_tx);
                        let _ = writer_task.await;
                        return Err(format!("host stdin read error: {err}"));
                    }
                }
            }
        }
    }

    dispatcher.shutdown_all().await;
    if let Some(request_id) = stop_request_id {
        dispatcher.send(PluginMessage::Stopped { request_id });
    }
    drop(dispatcher);
    drop(host_tx);
    let _ = writer_task.await;
    Ok(())
}

impl HostDispatcher {
    fn emit_processes_updated(&self) {
        let processes: Vec<WireManagedProcess> = self
            .managed_processes
            .values()
            .map(|entry| {
                let session_ids = entry.session_ids.iter().cloned().collect();
                entry.host.to_wire(session_ids)
            })
            .collect();
        self.send(PluginMessage::ProcessesUpdated { processes });
    }

    fn handle_loop_event(&mut self, event: LoopEvent, loop_tx: &mpsc::UnboundedSender<LoopEvent>) {
        match event {
            LoopEvent::HostEvent(host_ev) => self.on_host_event(host_ev, loop_tx),
            LoopEvent::SessionOpenDone {
                request_id,
                session_id,
                result,
            } => self.on_session_open_done(request_id, session_id, result),
            LoopEvent::SessionCloseFinished {
                request_id,
                session_id,
            } => {
                self.emit_processes_updated();
                self.send(PluginMessage::SessionClosed {
                    request_id,
                    session_id,
                    error: None,
                });
            }
            LoopEvent::ProcessStopFinished {
                request_id,
                process_id,
                closed_session_ids,
            } => {
                for sid in closed_session_ids {
                    self.send(PluginMessage::SessionClosed {
                        request_id: format!("process-stop:{process_id}"),
                        session_id: sid,
                        error: None,
                    });
                }
                self.emit_processes_updated();
                self.send(PluginMessage::ProcessStopped {
                    request_id,
                    process_id,
                    stopped: true,
                    error: None,
                });
            }
            LoopEvent::ProcessExitCleanupFinished {
                process_id,
                reason,
                closed_session_ids,
            } => {
                for sid in closed_session_ids {
                    self.send(PluginMessage::SessionClosed {
                        request_id: format!("process-exit:{process_id}"),
                        session_id: sid,
                        error: Some(reason.clone()),
                    });
                }
                self.emit_processes_updated();
            }
        }
    }

    fn on_host_event(
        &mut self,
        host_ev: CodexHostEvent,
        loop_tx: &mpsc::UnboundedSender<LoopEvent>,
    ) {
        match host_ev {
            CodexHostEvent::ProcessRegistered { host } => {
                if !host.is_alive() {
                    return;
                }
                let replace = self
                    .managed_processes
                    .get(&host.process_id)
                    .is_none_or(|cur| cur.host.host_id < host.host_id);
                if replace {
                    self.managed_processes.insert(
                        host.process_id.clone(),
                        ManagedProcessEntry {
                            host,
                            session_ids: BTreeSet::new(),
                        },
                    );
                    self.emit_processes_updated();
                }
            }
            CodexHostEvent::ProcessExited {
                host_id,
                process_id,
                reason,
            } => self.on_process_exited(host_id, process_id, reason, loop_tx.clone()),
        }
    }

    fn on_process_exited(
        &mut self,
        host_id: u64,
        process_id: String,
        reason: String,
        loop_tx: mpsc::UnboundedSender<LoopEvent>,
    ) {
        let matches = self
            .managed_processes
            .get(&process_id)
            .is_some_and(|e| e.host.host_id == host_id);
        if !matches {
            return;
        }
        let Some(entry) = self.managed_processes.remove(&process_id) else {
            return;
        };

        let closed_session_ids: Vec<String> = entry.session_ids.into_iter().collect();
        let mut handles = Vec::with_capacity(closed_session_ids.len());
        for sid in &closed_session_ids {
            if let Some(handle) = self.sessions.remove(sid) {
                handles.push(handle);
            }
        }

        let pool = self.pool.clone();
        let dead_host = entry.host;
        tokio::spawn(async move {
            if dead_host.kind == WireManagedProcessKind::Shared {
                let _ = pool.clear_shared_if_matches(host_id).await;
            }
            for handle in handles {
                await_exit_or_detach_handle(handle).await;
            }
            dead_host.terminate().await;
            let _ = loop_tx.send(LoopEvent::ProcessExitCleanupFinished {
                process_id,
                reason,
                closed_session_ids,
            });
        });
    }

    fn on_session_open_done(
        &mut self,
        request_id: String,
        session_id: String,
        result: Result<OpenedSession, SessionError>,
    ) {
        self.opening_sessions.remove(&session_id);
        match result {
            Ok(opened) => {
                if !opened.handle.host.is_alive() {
                    let _ = opened.handle.tx.send(SessionCommand::ForceDetach);
                    self.send(PluginMessage::SessionOpened {
                        request_id,
                        session_id,
                        external_session_id: None,
                        applied_options: BTreeMap::new(),
                        options: Vec::new(),
                        error: Some(
                            "codex app-server terminated while opening session".to_string(),
                        ),
                    });
                    return;
                }

                let proc_id = opened.handle.host.process_id.clone();
                let entry =
                    self.managed_processes
                        .entry(proc_id)
                        .or_insert_with(|| ManagedProcessEntry {
                            host: Arc::clone(&opened.handle.host),
                            session_ids: BTreeSet::new(),
                        });
                if entry.host.host_id != opened.handle.host.host_id {
                    entry.host = Arc::clone(&opened.handle.host);
                    entry.session_ids.clear();
                }
                entry.session_ids.insert(session_id.clone());

                if let Some(prev) = self.sessions.insert(session_id.clone(), opened.handle) {
                    let _ = prev.tx.send(SessionCommand::ForceDetach);
                }
                self.emit_processes_updated();

                self.send(PluginMessage::SessionOpened {
                    request_id,
                    session_id: session_id.clone(),
                    external_session_id: Some(opened.external_session_id),
                    applied_options: opened.applied_options,
                    options: opened.options,
                    error: None,
                });
                if let Some(message) = opened.compat_warning {
                    self.send(PluginMessage::Event {
                        session_id,
                        turn: None,
                        body: WireEventBody::Notice {
                            level: "warn".to_string(),
                            message,
                        },
                        raw: None,
                    });
                }
            }
            Err(err) => {
                self.send(PluginMessage::SessionOpened {
                    request_id,
                    session_id,
                    external_session_id: None,
                    applied_options: BTreeMap::new(),
                    options: Vec::new(),
                    error: Some(err.to_string()),
                });
            }
        }
    }

    fn handle_line(
        &mut self,
        raw: &str,
        loop_tx: &mpsc::UnboundedSender<LoopEvent>,
    ) -> Option<String> {
        let env = match decode_host_line(raw) {
            Ok(env) => env,
            Err(err) => {
                self.send(PluginMessage::Error {
                    request_id: None,
                    session_id: None,
                    code: "invalid_protocol_frame".to_string(),
                    message: err.to_string(),
                });
                return None;
            }
        };

        match env.message {
            HostMessage::Hello {
                request_id,
                plugin_id,
                plugin_config,
                ..
            } => self.handle_hello(request_id, plugin_id, &plugin_config),
            HostMessage::Ping { sequence } => self.send(PluginMessage::Pong { sequence }),
            HostMessage::Stop { request_id } => return Some(request_id),
            HostMessage::SessionOptions {
                request_id,
                cwd,
                plugin_config,
            } => self.handle_session_options(request_id, cwd, plugin_config),
            HostMessage::SessionOpen {
                request_id,
                session_id,
                mode,
                external_session_id,
                cwd,
                options,
                env,
                permission_policy,
                plugin_config,
            } => self.handle_session_open(
                SessionOpenPayload {
                    request_id,
                    session_id,
                    mode,
                    external_session_id,
                    cwd,
                    options,
                    env,
                    permission_policy,
                    plugin_config,
                },
                loop_tx.clone(),
            ),
            HostMessage::SessionClose {
                request_id,
                session_id,
                ..
            } => self.handle_session_close(request_id, session_id, loop_tx.clone()),
            HostMessage::SessionUpdate {
                request_id,
                session_id,
                options,
                permission_policy,
            } => self.handle_session_update(request_id, session_id, options, permission_policy),
            HostMessage::ProcessStop {
                request_id,
                process_id,
                ..
            } => self.handle_process_stop(request_id, process_id, loop_tx.clone()),
            other => self.route_session_message(other),
        }
        None
    }

    fn route_session_message(&mut self, msg: HostMessage) {
        match msg {
            HostMessage::Prompt {
                request_id,
                session_id,
                turn,
                blocks,
            } => self.handle_prompt(request_id, session_id, turn, blocks),
            HostMessage::Steer {
                request_id,
                session_id,
                turn,
                blocks,
            } => self.handle_steer(request_id, session_id, turn, blocks),
            HostMessage::Cancel { session_id, .. } => {
                let _ = self.send_session_cmd(&session_id, SessionCommand::Cancel);
            }
            HostMessage::PermissionResponse {
                request_id,
                session_id,
                allow,
                option_id,
                ..
            } => {
                let _ = self.send_session_cmd(
                    &session_id,
                    SessionCommand::PermissionResponse {
                        request_id,
                        allow,
                        option_id,
                    },
                );
            }
            HostMessage::ElicitationResponse {
                request_id,
                session_id,
                status,
                answers,
            } => {
                let _ = self.send_session_cmd(
                    &session_id,
                    SessionCommand::ElicitationResponse {
                        request_id,
                        status,
                        answers,
                    },
                );
            }
            _ => {}
        }
    }

    fn handle_hello(
        &mut self,
        request_id: String,
        plugin_id: String,
        plugin_config: &BTreeMap<String, Value>,
    ) {
        match PluginConfig::from_map(plugin_config) {
            Ok(cfg) => {
                self.base_config = cfg;
                let effective_id = if plugin_id.trim().is_empty() {
                    PLUGIN_ID.to_string()
                } else {
                    plugin_id
                };
                self.send(PluginMessage::Ready {
                    request_id,
                    plugin_id: effective_id,
                    capabilities: PluginCapabilities::codex_native(),
                    options: Vec::new(),
                });
            }
            Err(err) => {
                self.send(PluginMessage::Error {
                    request_id: Some(request_id),
                    session_id: None,
                    code: "invalid_config".to_string(),
                    message: err.to_string(),
                });
            }
        }
    }

    fn handle_session_options(
        &self,
        request_id: String,
        cwd: Option<String>,
        plugin_config: Option<BTreeMap<String, Value>>,
    ) {
        let merged = match plugin_config {
            Some(ref overrides) => self.base_config.merged_with(overrides),
            None => Ok(self.base_config.clone()),
        };
        let cfg = match merged {
            Ok(cfg) => cfg,
            Err(err) => {
                self.send(PluginMessage::SessionOptionsResult {
                    request_id,
                    options: Vec::new(),
                    error: Some(err.to_string()),
                });
                return;
            }
        };

        let can_reuse_shared = cfg.command == self.base_config.command
            && cfg.extra_args == self.base_config.extra_args
            && cfg.env == self.base_config.env;
        let pool = self.pool.clone();
        let host_tx = self.host_tx.clone();
        tokio::spawn(async move {
            let reply =
                match probe_session_options(&cfg, cwd.as_deref(), can_reuse_shared, &pool).await {
                    Ok(options) => PluginMessage::SessionOptionsResult {
                        request_id,
                        options,
                        error: None,
                    },
                    Err(err) => PluginMessage::SessionOptionsResult {
                        request_id,
                        options: Vec::new(),
                        error: Some(err),
                    },
                };
            let _ = host_tx.send(PluginEnvelope::new(reply));
        });
    }

    fn handle_session_open(
        &mut self,
        req: SessionOpenPayload,
        loop_tx: mpsc::UnboundedSender<LoopEvent>,
    ) {
        let cfg = match self.base_config.merged_with(&req.plugin_config) {
            Ok(cfg) => cfg,
            Err(err) => {
                self.send(PluginMessage::SessionOpened {
                    request_id: req.request_id,
                    session_id: req.session_id,
                    external_session_id: None,
                    applied_options: BTreeMap::new(),
                    options: Vec::new(),
                    error: Some(err.to_string()),
                });
                return;
            }
        };

        let use_shared_host = req.env.is_empty()
            && cfg.command == self.base_config.command
            && cfg.extra_args == self.base_config.extra_args
            && cfg.env == self.base_config.env;

        self.opening_sessions.insert(req.session_id.clone());
        let pool = self.pool.clone();
        let host_event_tx = self.host_event_tx.clone();
        let host_tx = self.host_tx.clone();
        let request_id = req.request_id;
        let session_id = req.session_id.clone();

        tokio::spawn(async move {
            let open_req = OpenSessionRequest {
                session_id: req.session_id,
                mode: req.mode,
                external_session_id: req.external_session_id,
                cwd: req.cwd,
                options: req.options,
                env: req.env,
                permission_policy: req.permission_policy,
                config: cfg,
                use_shared_host,
            };
            let result = open_session(open_req, pool, host_event_tx, host_tx).await;
            let _ = loop_tx.send(LoopEvent::SessionOpenDone {
                request_id,
                session_id,
                result,
            });
        });
    }

    fn handle_session_update(
        &mut self,
        request_id: String,
        session_id: String,
        options: BTreeMap<String, Value>,
        permission_policy: Option<String>,
    ) {
        let ok = self.send_session_cmd(
            &session_id,
            SessionCommand::Update {
                request_id: request_id.clone(),
                options,
                permission_policy,
            },
        );
        if !ok {
            self.send(PluginMessage::SessionUpdated {
                request_id,
                session_id: session_id.clone(),
                applied_options: BTreeMap::new(),
                options: Vec::new(),
                error: Some(format!("session '{session_id}' is not open")),
            });
        }
    }

    fn handle_session_close(
        &mut self,
        request_id: String,
        session_id: String,
        loop_tx: mpsc::UnboundedSender<LoopEvent>,
    ) {
        let Some(handle) = self.sessions.remove(&session_id) else {
            self.send(PluginMessage::SessionClosed {
                request_id,
                session_id,
                error: Some("session is not open".to_string()),
            });
            return;
        };

        let proc_id = handle.host.process_id.clone();
        let isolated_host = if handle.host.kind == WireManagedProcessKind::Session {
            handle.host.mark_intentional_stop();
            self.managed_processes.remove(&proc_id).map(|e| e.host)
        } else {
            if let Some(entry) = self.managed_processes.get_mut(&proc_id) {
                entry.session_ids.remove(&session_id);
            }
            None
        };

        tokio::spawn(async move {
            close_session_handle(handle).await;
            if let Some(host) = isolated_host {
                host.terminate().await;
            }
            let _ = loop_tx.send(LoopEvent::SessionCloseFinished {
                request_id,
                session_id,
            });
        });
    }

    fn handle_process_stop(
        &mut self,
        request_id: String,
        process_id: String,
        loop_tx: mpsc::UnboundedSender<LoopEvent>,
    ) {
        let Some(entry) = self.managed_processes.remove(&process_id) else {
            self.send(PluginMessage::ProcessStopped {
                request_id,
                process_id,
                stopped: false,
                error: None,
            });
            return;
        };

        entry.host.mark_intentional_stop();
        let closed_session_ids: Vec<String> = entry.session_ids.into_iter().collect();
        let mut handles = Vec::with_capacity(closed_session_ids.len());
        for sid in &closed_session_ids {
            if let Some(handle) = self.sessions.remove(sid) {
                handles.push(handle);
            }
        }

        let pool = self.pool.clone();
        let host = entry.host;
        tokio::spawn(async move {
            if host.kind == WireManagedProcessKind::Shared {
                let _ = pool.clear_shared_if_matches(host.host_id).await;
            }
            for handle in handles {
                force_detach_handle(handle).await;
            }
            host.terminate().await;
            let _ = loop_tx.send(LoopEvent::ProcessStopFinished {
                request_id,
                process_id,
                closed_session_ids,
            });
        });
    }

    fn handle_prompt(
        &mut self,
        request_id: String,
        session_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    ) {
        let ok = self.send_session_cmd(
            &session_id,
            SessionCommand::Prompt {
                request_id: request_id.clone(),
                turn,
                blocks,
            },
        );
        if !ok {
            self.send(PluginMessage::TurnCompleted {
                request_id: Some(request_id),
                session_id,
                turn,
                stop_reason: "error".to_string(),
                usage: None,
                error: Some("session is not running".to_string()),
            });
        }
    }

    fn handle_steer(
        &mut self,
        request_id: String,
        session_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    ) {
        let ok = self.send_session_cmd(
            &session_id,
            SessionCommand::Steer {
                request_id: request_id.clone(),
                turn,
                blocks,
            },
        );
        if !ok {
            self.send(PluginMessage::SteerAck {
                request_id,
                session_id,
                turn,
                outcome: "rejected".to_string(),
                reason: Some("session is not running".to_string()),
            });
        }
    }

    fn send_session_cmd(&mut self, session_id: &str, cmd: SessionCommand) -> bool {
        if self
            .sessions
            .get(session_id)
            .is_some_and(|h| h.tx.is_closed())
        {
            self.sessions.remove(session_id);
        }
        self.sessions
            .get(session_id)
            .is_some_and(|handle| handle.tx.send(cmd).is_ok())
    }

    async fn shutdown_all(&mut self) {
        let handles: Vec<SessionHandle> = self.sessions.drain().map(|(_, h)| h).collect();
        let mut join_set = Vec::with_capacity(handles.len());
        for handle in handles {
            join_set.push(tokio::spawn(close_session_handle(handle)));
        }
        for waiter in join_set {
            let _ = waiter.await;
        }
        let hosts: Vec<Arc<CodexHost>> = std::mem::take(&mut self.managed_processes)
            .into_values()
            .map(|e| e.host)
            .collect();
        for host in hosts {
            host.terminate().await;
        }
        self.pool.shutdown_shared().await;
    }

    fn send(&self, message: PluginMessage) {
        let _ = self.host_tx.send(PluginEnvelope::new(message));
    }
}

async fn close_session_handle(handle: SessionHandle) {
    let (done_tx, done_rx) = oneshot::channel();
    if handle
        .tx
        .send(SessionCommand::Close { done: done_tx })
        .is_ok()
    {
        let _ = tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, done_rx).await;
    }
    let mut join = handle.join;
    if tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, &mut join)
        .await
        .is_err()
    {
        join.abort();
        let _ = join.await;
    }
}

async fn force_detach_handle(handle: SessionHandle) {
    let _ = handle.tx.send(SessionCommand::ForceDetach);
    let mut join = handle.join;
    if tokio::time::timeout(Duration::from_millis(500), &mut join)
        .await
        .is_err()
    {
        join.abort();
        let _ = join.await;
    }
}

async fn await_exit_or_detach_handle(handle: SessionHandle) {
    let mut join = handle.join;
    if tokio::time::timeout(Duration::from_secs(2), &mut join)
        .await
        .is_err()
    {
        let _ = handle.tx.send(SessionCommand::ForceDetach);
        if tokio::time::timeout(Duration::from_millis(500), &mut join)
            .await
            .is_err()
        {
            join.abort();
            let _ = join.await;
        }
    }
}

async fn probe_session_options(
    cfg: &PluginConfig,
    cwd: Option<&str>,
    can_reuse_shared: bool,
    pool: &CodexHostPool,
) -> Result<Vec<WireOptionDescriptor>, String> {
    if can_reuse_shared && let Some(shared) = pool.active_shared().await {
        let models = fetch_model_list(&shared.transport)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(build_option_descriptors(&models, cfg));
    }

    let child = spawn_codex_app_server(&cfg.command, &cfg.extra_args, cwd.map(Path::new), &cfg.env)
        .map_err(|e| e.to_string())?;
    let (rpc, _inbound_rx) = RpcClient::from_child(child).map_err(|e| e.to_string())?;

    let probe_res = async {
        let init_resp = handshake_codex(&rpc).await.map_err(|e| e.to_string())?;
        let _ = evaluate_upstream_compat(&init_resp);
        let models = fetch_model_list(&rpc.transport())
            .await
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(build_option_descriptors(&models, cfg))
    }
    .await;

    rpc.shutdown().await;
    probe_res
}
