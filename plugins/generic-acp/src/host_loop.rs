use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::PLUGIN_ID;
use crate::acp_session::{self, SessionCommand, SessionHandle, SessionLaunch, SessionOpenOutcome};
use crate::config::{PermissionPolicy, PluginConfig, resolve_absolute_cwd};
use crate::protocol::{
    HostMessage, PluginCapabilities, PluginEnvelope, PluginMessage, SessionOpenMode, WireEventBody,
    decode_host_line, encode_plugin_line,
};

/// Bounded shutdown budget per session during plugin `stop` (well inside `stopTimeoutMs: 5000`).
const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

enum LoopEvent {
    SessionOpenDone {
        request_id: String,
        session_id: String,
        result: Result<(SessionOpenOutcome, SessionHandle), String>,
    },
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

    let mut dispatcher = HostDispatcher::new(out_tx.clone());
    let (loop_tx, mut loop_rx) = mpsc::unbounded_channel::<LoopEvent>();
    let mut line_buf = String::new();
    let mut stop_request_id: Option<String> = None;

    loop {
        tokio::select! {
            biased;
            Some(ev) = loop_rx.recv() => {
                dispatcher.handle_loop_event(ev);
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

struct HostDispatcher {
    outbound: mpsc::UnboundedSender<PluginEnvelope>,
    base_config: PluginConfig,
    sessions: HashMap<String, SessionHandle>,
    opening_sessions: HashSet<String>,
}

impl HostDispatcher {
    fn new(outbound: mpsc::UnboundedSender<PluginEnvelope>) -> Self {
        Self {
            outbound,
            base_config: PluginConfig::default(),
            sessions: HashMap::new(),
            opening_sessions: HashSet::new(),
        }
    }

    fn send(&self, message: PluginMessage) {
        let _ = self.outbound.send(PluginEnvelope::new(message));
    }

    fn handle_loop_event(&mut self, event: LoopEvent) {
        match event {
            LoopEvent::SessionOpenDone {
                request_id,
                session_id,
                result,
            } => {
                self.opening_sessions.remove(&session_id);
                match result {
                    Ok((outcome, handle)) => {
                        self.sessions.insert(session_id.clone(), handle);
                        self.send(PluginMessage::SessionOpened {
                            request_id,
                            session_id: session_id.clone(),
                            external_session_id: Some(outcome.external_session_id),
                            applied_options: outcome.applied_options,
                            options: outcome.options,
                            error: None,
                        });
                        for warning in outcome.compatibility_warnings {
                            self.send(PluginMessage::Event {
                                session_id: session_id.clone(),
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
            } => {
                self.on_hello(request_id, plugin_id, plugin_config);
                None
            }
            HostMessage::Ping { sequence } => {
                self.send(PluginMessage::Pong { sequence });
                None
            }
            HostMessage::Stop { request_id } => Some(request_id),
            HostMessage::SessionOptions {
                request_id,
                cwd,
                plugin_config,
            } => {
                self.on_session_options(request_id, cwd, plugin_config);
                None
            }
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
            } => {
                self.on_session_open(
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
                );
                None
            }
            HostMessage::SessionClose {
                request_id,
                session_id,
                ..
            } => {
                self.on_session_close(request_id, session_id);
                None
            }
            HostMessage::SessionUpdate {
                request_id,
                session_id,
                options,
                permission_policy,
            } => {
                self.on_session_update(request_id, session_id, options, permission_policy);
                None
            }
            HostMessage::Prompt {
                request_id,
                session_id,
                turn,
                blocks,
            } => {
                self.forward_or_error(
                    &session_id,
                    Some(request_id.clone()),
                    SessionCommand::Prompt {
                        request_id,
                        turn,
                        blocks,
                    },
                );
                None
            }
            HostMessage::Steer {
                request_id,
                session_id,
                turn,
                ..
            } => {
                self.send(PluginMessage::SteerAck {
                    request_id,
                    session_id,
                    turn,
                    outcome: "rejected".into(),
                    reason: Some("standard ACP v1 does not support mid-turn steering".into()),
                });
                None
            }
            HostMessage::Cancel {
                request_id,
                session_id,
                ..
            } => {
                self.forward_or_error(&session_id, request_id, SessionCommand::Cancel);
                None
            }
            HostMessage::PermissionResponse {
                request_id,
                session_id,
                allow,
                option_id,
                ..
            } => {
                self.forward_or_error(
                    &session_id,
                    Some(request_id.clone()),
                    SessionCommand::PermissionResponse {
                        request_id,
                        allow,
                        option_id,
                    },
                );
                None
            }
            HostMessage::ElicitationResponse {
                request_id,
                session_id,
                status,
                answers,
            } => {
                self.forward_or_error(
                    &session_id,
                    Some(request_id.clone()),
                    SessionCommand::ElicitationResponse {
                        request_id,
                        status,
                        answers,
                    },
                );
                None
            }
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
        match PluginConfig::from_map(&plugin_config) {
            Ok(cfg) => {
                self.base_config = cfg;
                self.send(PluginMessage::Ready {
                    request_id,
                    plugin_id: PLUGIN_ID.to_string(),
                    capabilities: PluginCapabilities::generic_acp(),
                    options: Vec::new(),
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
        let effective = match &plugin_config {
            Some(overlay) => self.base_config.merged_with(overlay),
            None => Ok(self.base_config.clone()),
        };
        let cfg = match effective {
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
        if cfg.command.is_empty() {
            self.send(PluginMessage::SessionOptionsResult {
                request_id,
                options: Vec::new(),
                error: None,
            });
            return;
        }
        let resolved_cwd = match cwd {
            Some(raw) => match resolve_absolute_cwd(&raw) {
                Ok(path) => path,
                Err(err) => {
                    self.send(PluginMessage::SessionOptionsResult {
                        request_id,
                        options: Vec::new(),
                        error: Some(err.to_string()),
                    });
                    return;
                }
            },
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        let outbound = self.outbound.clone();
        tokio::spawn(async move {
            let msg = match acp_session::probe_session_options(cfg.command, cfg.env, resolved_cwd)
                .await
            {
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
        self.prune_exited_sessions();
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
        let request_id = params.request_id;
        let session_id = params.session_id;
        tokio::spawn(async move {
            let result = acp_session::spawn_session(launch, outbound).await;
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
            .map_err(|e| e.to_string())?;
        let command = merged_cfg
            .resolve_command(&params.options)
            .map_err(|e| e.to_string())?;
        let permission_policy =
            PermissionPolicy::parse(&params.permission_policy).map_err(|e| e.to_string())?;
        let cwd = resolve_absolute_cwd(&params.cwd).map_err(|e| e.to_string())?;
        let mut env = merged_cfg.env.clone();
        env.extend(params.env.iter().map(|(k, v)| (k.clone(), v.clone())));

        Ok(SessionLaunch {
            session_id: params.session_id.clone(),
            mode: params.mode,
            external_session_id: params.external_session_id.clone(),
            cwd,
            command,
            env,
            options: params.options.clone(),
            permission_policy,
            plugin_config: merged_cfg,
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

    fn on_session_close(&mut self, request_id: String, session_id: String) {
        let Some(handle) = self.sessions.remove(&session_id) else {
            self.send(PluginMessage::SessionClosed {
                request_id,
                session_id,
                error: None,
            });
            return;
        };
        let outbound = self.outbound.clone();
        tokio::spawn(async move {
            close_session_handle(handle).await;
            let _ = outbound.send(PluginEnvelope::new(PluginMessage::SessionClosed {
                request_id,
                session_id,
                error: None,
            }));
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

    fn prune_exited_sessions(&mut self) {
        self.sessions.retain(|_, handle| !handle.cmd_tx.is_closed());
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
    }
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
