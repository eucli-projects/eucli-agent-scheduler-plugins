use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::PLUGIN_ID;
use crate::acp_host::{AcpHost, AcpHostEvent, AcpHostPool};
use crate::config::{AntigravityConfig, PermissionPolicy, resolve_absolute_cwd};
use crate::models::{build_baseline_options, probe_models_and_options};
use crate::protocol::{
    HostMessage, PluginCapabilities, PluginEnvelope, PluginMessage, SessionOpenMode, WireEventBody,
    WireManagedProcess, WireManagedProcessKind, decode_host_line, encode_plugin_line,
};
use crate::session::{self, SessionCommand, SessionHandle, SessionLaunch, SessionOpenOutcome};

/// Bounded shutdown budget per session during plugin `stop` (well inside `stopTimeoutMs: 5000`).
const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

enum LoopEvent {
    HostEvent(AcpHostEvent),
    SessionOpenDone {
        request_id: String,
        session_id: String,
        result: Result<(SessionOpenOutcome, SessionHandle), String>,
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
    host: Arc<AcpHost>,
    session_ids: BTreeSet<String>,
}

pub async fn run_stdio_loop() -> Result<(), String> {
    let reader = BufReader::new(tokio::io::stdin());
    let writer = tokio::io::stdout();
    run_loop(reader, writer).await
}

pub async fn run_loop<R, W>(mut reader: R, mut writer: W) -> Result<(), String>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<PluginEnvelope>();
    let writer_task = tokio::spawn(async move {
        while let Some(envelope) = out_rx.recv().await {
            let line = match encode_plugin_line(&envelope) {
                Ok(line) => line,
                Err(err) => {
                    tracing::error!("failed to encode plugin message: {err}");
                    continue;
                }
            };
            if let Err(err) = writer.write_all(line.as_bytes()).await {
                tracing::error!("stdout write error: {err}");
                break;
            }
            if let Err(err) = writer.flush().await {
                tracing::error!("stdout flush error: {err}");
                break;
            }
        }
    });

    let (loop_tx, mut loop_rx) = mpsc::unbounded_channel::<LoopEvent>();
    let (host_ev_tx, mut host_ev_rx) = mpsc::unbounded_channel::<AcpHostEvent>();
    let mut dispatcher = HostDispatcher::new(out_tx.clone(), host_ev_tx);
    let mut line_buf = String::new();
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
            read_res = reader.read_line(&mut line_buf) => {
                match read_res {
                    Ok(0) => break,
                    Ok(_) => {
                        let raw = std::mem::take(&mut line_buf);
                        if let Some(stop_id) = dispatcher.handle_line(&raw, &loop_tx) {
                            stop_request_id = Some(stop_id);
                            break;
                        }
                    }
                    Err(err) => {
                        dispatcher.shutdown_all().await;
                        drop(out_tx);
                        let _ = writer_task.await;
                        return Err(format!("stdin read error: {err}"));
                    }
                }
            }
        }
    }

    dispatcher.shutdown_all().await;
    if let Some(request_id) = stop_request_id {
        let _ = out_tx.send(PluginEnvelope::new(PluginMessage::Stopped { request_id }));
    }
    drop(dispatcher);
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

struct SessionOpenParams {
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
    outbound: mpsc::UnboundedSender<PluginEnvelope>,
    host_event_tx: mpsc::UnboundedSender<AcpHostEvent>,
    base_config: AntigravityConfig,
    pool: AcpHostPool,
    sessions: HashMap<String, SessionHandle>,
    opening_sessions: HashSet<String>,
    managed_processes: BTreeMap<String, ManagedProcessEntry>,
}

impl HostDispatcher {
    fn new(
        outbound: mpsc::UnboundedSender<PluginEnvelope>,
        host_event_tx: mpsc::UnboundedSender<AcpHostEvent>,
    ) -> Self {
        Self {
            outbound,
            host_event_tx,
            base_config: AntigravityConfig::default(),
            pool: AcpHostPool::new(),
            sessions: HashMap::new(),
            opening_sessions: HashSet::new(),
            managed_processes: BTreeMap::new(),
        }
    }

    fn send(&self, message: PluginMessage) {
        let _ = self.outbound.send(PluginEnvelope::new(message));
    }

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

    fn on_host_event(&mut self, host_ev: AcpHostEvent, loop_tx: &mpsc::UnboundedSender<LoopEvent>) {
        match host_ev {
            AcpHostEvent::ProcessRegistered { host } => {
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
            AcpHostEvent::ProcessExited {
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
        result: Result<(SessionOpenOutcome, SessionHandle), String>,
    ) {
        self.opening_sessions.remove(&session_id);
        match result {
            Ok((outcome, handle)) => {
                if !handle.host.is_alive() {
                    let _ = handle.cmd_tx.send(SessionCommand::ForceDetach);
                    self.send(PluginMessage::SessionOpened {
                        request_id,
                        session_id,
                        external_session_id: None,
                        applied_options: BTreeMap::new(),
                        options: Vec::new(),
                        error: Some(
                            "Antigravity ACP subprocess terminated during session open".into(),
                        ),
                    });
                    return;
                }

                let proc_id = handle.host.process_id.clone();
                let entry =
                    self.managed_processes
                        .entry(proc_id)
                        .or_insert_with(|| ManagedProcessEntry {
                            host: Arc::clone(&handle.host),
                            session_ids: BTreeSet::new(),
                        });
                if entry.host.host_id != handle.host.host_id {
                    entry.host = Arc::clone(&handle.host);
                    entry.session_ids.clear();
                }
                entry.session_ids.insert(session_id.clone());
                self.sessions.insert(session_id.clone(), handle);
                self.emit_processes_updated();

                self.send(PluginMessage::SessionOpened {
                    request_id,
                    session_id: session_id.clone(),
                    external_session_id: Some(outcome.external_session_id),
                    applied_options: outcome.applied_options,
                    options: outcome.options,
                    error: None,
                });
                if let Some(warning) = outcome.compat_warning {
                    self.send(PluginMessage::Event {
                        session_id,
                        turn: None,
                        body: WireEventBody::Notice {
                            level: "warn".into(),
                            message: warning,
                        },
                        raw: None,
                    });
                }
            }
            Err(error) => {
                self.send(PluginMessage::SessionOpened {
                    request_id,
                    session_id,
                    external_session_id: None,
                    applied_options: BTreeMap::new(),
                    options: Vec::new(),
                    error: Some(error),
                });
            }
        }
    }

    fn handle_line(
        &mut self,
        raw: &str,
        loop_tx: &mpsc::UnboundedSender<LoopEvent>,
    ) -> Option<String> {
        let envelope = match decode_host_line(raw) {
            Ok(env) => env,
            Err(err) => {
                self.send(PluginMessage::Error {
                    request_id: None,
                    session_id: None,
                    code: "protocol_error".into(),
                    message: err.to_string(),
                });
                return None;
            }
        };

        match envelope.message {
            HostMessage::Hello {
                request_id,
                plugin_id,
                plugin_config,
                ..
            } => self.on_hello(request_id, plugin_id, plugin_config),
            HostMessage::Ping { sequence } => self.send(PluginMessage::Pong { sequence }),
            HostMessage::Stop { request_id } => return Some(request_id),
            HostMessage::SessionOptions {
                request_id,
                cwd,
                plugin_config,
            } => self.on_session_options(request_id, cwd, plugin_config),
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
            } => self.on_session_open(
                SessionOpenParams {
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
            } => self.on_session_close(request_id, session_id, loop_tx.clone()),
            HostMessage::SessionUpdate {
                request_id,
                session_id,
                options,
                permission_policy,
            } => self.on_session_update(request_id, session_id, options, permission_policy),
            HostMessage::ProcessStop {
                request_id,
                process_id,
                ..
            } => self.on_process_stop(request_id, process_id, loop_tx.clone()),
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
            } => self.forward_or_error(
                &session_id,
                Some(request_id.clone()),
                SessionCommand::Prompt {
                    request_id,
                    turn,
                    blocks,
                },
            ),
            HostMessage::Steer {
                request_id,
                session_id,
                turn,
                ..
            } => self.send(PluginMessage::SteerAck {
                request_id,
                session_id,
                turn,
                outcome: "rejected".into(),
                reason: Some("Antigravity ACP v1 does not support mid-turn steering".into()),
            }),
            HostMessage::Cancel {
                request_id,
                session_id,
                ..
            } => self.forward_or_error(&session_id, request_id, SessionCommand::Cancel),
            HostMessage::PermissionResponse {
                request_id,
                session_id,
                allow,
                option_id,
                ..
            } => self.forward_or_error(
                &session_id,
                Some(request_id.clone()),
                SessionCommand::PermissionResponse {
                    request_id,
                    allow,
                    option_id,
                },
            ),
            HostMessage::ElicitationResponse {
                request_id,
                session_id,
                ..
            } => self.send(PluginMessage::Error {
                request_id: Some(request_id),
                session_id: Some(session_id),
                code: "elicitation_not_supported".into(),
                message: "Antigravity plugin does not advertise elicitation capability".into(),
            }),
            _ => {}
        }
    }

    fn on_hello(
        &mut self,
        request_id: String,
        plugin_id: String,
        plugin_config: BTreeMap<String, Value>,
    ) {
        if plugin_id != PLUGIN_ID {
            self.send(PluginMessage::Error {
                request_id: Some(request_id),
                session_id: None,
                code: "plugin_id_mismatch".into(),
                message: format!("expected pluginId '{PLUGIN_ID}', got '{plugin_id}'"),
            });
            return;
        }
        match AntigravityConfig::from_map(&plugin_config) {
            Ok(cfg) => {
                let options = build_baseline_options(Vec::new(), &cfg);
                self.base_config = cfg;
                self.send(PluginMessage::Ready {
                    request_id,
                    plugin_id: PLUGIN_ID.to_string(),
                    capabilities: PluginCapabilities::antigravity(),
                    options,
                });
            }
            Err(err) => {
                self.send(PluginMessage::Error {
                    request_id: Some(request_id),
                    session_id: None,
                    code: "invalid_config".into(),
                    message: err.to_string(),
                });
            }
        }
    }

    fn on_session_options(
        &self,
        request_id: String,
        cwd: Option<String>,
        plugin_config: Option<BTreeMap<String, Value>>,
    ) {
        let cfg = match &plugin_config {
            Some(overlay) => self.base_config.merged_with(overlay),
            None => Ok(self.base_config.clone()),
        };
        let cfg = match cfg {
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

        let resolved_cwd = match cwd {
            Some(raw) => match resolve_absolute_cwd(&raw) {
                Ok(path) => Some(path),
                Err(err) => {
                    self.send(PluginMessage::SessionOptionsResult {
                        request_id,
                        options: Vec::new(),
                        error: Some(err.to_string()),
                    });
                    return;
                }
            },
            None => None,
        };

        let outbound = self.outbound.clone();
        tokio::spawn(async move {
            let msg = match probe_models_and_options(&cfg, resolved_cwd.as_deref()).await {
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
            let _ = outbound.send(PluginEnvelope::new(msg));
        });
    }

    fn on_session_open(
        &mut self,
        params: SessionOpenParams,
        loop_tx: mpsc::UnboundedSender<LoopEvent>,
    ) {
        self.sessions.retain(|_, handle| !handle.cmd_tx.is_closed());
        if self.sessions.contains_key(&params.session_id)
            || self.opening_sessions.contains(&params.session_id)
        {
            self.send(PluginMessage::SessionOpened {
                request_id: params.request_id,
                session_id: params.session_id.clone(),
                external_session_id: None,
                applied_options: BTreeMap::new(),
                options: Vec::new(),
                error: Some(format!("session '{}' is already open", params.session_id)),
            });
            return;
        }

        let launch = match self.build_session_launch(&params) {
            Ok(launch) => launch,
            Err(err) => {
                self.send(PluginMessage::SessionOpened {
                    request_id: params.request_id,
                    session_id: params.session_id,
                    external_session_id: None,
                    applied_options: BTreeMap::new(),
                    options: Vec::new(),
                    error: Some(err),
                });
                return;
            }
        };

        self.opening_sessions.insert(params.session_id.clone());
        let outbound = self.outbound.clone();
        let pool = self.pool.clone();
        let host_event_tx = self.host_event_tx.clone();
        let request_id = params.request_id;
        let session_id = params.session_id;
        tokio::spawn(async move {
            let result = session::spawn_session(launch, pool, host_event_tx, outbound).await;
            let _ = loop_tx.send(LoopEvent::SessionOpenDone {
                request_id,
                session_id,
                result,
            });
        });
    }

    fn build_session_launch(&self, params: &SessionOpenParams) -> Result<SessionLaunch, String> {
        let merged_cfg = self
            .base_config
            .merged_with(&params.plugin_config)
            .map_err(|err| err.to_string())?;
        let permission_policy =
            PermissionPolicy::parse(&params.permission_policy).map_err(|err| err.to_string())?;
        let cwd = resolve_absolute_cwd(&params.cwd).map_err(|err| err.to_string())?;
        let mut env = merged_cfg.env.clone();
        env.extend(params.env.iter().map(|(k, v)| (k.clone(), v.clone())));

        let requested_sandbox = params
            .options
            .get("sandbox")
            .and_then(Value::as_bool)
            .unwrap_or(merged_cfg.sandbox);
        let use_shared_host = !merged_cfg.process_per_session
            && params.env.is_empty()
            && merged_cfg.command == self.base_config.command
            && merged_cfg.env == self.base_config.env
            && merged_cfg.build_acp_args(Some(requested_sandbox))
                == self.base_config.build_acp_args(None);

        Ok(SessionLaunch {
            session_id: params.session_id.clone(),
            mode: params.mode,
            external_session_id: params.external_session_id.clone(),
            cwd,
            options: params.options.clone(),
            env,
            permission_policy,
            plugin_config: merged_cfg,
            use_shared_host,
        })
    }

    fn on_session_update(
        &mut self,
        request_id: String,
        session_id: String,
        options: BTreeMap<String, Value>,
        permission_policy: Option<String>,
    ) {
        let dead = self
            .sessions
            .get(&session_id)
            .is_some_and(|h| h.cmd_tx.is_closed());
        if dead {
            self.sessions.remove(&session_id);
        }
        if let Some(handle) = self.sessions.get(&session_id)
            && handle
                .cmd_tx
                .send(SessionCommand::Update {
                    request_id: request_id.clone(),
                    options,
                    permission_policy,
                })
                .is_ok()
        {
            return;
        }
        self.send(PluginMessage::SessionUpdated {
            request_id,
            session_id: session_id.clone(),
            applied_options: BTreeMap::new(),
            options: Vec::new(),
            error: Some(format!("session '{session_id}' is not open")),
        });
    }

    fn on_session_close(
        &mut self,
        request_id: String,
        session_id: String,
        loop_tx: mpsc::UnboundedSender<LoopEvent>,
    ) {
        let Some(handle) = self.sessions.remove(&session_id) else {
            self.send(PluginMessage::SessionClosed {
                request_id,
                session_id,
                error: None,
            });
            return;
        };

        let proc_id = handle.host.process_id.clone();
        let isolate_host = if handle.host.kind == WireManagedProcessKind::Session {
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
            if let Some(host) = isolate_host {
                host.terminate().await;
            }
            let _ = loop_tx.send(LoopEvent::SessionCloseFinished {
                request_id,
                session_id,
            });
        });
    }

    fn on_process_stop(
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

    fn forward_or_error(
        &mut self,
        session_id: &str,
        request_id: Option<String>,
        cmd: SessionCommand,
    ) {
        let dead = self
            .sessions
            .get(session_id)
            .is_some_and(|h| h.cmd_tx.is_closed());
        if dead {
            self.sessions.remove(session_id);
        }
        if let Some(handle) = self.sessions.get(session_id)
            && handle.cmd_tx.send(cmd).is_ok()
        {
            return;
        }
        self.send(PluginMessage::Error {
            request_id,
            session_id: Some(session_id.to_string()),
            code: "session_not_found".into(),
            message: format!("session '{session_id}' is not open"),
        });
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
        let hosts: Vec<Arc<AcpHost>> = std::mem::take(&mut self.managed_processes)
            .into_values()
            .map(|e| e.host)
            .collect();
        for host in hosts {
            host.terminate().await;
        }
        self.pool.shutdown_shared().await;
    }
}

async fn close_session_handle(handle: SessionHandle) {
    let (done_tx, done_rx) = oneshot::channel();
    if handle
        .cmd_tx
        .send(SessionCommand::Close { done: done_tx })
        .is_ok()
    {
        let _ = tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, done_rx).await;
    }
    let mut task = handle.task;
    if tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, &mut task)
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
    }
}

async fn force_detach_handle(handle: SessionHandle) {
    let _ = handle.cmd_tx.send(SessionCommand::ForceDetach);
    let mut task = handle.task;
    if tokio::time::timeout(Duration::from_millis(500), &mut task)
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
    }
}

async fn await_exit_or_detach_handle(handle: SessionHandle) {
    let mut task = handle.task;
    if tokio::time::timeout(Duration::from_secs(2), &mut task)
        .await
        .is_err()
    {
        let _ = handle.cmd_tx.send(SessionCommand::ForceDetach);
        if tokio::time::timeout(Duration::from_millis(500), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
}
